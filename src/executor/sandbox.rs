use std::io::{self, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::protocol::Output;
use super::workspace::{ManagedShell, socket_filter};
use super::{BoundInput, ExecutorError, SandboxProfile};

pub(super) enum Job {
    Shell(String),
    Worker {
        executable: Arc<Path>,
        arguments: String,
        inputs: Vec<BoundInput>,
    },
}

pub(super) struct Sandbox {
    launcher: PathBuf,
    busybox: PathBuf,
    seccomp: Vec<u8>,
    slots: Arc<Semaphore>,
}

impl Sandbox {
    pub(super) fn new(launcher: &Path, busybox: &Path) -> Result<Self, ExecutorError> {
        Ok(Self {
            launcher: helper(launcher)?,
            busybox: helper(busybox)?,
            seccomp: socket_filter(false)?,
            slots: Arc::new(Semaphore::new(1)),
        })
    }

    pub(super) async fn execute(
        self: &Arc<Self>,
        profile: Arc<SandboxProfile>,
        job: Job,
        isolate_descriptors: bool,
    ) -> Result<Output, ExecutorError> {
        let slot = Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| ExecutorError::Busy)?;
        let cancel = CancellationToken::new();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let sandbox = Arc::clone(self);
        tokio::spawn(async move {
            let _slot = slot;
            sandbox
                .run(&profile, job, cancel, None, isolate_descriptors)
                .await
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) async fn run(
        &self,
        profile: &SandboxProfile,
        job: Job,
        cancel: CancellationToken,
        managed: Option<ManagedShell>,
        isolate_descriptors: bool,
    ) -> Result<Output, ExecutorError> {
        let mut launch = Command::new(&self.launcher);
        let relay_network = managed
            .as_ref()
            .is_some_and(|shell| shell.network_namespace.is_some());
        if !relay_network {
            launch.arg("--unshare-net");
        }
        launch.env_clear().args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--disable-userns",
            "--cap-drop",
            "ALL",
            "--new-session",
            "--die-with-parent",
            "--clearenv",
            "--dev-bind",
            "/dev/null",
            "/dev/null",
        ]);
        if let Some(workspace) = &profile.workspace {
            let binding = if profile.private.is_some() {
                "--bind"
            } else {
                "--ro-bind"
            };
            launch.arg(binding).arg(workspace).arg("/workspace");
        }
        for (name, (directory, writable)) in &profile.directories {
            launch
                .arg(if *writable { "--bind" } else { "--ro-bind" })
                .arg(directory)
                .arg(format!("/directories/{name}"));
        }
        if let Some(bytes) = managed
            .as_ref()
            .and_then(|shell| shell.scratch_bytes)
            .or(profile.scratch_bytes)
        {
            launch
                .arg("--size")
                .arg(bytes.to_string())
                .args(["--tmpfs", "/scratch"]);
        }
        let working_dir = if profile.workspace.is_some() {
            "/workspace"
        } else {
            "/"
        };
        // Only Bubblewrap keeps this anonymous status descriptor. Its status
        // distinguishes a setup failure from the program's own exit status.
        let status = tempfile::tempfile()?;
        let mut seccomp = tempfile::tempfile()?;
        if relay_network {
            seccomp.write_all(&socket_filter(true)?)?;
        } else {
            seccomp.write_all(&self.seccomp)?;
        }
        seccomp.rewind()?;
        launch.arg("--seccomp").arg(seccomp.as_raw_fd().to_string());
        let mut descriptors = vec![status.as_raw_fd(), seccomp.as_raw_fd()];
        let resolver = if let Some(address) = managed.as_ref().and_then(|shell| shell.resolver) {
            let mut file = tempfile::tempfile()?;
            writeln!(
                file,
                "nameserver {address}\noptions ndots:1 timeout:1 attempts:1"
            )?;
            file.rewind()?;
            descriptors.push(file.as_raw_fd());
            launch
                .arg("--ro-bind-data")
                .arg(file.as_raw_fd().to_string())
                .arg("/etc/resolv.conf");
            Some(file)
        } else {
            None
        };
        launch
            .arg("--json-status-fd")
            .arg(status.as_raw_fd().to_string());
        let mut staging = Vec::new();
        match job {
            Job::Shell(command) => {
                launch
                    .args(["--setenv", "PATH", "/bin", "--ro-bind"])
                    .arg(&self.busybox)
                    .arg("/bin/busybox");
                for applet in [
                    "sh", "ls", "cat", "grep", "sed", "awk", "head", "tail", "sort", "uniq", "cut",
                    "wc",
                ] {
                    launch
                        .args(["--symlink", "busybox"])
                        .arg(format!("/bin/{applet}"));
                }
                launch
                    .args([
                        "--remount-ro",
                        "/",
                        "--chdir",
                        working_dir,
                        "--",
                        "/bin/sh",
                        "-c",
                    ])
                    .arg(command);
            }
            Job::Worker {
                executable,
                arguments,
                inputs,
            } => {
                if !inputs.is_empty() {
                    staging = tokio::task::spawn_blocking(move || {
                        inputs
                            .into_iter()
                            .map(|input| -> io::Result<_> {
                                let mut file = tempfile::tempfile()?;
                                file.write_all(&input.bytes)?;
                                file.rewind()?;
                                Ok((input.slot, file))
                            })
                            .collect::<io::Result<Vec<_>>>()
                    })
                    .await
                    .map_err(io::Error::other)??;
                    for (slot, file) in &staging {
                        descriptors.push(file.as_raw_fd());
                        launch
                            .arg("--ro-bind-data")
                            .arg(file.as_raw_fd().to_string())
                            .arg(format!("/inputs/{slot}"));
                    }
                }
                launch
                    .arg("--ro-bind")
                    .arg(&*executable)
                    .args([
                        "/tool",
                        "--remount-ro",
                        "/",
                        "--chdir",
                        working_dir,
                        "--",
                        "/tool",
                    ])
                    .arg(arguments);
            }
        }
        if cancel.is_cancelled() {
            return Err(ExecutorError::Rejected("execution cancelled".into()));
        }
        // SAFETY: fcntl is async-signal-safe; CLOEXEC is cleared only in the
        // forked child for the descriptors Bubblewrap uses during setup.
        let parent = std::process::id() as libc::pid_t;
        let managed_deadline = managed.as_ref().and_then(|shell| shell.deadline);
        let execution_limits = managed
            .as_ref()
            .map(|shell| shell.limits)
            .unwrap_or_default();
        unsafe {
            launch.pre_exec(move || {
                if isolate_descriptors {
                    // Keep inherited descriptors usable during setup, but pass only
                    // the explicit list below to the launcher.
                    close_on_exec_from(3)?;
                }
                if let Some(managed) = &managed {
                    // "0" moves this child before it can exec the launcher.
                    if let Some(namespace) = &managed.network_namespace
                        && libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNET) != 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::write(managed.cgroup.as_raw_fd(), c"0".as_ptr().cast(), 1) != 1
                        || libc::setgroups(0, std::ptr::null()) != 0
                        || libc::setresgid(managed.gid, managed.gid, managed.gid) != 0
                        || libc::setresuid(managed.uid, managed.uid, managed.uid) != 0
                        || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                        || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::getppid() != parent {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    if let Some(limit) = managed.open_files {
                        let mut inherited = libc::rlimit {
                            rlim_cur: 0,
                            rlim_max: 0,
                        };
                        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut inherited) != 0 {
                            return Err(io::Error::last_os_error());
                        }
                        inherited.rlim_cur = inherited.rlim_cur.min(limit);
                        inherited.rlim_max = inherited.rlim_max.min(limit);
                        if libc::setrlimit(libc::RLIMIT_NOFILE, &inherited) != 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                }
                for fd in &descriptors {
                    if libc::fcntl(*fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut child = launch
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| ExecutorError::Isolation(error.to_string()))?;
        drop(staging);
        drop(seccomp);
        drop(resolver);
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let wall_time = execution_limits.wall_time.unwrap_or(profile.timeout.value);
        let output_limit = execution_limits
            .output_bytes_per_stream
            .unwrap_or(profile.output_limit.value);
        let deadline = managed_deadline.unwrap_or_else(|| tokio::time::Instant::now() + wall_time);
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ExecutorError::Rejected("execution cancelled".into())),
            _ = tokio::time::sleep_until(deadline) => Err(ExecutorError::Timeout),
            result = async { tokio::try_join!(
                    async { Ok(child.wait().await?) },
                    read_output(stdout, output_limit),
                    read_output(stderr, output_limit),
                ) } => result,
        };
        let (exit, stdout, stderr) = match result {
            Ok(output) => output,
            Err(error) => {
                let _ = child.kill().await;
                return Err(error);
            }
        };
        let mut bytes = [0; 4096];
        let length = status.read_at(&mut bytes, 0)?;
        let launched = bytes[..length].split(|byte| *byte == b'\n').any(|line| {
            serde_json::from_slice::<serde_json::Value>(line)
                .is_ok_and(|value| value["exit-code"].is_i64())
        });
        if !launched {
            let diagnostic: String = stderr.trim().chars().take(1024).collect();
            return Err(ExecutorError::Isolation(if diagnostic.is_empty() {
                "Bubblewrap did not confirm startup".into()
            } else {
                diagnostic
            }));
        }
        Ok(Output {
            exit_code: exit.code(),
            stdout,
            stderr,
        })
    }
}

pub(super) fn close_on_exec_from(first: u32) -> io::Result<()> {
    // SAFETY: close_range takes integer arguments and does not close or access pointers.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            first,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

async fn read_output(
    stream: impl AsyncRead + Unpin,
    limit: usize,
) -> Result<String, ExecutorError> {
    let mut output = Vec::new();
    stream
        .take(limit as u64 + 1)
        .read_to_end(&mut output)
        .await?;
    if output.len() > limit {
        return Err(ExecutorError::OutputLimit);
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

fn helper(path: &Path) -> Result<PathBuf, ExecutorError> {
    let source = |source| ExecutorError::Helper {
        path: path.into(),
        source,
    };
    let resolved = path.canonicalize().map_err(source)?;
    let metadata = resolved.metadata().map_err(source)?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o6000 != 0
        || metadata.permissions().mode() & 0o111 == 0
    {
        return Err(source(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular, non-setuid/non-setgid executable",
        )));
    }
    Ok(resolved)
}
