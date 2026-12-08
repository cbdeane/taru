use std::fs::File;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;

use super::protocol::{self, MAX_REQUEST, Request, Response};
use super::sandbox::{Job, Sandbox};
use super::{
    ExecutionBackend, ExecutionPolicy, ExecutorError, PolicyLimit, PolicySource,
    SHARED_EXECUTION_MAX_SECONDS, SandboxProfile, valid_command,
};

/// Serves one local `workspace` profile over a Unix socket in a private directory.
///
/// Use a directory accessible only to the trusted app account. The broker
/// serializes invocations. Its launcher, static BusyBox and workspace paths
/// must come from trusted configuration. It does not remove an existing socket.
pub async fn serve_workspace(
    socket: impl AsRef<Path>,
    bubblewrap: impl AsRef<Path>,
    static_busybox: impl AsRef<Path>,
    workspace: impl AsRef<Path>,
) -> Result<(), ExecutorError> {
    let sandbox = Arc::new(Sandbox::new(bubblewrap.as_ref(), static_busybox.as_ref())?);
    let root = super::bundled::directory(workspace.as_ref())?;
    let socket = std::path::absolute(socket.as_ref())?;
    let parent = socket
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid socket path"))?
        .canonicalize()?;
    if parent.metadata()?.permissions().mode() & 0o077 != 0 || parent.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "socket must be in a private directory outside the workspace",
        )
        .into());
    }
    let filename = socket
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid socket path"))?;
    let listener = UnixListener::bind(parent.join(filename))?;
    let profile = Arc::new(SandboxProfile {
        workspace: Some(root),
        ..SandboxProfile::new().scratch().build()?
    });
    loop {
        let (mut stream, _) = listener.accept().await?;
        let Ok(Ok(request)) = tokio::time::timeout(
            Duration::from_secs(2),
            protocol::read(&mut stream, MAX_REQUEST),
        )
        .await
        else {
            continue;
        };
        let response = match request {
            Request::Ping => Response::Ready,
            Request::Inspect {
                profile: name,
                worker: None,
            } if name == "workspace" => Response::Policy(Box::new(profile.policy(
                ExecutionBackend::LocalBroker,
                &name,
                None,
            ))),
            Request::Run {
                profile: name,
                command,
            } if name == "workspace" && valid_command(&command) => {
                tokio::select! {
                    biased;
                    // EOF (client cancellation) or extra data ends this one-request connection.
                    _ = stream.read_u8() => continue,
                    result = sandbox.execute(Arc::clone(&profile), Job::Shell(command), false) => {
                        match result {
                            Ok(output) => Response::Output(output),
                            Err(error) => Response::Error { reason: error.to_string() },
                        }
                    }
                }
            }
            _ => Response::Error {
                reason: "invalid command or unauthorized profile".into(),
            },
        };
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            protocol::write(&mut stream, &response),
        )
        .await;
    }
}

/// Optional operator limits for shared executions.
#[derive(Clone, Copy, Default)]
pub struct SharedExecutionLimits {
    pub(super) wall_time: Option<Duration>,
    pub(super) output_bytes_per_stream: Option<usize>,
}

impl SharedExecutionLimits {
    // Both streams must fit the 512 KiB response frame even if every input
    // byte expands to a six-byte JSON escape.
    pub const MAX_OUTPUT_BYTES_PER_STREAM: usize = {
        let bytes = 40 * 1024;
        assert!(bytes * 2 * 6 + 1024 <= protocol::MAX_RESPONSE);
        bytes
    };

    pub fn new(
        wall_time: Option<Duration>,
        output_bytes_per_stream: Option<usize>,
    ) -> Result<Self, ExecutorError> {
        if wall_time.is_some_and(|limit| {
            limit.is_zero() || limit > Duration::from_secs(SHARED_EXECUTION_MAX_SECONDS)
        }) {
            return Err(ExecutorError::Configuration(format!(
                "shared execution timeout must be positive and at most {SHARED_EXECUTION_MAX_SECONDS} seconds"
            )));
        }
        if output_bytes_per_stream
            .is_some_and(|limit| !(1..=Self::MAX_OUTPUT_BYTES_PER_STREAM).contains(&limit))
        {
            return Err(ExecutorError::Configuration(format!(
                "shared execution output limit must be between 1 and {} bytes per stream",
                Self::MAX_OUTPUT_BYTES_PER_STREAM
            )));
        }
        Ok(Self {
            wall_time,
            output_bytes_per_stream,
        })
    }

