use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE};
use hyper::{Method, Request, Response, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;

use super::{dns, http};
use crate::Result;

const MAX_REQUEST: usize = 1024 * 1024;
const MAX_RESPONSE: usize = 16 * 1024 * 1024;
const ADVERTISEMENT: &[u8] = b"001e# service=git-upload-pack\n0000";
const UPLOAD_REQUEST: &str = "application/x-git-upload-pack-request";

#[derive(serde::Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    ssh: PathBuf,
    known_hosts: PathBuf,
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    user: String,
    repository: String,
}

fn default_port() -> u16 {
    22
}

#[derive(Clone)]
pub(super) struct Gateway {
    settings: Settings,
    uid: u32,
    gid: u32,
}

impl Gateway {
    pub(super) fn new(
        mut settings: Settings,
        workspace: &Path,
        uid: u32,
        gid: u32,
    ) -> Result<Self> {
        settings.ssh = super::super::workers::trusted_file(&settings.ssh, workspace)?;
        settings.known_hosts =
            super::super::workers::trusted_file(&settings.known_hosts, workspace)?;
        if settings.ssh.metadata()?.mode() & 0o6001 != 0o001
            || settings.known_hosts.metadata()?.mode() & 0o004 == 0
            || settings
                .known_hosts
                .to_str()
                .is_none_or(|path| !plain_path(path))
        {
            return Err(
                "SSH gateway needs a non-setuid executable and a readable pinned known_hosts file"
                    .into(),
            );
        }
        if !(dns::parse_name(&settings.host).is_some() && !settings.host.starts_with('-')
            || settings.host.parse::<std::net::IpAddr>().is_ok())
            || settings.port == 0
            || !safe_user(&settings.user)
            || !plain_path(&settings.repository)
        {
            return Err(
                "invalid Git-over-SSH host, port, user, or absolute repository path".into(),
            );
        }
        Ok(Self { settings, uid, gid })
    }

    pub(super) async fn serve(self, listener: TcpListener) {
        http::serve(listener, 2, move |request| {
            let gateway = self.clone();
            async move { gateway.handle(request).await }
        })
        .await;
    }

    async fn handle(&self, request: Request<Incoming>) -> Response<http::Body> {
        let uri = request.uri();
        if uri.scheme().is_some() || uri.authority().is_some() {
            return http::empty(StatusCode::BAD_REQUEST);
        }
        let advertise = match (request.method(), uri.path(), uri.query()) {
            (&Method::GET, "/info/refs", Some("service=git-upload-pack")) => true,
            (&Method::POST, "/git-upload-pack", None)
                if request
                    .headers()
                    .get(CONTENT_TYPE)
                    .is_some_and(|v| v == UPLOAD_REQUEST) =>
            {
                false
            }
            _ => return http::empty(StatusCode::FORBIDDEN),
        };
        let Ok(input) = Limited::new(request.into_body(), if advertise { 0 } else { MAX_REQUEST })
            .collect()
            .await
        else {
            return http::empty(StatusCode::PAYLOAD_TOO_LARGE);
        };
        let result = tokio::time::timeout(
            Duration::from_secs(55),
            self.upload_pack(advertise, input.to_bytes()),
        )
        .await;
        let Ok(Ok(result)) = result else {
            return http::empty(StatusCode::BAD_GATEWAY);
        };
        Response::builder()
            .header(CACHE_CONTROL, "no-store")
            .header(
                CONTENT_TYPE,
                if advertise {
                    "application/x-git-upload-pack-advertisement"
                } else {
                    "application/x-git-upload-pack-result"
                },
            )
            .body(
                Full::new(result)
                    .map_err(|never| match never {})
                    .boxed_unsync(),
            )
            .expect("static Git response headers")
    }

    async fn upload_pack(&self, advertise: bool, input: Bytes) -> io::Result<Bytes> {
        let settings = &self.settings;
        let mut command = Command::new(&settings.ssh);
        let port = settings.port.to_string();
        let known_hosts = format!("UserKnownHostsFile={}", settings.known_hosts.display());
        let mode = if advertise { "--advertise-refs " } else { "" };
        let remote = format!(
            "git-upload-pack --stateless-rpc {mode}{}",
            settings.repository
        );
        command
            .env_clear()
            .args([
                "-F",
                "/dev/null",
                "-T",
                "-p",
                &port,
                "-l",
                &settings.user,
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
                &known_hosts,
                "-o",
                "UpdateHostKeys=no",
                "-o",
                "VerifyHostKeyDNS=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ProxyCommand=none",
                "-o",
                "ProxyJump=none",
                "-o",
                "ControlMaster=no",
                "-o",
                "IdentityAgent=none",
                "-o",
                "IdentityFile=none",
                "-o",
                "PubkeyAuthentication=no",
                "-o",
                "PasswordAuthentication=no",
                "-o",
                "KbdInteractiveAuthentication=no",
                "-o",
                "GSSAPIAuthentication=no",
                "-o",
                "HostbasedAuthentication=no",
                "-o",
                "PreferredAuthentications=none",
                "--",
                &settings.host,
                &remote,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let (uid, gid) = (self.uid, self.gid);
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: these calls operate only on the forked child and use no allocation.
        unsafe {
            command.pre_exec(move || {
                if libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setresgid(gid, gid, gid) != 0
                    || libc::setresuid(uid, uid, uid) != 0
                    || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let result = async {
            let mut bytes = BytesMut::new();
            if advertise {
                bytes.extend_from_slice(ADVERTISEMENT);
            }
            let mut chunk = [0; 16384];
            loop {
                let len = stdout.read(&mut chunk).await?;
                if len == 0 {
                    break;
                }
                if bytes.len() + len > MAX_RESPONSE {
                    return Err(io::Error::other("Git response exceeds limit"));
                }
                bytes.extend_from_slice(&chunk[..len]);
            }
            Ok(bytes)
        };
        let send = async move {
            stdin.write_all(&input).await?;
            stdin.shutdown().await
        };
        let (bytes, ()) = tokio::try_join!(result, send)?;
        if !child.wait().await?.success()
            || bytes.len() == if advertise { ADVERTISEMENT.len() } else { 0 }
        {
            return Err(io::Error::other("SSH upload-pack failed"));
        }
        Ok(bytes.freeze())
    }
}

fn safe_user(user: &str) -> bool {
    !user.is_empty()
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn plain_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() > 1
        && path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
        && !path.split('/').any(|part| part == "..")
}
