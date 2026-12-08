use std::fs::{self, DirBuilder, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use taru::executor::SHARED_EXECUTION_MAX_SECONDS;
use uuid::Uuid;

use crate::{Result, require_root};

pub const WAIT: Duration = Duration::from_secs(20);
pub const LEASE: Duration = Duration::from_secs(30);

pub struct Limits {
    pub runtime: Duration,
    pub runtime_configured: bool,
}

impl Limits {
    pub fn from_environment() -> Result<Self> {
        let (runtime, runtime_configured) = match std::env::var("TARU_ASK_MAX_RUNTIME_SECS") {
            Ok(value) => (Duration::from_secs(value.parse()?), true),
            Err(std::env::VarError::NotPresent) => (LEASE, false),
            Err(error) => return Err(error.into()),
        };
        if runtime.is_zero() || runtime > Duration::from_secs(SHARED_EXECUTION_MAX_SECONDS) {
            return Err(format!(
                "TARU_ASK_MAX_RUNTIME_SECS must be between 1 and {SHARED_EXECUTION_MAX_SECONDS}"
            )
            .into());
        }
        Ok(Self {
            runtime,
            runtime_configured,
        })
    }
}

pub struct Review {
    pub uid: u32,
    pub key: [u8; 8],
    pub revision: u32,
    pub session: Option<Uuid>,
}

pub struct Ask(PathBuf);

#[derive(Clone, Copy)]
pub enum Approval {
    Once,
    Session(Uuid),
}

impl Ask {
    pub fn publish(
        root: &Path,
        review: Review,
        resource: (&str, &Path),
        command: &str,
        limits: &Limits,
    ) -> Result<Self> {
        let id = Uuid::new_v4();
        let path = root.join(id.to_string());
        DirBuilder::new().mode(0o700).create(&path)?;
        let request = Self(path);
        if let Some(session) = review.session {
            symlink(session.to_string(), request.0.join("session"))?;
        }
        fs::write(
            request.0.join("preview"),
            json!({
                "id": id.to_string(), "app_uid": review.uid, "cgroup": u64::from_ne_bytes(review.key),
                "resource": resource.0, "file": resource.1, "action": "read",
                "command": command, "lease_seconds": LEASE.as_secs(), "policy_link": review.revision,
                "max_runtime_seconds": limits.runtime.as_secs(),
                "review_session": review.session.map(|id| id.to_string()),
            })
            .to_string(),
        )?;
        fs::rename(request.0.join("preview"), request.0.join("description"))?;
        Ok(request)
    }

    pub async fn wait(&self) -> Result<Approval> {
        let deadline = tokio::time::Instant::now() + WAIT;
        while tokio::time::Instant::now() < deadline {
            match fs::read_link(self.0.join("decision")) {
                Ok(decision) => {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    return match decision.to_str() {
                        Some("approve") => Ok(Approval::Once),
                        Some("deny") => Err("read request denied".into()),
                        _ => Ok(Approval::Session(parse_session(&decision)?)),
                    };
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err("read approval timed out".into())
    }

    pub fn revoked(&self) -> Result<bool> {
        match self.0.join("revoked").symlink_metadata() {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

fn parse_session(path: &Path) -> Result<Uuid> {
    Ok(Uuid::parse_str(
        path.to_str().ok_or("invalid review session ID")?,
    )?)
}

pub fn session(root: &Path) -> Result<Option<Uuid>> {
    match fs::read_link(root.join("session")) {
        Ok(id) => Ok(Some(parse_session(&id)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// Serialize completed host revocations with lease insertion/renewal. Never
// wait behind a stopped peer while holding a command or a reviewer open.
pub fn lock_decisions(root: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("decisions.lock"))?;
    // SAFETY: the descriptor is live and retained by the caller.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!(
            "cannot lock review decisions; retry if busy: {}",
            std::io::Error::last_os_error()
        )
        .into());
    }
    Ok(lock)
}

impl Drop for Ask {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn trusted_directory(path: &Path) -> Result<()> {
    if !path.is_absolute() || path.canonicalize()? != path {
        return Err("service state requires a canonical absolute directory".into());
    }
    for ancestor in path.ancestors() {
        let meta = ancestor.symlink_metadata()?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(format!(
                "service directory must be root-controlled: {}",
                ancestor.display()
            )
            .into());
        }
    }
    Ok(())
}

fn approval_path(socket: &Path) -> Result<PathBuf> {
    let parent = socket.parent().ok_or("socket needs a parent")?;
    trusted_directory(parent)?;
    Ok(parent.join("approvals"))
}

pub fn root(socket: &Path) -> Result<PathBuf> {
    let root = approval_path(socket)?;
    match DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    check_private(&root)?;
    Ok(root)
}

fn check_private(root: &Path) -> Result<()> {
    let meta = root.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o077 != 0 {
        return Err("approval directory must be private and root-owned".into());
    }
    Ok(())
}

pub fn reset(root: &Path) -> Result<()> {
    match fs::remove_file(root.join("session")) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| Uuid::parse_str(name).is_ok())
            && entry.file_type()?.is_dir()
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

pub fn review(socket: &Path, command: &str, id: Option<&str>) -> Result<()> {
    require_root()?;
    let root = approval_path(socket)?;
    check_private(&root)?;
    match command {
        "open-session" => {
            let id = Uuid::new_v4();
            symlink(id.to_string(), root.join("session"))?;
            println!("{id}");
            return Ok(());
        }
        "close-session" => {
            let _lock = lock_decisions(&root)?;
            fs::remove_file(root.join("session"))?;
            return Ok(());
        }
        _ => (),
    }
    if command == "pending" {
        for entry in fs::read_dir(root)? {
            let path = entry?.path();
            if path
                .join("decision")
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                && let Ok(description) = fs::read_to_string(path.join("description"))
            {
                println!("{description}");
            }
        }
        return Ok(());
    }
    let id = Uuid::parse_str(id.ok_or("expected request UUID")?)?;
    let path = root.join(id.to_string());
    if !path.join("description").is_file() {
        return Err("approval request is no longer active".into());
    }
    match command {
        "approve" | "deny" => symlink(command, path.join("decision"))?,
        "approve-for-session" => {
            let id = fs::read_link(path.join("session"))
                .map_err(|_| "request was not made in a review session")?;
            if session(&root)? != Some(parse_session(&id)?) {
                return Err("request review session is no longer active".into());
            }
            symlink(id, path.join("decision"))?;
        }
        "revoke" => {
            let _lock = lock_decisions(&root)?;
            let decision = fs::read_link(path.join("decision"))?;
            if decision != Path::new("approve") && parse_session(&decision).is_err() {
                return Err("only an approved request can be revoked".into());
            }
            symlink("revoked", path.join("revoked"))?;
        }
        _ => return Err("unknown review command".into()),
    }
    Ok(())
}