    pub fn describe(self, policy: &mut super::ProfileLimits) {
        if let Some(value) = self.wall_time {
            policy.wall_time = PolicyLimit {
                value,
                source: PolicySource::Operator,
            };
        }
        if let Some(value) = self.output_bytes_per_stream {
            policy.output_bytes_per_stream = PolicyLimit {
                value,
                source: PolicySource::Operator,
            };
        }
    }
}

/// Host-verified placement and credentials for one protected shell.
pub struct ManagedShell {
    pub(super) cgroup: File,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) deadline: Option<tokio::time::Instant>,
    pub(super) network_namespace: Option<File>,
    pub(super) resolver: Option<std::net::Ipv4Addr>,
    pub(super) open_files: Option<libc::rlim_t>,
    pub(super) scratch_bytes: Option<u64>,
    pub(super) limits: SharedExecutionLimits,
}

impl ManagedShell {
    /// `cgroup` is an open, writable `cgroup.procs` for the registered execution.
    pub fn new(cgroup: File, uid: u32, gid: u32) -> Result<Self, ExecutorError> {
        if uid == 0 || gid == 0 {
            return Err(ExecutorError::Configuration(
                "shared shells require non-root credentials".into(),
            ));
        }
        Ok(Self {
            cgroup,
            uid,
            gid,
            deadline: None,
            network_namespace: None,
            resolver: None,
            open_files: None,
            scratch_bytes: None,
            limits: SharedExecutionLimits::default(),
        })
    }

    /// Sets the host's ordinary wall-time and per-stream collection caps.
    pub fn with_execution_limits(mut self, limits: SharedExecutionLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Cap open descriptors per process, including descendants, without increasing inherited limits.
    pub fn limit_open_files(mut self, limit: u32) -> Result<Self, ExecutorError> {
        if limit == 0 {
            return Err(ExecutorError::Configuration(
                "open-file limit must be positive".into(),
            ));
        }
        self.open_files = Some(libc::rlim_t::from(limit));
        Ok(self)
    }

    /// Set the host-approved capacity of the shell's private scratch tmpfs.
    pub fn limit_scratch(mut self, bytes: u64) -> Result<Self, ExecutorError> {
        if bytes == 0 {
            return Err(ExecutorError::Configuration(
                "scratch capacity must be positive".into(),
            ));
        }
        self.scratch_bytes = Some(bytes);
        Ok(self)
    }

    /// Overrides the default shell timeout with a host-approved hard deadline.
    pub fn expires_at(mut self, deadline: tokio::time::Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Use a host-created isolated network namespace with no external route.
    /// The trusted broker is responsible for configuring and retaining its relays.
    pub fn isolated_network(mut self, namespace: File) -> Self {
        self.network_namespace = Some(namespace);
        self
    }

    /// Use a loopback resolver supplied by the trusted execution host.
    pub fn isolated_resolver(
        mut self,
        resolver: std::net::Ipv4Addr,
    ) -> Result<Self, ExecutorError> {
        if self.network_namespace.is_none() || !resolver.is_loopback() {
            return Err(ExecutorError::Configuration(
                "resolver requires an isolated network and a loopback address".into(),
            ));
        }
        self.resolver = Some(resolver);
        Ok(self)
    }
}

/// The trusted host service owns registration and whole-cgroup teardown.
pub trait SharedShellPolicy {
    fn verify(&self) -> Result<(), ExecutorError>;
    fn prepare(
        &self,
        command: &str,
        read_resource: Option<&str>,
    ) -> impl Future<Output = Result<ManagedShell, ExecutorError>>;
    fn cleanup(&self) -> Result<(), ExecutorError>;

    /// Adds operator controls to the backend snapshot for an authenticated request.
    fn inspect(&self, _snapshot: &mut ExecutionPolicy) -> Result<(), ExecutorError> {
        Err(ExecutorError::Rejected(
            "this host policy does not expose a snapshot".into(),
        ))
    }

    /// Checks requirements against the shell policy or, when `worker` is true,
    /// the worker policy for `profile`. Called at preflight and invocation.
    fn check_requirements(
        &self,
        profile: &str,
        worker: bool,
        requirements: &[super::ExecutionRequirement],
    ) -> Result<(), ExecutorError> {
        let _ = worker;
        if let Some(requirement) = requirements.first() {
            return Err(ExecutorError::Rejected(format!(
                "profile `{profile}` does not advertise {requirement:?}"
            )));
        }
        Ok(())
    }

    /// Resolve a host-approved executable and profile pair.
    fn worker(&self, worker: &str, profile: &str) -> Result<Arc<Path>, ExecutorError> {
        let _ = (worker, profile);
        Err(ExecutorError::ExecutableUnsupported)
    }

    fn prepare_worker(
        &self,
        profile: &str,
    ) -> impl Future<Output = Result<ManagedShell, ExecutorError>> {
        let _ = profile;
        async { Err(ExecutorError::ExecutableUnsupported) }
    }
}

/// Serves the BPF-required protocol for one authenticated app UID and one workspace.
pub async fn serve_shared_workspace(
    listener: UnixListener,
    app_uid: u32,
    bubblewrap: &Path,
    static_busybox: &Path,
    workspace: &Path,
    policy: impl SharedShellPolicy,
) -> Result<(), ExecutorError> {
    let sandbox = Sandbox::new(bubblewrap, static_busybox)?;
    let profile = SandboxProfile {
        workspace: Some(super::bundled::directory(workspace)?),
        ..SandboxProfile::new().scratch().build()?
    };
    let worker_profile = SandboxProfile::new().build()?;
    policy.verify()?;
    policy.cleanup()?;
    loop {
        let (mut stream, _) = listener.accept().await?;
        if !stream.peer_cred().is_ok_and(|cred| cred.uid() == app_uid) {
            continue;
        }
        let Ok(Ok(request)) = tokio::time::timeout(
            Duration::from_secs(2),
            protocol::read(&mut stream, MAX_REQUEST),
        )
        .await
        else {
            continue;
        };
        let result = match request {
            Request::Ping => policy.verify().map(|_| Response::SharedReady),
            Request::Inspect {
                profile: name,
                worker,
            } => policy.verify().and_then(|()| {
                let selected = if let Some(worker) = &worker {
                    policy.worker(worker, &name)?;
                    &worker_profile
                } else if name == "workspace" {
                    &profile
                } else {
                    return Err(ExecutorError::UnknownProfile(name));
                };
                let mut snapshot = selected.policy(ExecutionBackend::HostService, &name, worker);
                policy.inspect(&mut snapshot)?;
                Ok(Response::Policy(Box::new(snapshot)))
            }),
            Request::CheckShell {
                profile,
                requirements,
            } if profile == "workspace" => policy
                .verify()
                .and_then(|()| policy.check_requirements(&profile, false, &requirements))
                .map(|()| Response::SharedReady),
            Request::CheckWorker {
                worker,
                profile,
                requirements,
            } => policy.verify().and_then(|()| {
                policy.worker(&worker, &profile)?;
                policy.check_requirements(&profile, true, &requirements)?;
                Ok(Response::SharedReady)
            }),
            Request::RunWorker {
                worker,
                profile,
                arguments,
                requirements,
            } => {
                match policy.worker(&worker, &profile).and_then(|executable| {
                    policy.check_requirements(&profile, true, &requirements)?;
                    if arguments.len() > super::protocol::MAX_WORKER_ARGUMENTS
                        || !serde_json::from_str::<serde_json::Value>(&arguments)
                            .is_ok_and(|value| value.is_object())
                    {
                        return Err(ExecutorError::Input(
                            "expected a bounded JSON object for worker arguments".into(),
                        ));
                    }
                    Ok(executable)
                }) {
                    Ok(executable) => {
                        let result = tokio::select! {
                            biased;
                            _ = stream.read_u8() => Err(ExecutorError::Rejected("client disconnected".into())),
                            error = monitor_enforcement(&policy) => Err(error),
                            result = async {
                                let managed = policy.prepare_worker(&profile).await?;
                                let job = Job::Worker { executable, arguments, inputs: Vec::new() };
                                sandbox.run(&worker_profile, job, CancellationToken::new(), Some(managed), true).await.map(Response::Output)
                            } => result,
                        };
                        policy.cleanup()?;
                        result
                    }
                    Err(error) => Err(error),
                }
            }
            Request::RunShared {
                profile: name,
                command,
                read_resource,
                requirements,
            } if name == "workspace" && valid_command(&command) => {
                let result = tokio::select! {
                    biased;
                    _ = stream.read_u8() => Err(ExecutorError::Rejected("client disconnected".into())),
                    error = monitor_enforcement(&policy) => Err(error),
                    result = async {
                        policy.check_requirements(&name, false, &requirements)?;
                        let managed = policy.prepare(&command, read_resource.as_deref()).await?;
                        let deadline = managed.deadline;
                        tokio::select! {
                            biased;
                            _ = lease_expiry(deadline) => Err(ExecutorError::Rejected("read grant expired".into())),
                            result = sandbox.run(&profile, Job::Shell(command), CancellationToken::new(), Some(managed), true) => result.map(Response::Output),
                        }
                    } => result,
                };
                // Also clean up partial preparation. Stop serving if it cannot be reconciled.
                policy.cleanup()?;
                result
            }
            _ => Err(ExecutorError::Rejected(
                "invalid command or unauthorized shared profile".into(),
            )),
        };
        let response = result.unwrap_or_else(|error| Response::Error {
            reason: match error {
                ExecutorError::Rejected(reason) => reason,
                other => other.to_string(),
            },
        });
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            protocol::write(&mut stream, &response),
        )
        .await;
    }
}

#[cfg(test)]
mod tests;

async fn lease_expiry(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn monitor_enforcement(policy: &impl SharedShellPolicy) -> ExecutorError {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Err(error) = policy.verify() {
            return error;
        }
    }
}

// A small deny filter supplements the network namespace: it also prevents
// connecting to pathname Unix sockets inside the mounted workspace.
pub(super) fn socket_filter(relay_network: bool) -> io::Result<Vec<u8>> {
    let architecture = match std::env::consts::ARCH {
        "x86_64" => 0xc000_003e,
        "aarch64" if cfg!(target_endian = "little") => 0xc000_00b7,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported seccomp architecture",
            ));
        }
    };
    const LOAD_WORD: u16 = 0x20;
    const EQ: u16 = 0x15;
    const TEST_BITS: u16 = 0x45;
    const RET: u16 = 0x06;
    const KILL_PROCESS: u32 = 0x8000_0000;
    const ALLOW: u32 = 0x7fff_0000;
    const DENY: u32 = 0x0005_0000 | libc::EPERM as u32;
    let mut bytes = Vec::new();
    let mut instruction = |code: u16, yes, no, value: u32| {
        bytes.extend(code.to_ne_bytes());
        bytes.extend([yes, no]);
        bytes.extend(value.to_ne_bytes());
    };
    instruction(LOAD_WORD, 0, 0, 4); // seccomp_data.arch
    instruction(EQ, 1, 0, architecture);
    instruction(RET, 0, 0, KILL_PROCESS);
    instruction(LOAD_WORD, 0, 0, 0); // seccomp_data.nr
    instruction(TEST_BITS, 0, 1, 0x4000_0000); // x32 ABI
    instruction(RET, 0, 0, KILL_PROCESS);
    for syscall in [
        libc::SYS_socketpair,
        libc::SYS_io_uring_setup,
        libc::SYS_listen,
    ] {
        instruction(EQ, 0, 1, syscall as u32);
        instruction(RET, 0, 0, DENY);
    }
    if relay_network {
        instruction(EQ, 0, 14, libc::SYS_socket as u32);
        instruction(LOAD_WORD, 0, 0, 16); // args[0]: domain
        instruction(EQ, 0, 11, libc::AF_INET as u32);
        instruction(LOAD_WORD, 0, 0, 24); // args[1]: type
        instruction(0x54, 0, 0, 0xf); // remove SOCK_NONBLOCK and SOCK_CLOEXEC
        instruction(EQ, 0, 4, libc::SOCK_STREAM as u32);
        instruction(LOAD_WORD, 0, 0, 32); // args[2]: protocol
        instruction(EQ, 7, 0, 0);
        instruction(EQ, 6, 0, libc::IPPROTO_TCP as u32);
        instruction(RET, 0, 0, DENY);
        instruction(EQ, 0, 3, libc::SOCK_DGRAM as u32);
        instruction(LOAD_WORD, 0, 0, 32);
        instruction(EQ, 2, 0, 0);
        instruction(EQ, 1, 0, libc::IPPROTO_UDP as u32);
        instruction(RET, 0, 0, DENY);
    } else {
        instruction(EQ, 0, 1, libc::SYS_socket as u32);
        instruction(RET, 0, 0, DENY);
    }
    instruction(RET, 0, 0, ALLOW);
    Ok(bytes)
}
