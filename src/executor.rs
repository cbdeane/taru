//! Executors for Taru's shell and executable-backed tools.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

use schemars::{JsonSchema, schema_for};
use serde::Deserialize;

use crate::error::ProviderError;
use crate::{ApprovalRule, Tool, ToolDefinition};

mod bundled;
mod checkout;
mod executable;
mod policy;
#[cfg(target_os = "linux")]
mod sandbox;
pub use bundled::{BundledExecutor, ExecutionLimits, SandboxProfile, SandboxProfileBuilder};
pub use checkout::Permission;
pub use executable::{BoundInput, ExecutableTool};
pub(crate) use executable::{Executable, PreparedExecution};
pub use policy::{
    ExecutionBackend, ExecutionPolicy, NetworkService, PolicyLimit, PolicySource, ProfileLimits,
    ProtectedRead, WorkspaceAccess,
};
#[cfg(unix)]
mod protocol;
#[cfg(unix)]
use protocol::MAX_WORKER_ARGUMENTS;
#[cfg(not(unix))]
const MAX_WORKER_ARGUMENTS: usize = 8192;
#[cfg(target_os = "linux")]
mod workspace;
#[cfg(target_os = "linux")]
pub use workspace::serve_workspace;
#[cfg(target_os = "linux")]
pub use workspace::{
    ManagedShell, SharedExecutionLimits, SharedShellPolicy, serve_shared_workspace,
};

/// Largest host-configurable execution window supported by the shared protocol.
pub const SHARED_EXECUTION_MAX_SECONDS: u64 = 600;

pub(crate) const SHELL_TOOL: &str = "taru_shell";
pub(crate) const PUBLISH_TOOL: &str = "taru_publish_file";
pub(crate) const DOWNLOAD_TOOL: &str = "taru_download";
pub(crate) const APPLY_TOOL: &str = "taru_apply_changes";

/// An enforcement property required by one shell or executable registration.
/// Requirements do not grant access or change an executor's policy.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ExecutionRequirement {
    /// No network access from the sandbox, including through configured relays.
    /// This does not restrict artifact staging by the trusted executor.
    NoNetwork,
    /// A named host-protected file can only be opened after host review.
    HostReadApproval(String),
}

/// An app-selected backend. A bundled executor never falls back to a broker or host shell.
#[derive(Clone)]
pub enum Executor {
    Broker(LinuxExecutor),
    Bundled(BundledExecutor),
}

impl From<LinuxExecutor> for Executor {
    fn from(executor: LinuxExecutor) -> Self {
        Self::Broker(executor)
    }
}

impl From<BundledExecutor> for Executor {
    fn from(executor: BundledExecutor) -> Self {
        Self::Bundled(executor)
    }
}

/// Address of a trusted local executor. Each call opens its own connection.
#[derive(Clone)]
pub struct LinuxExecutor {
    #[cfg(unix)]
    socket: PathBuf,
    #[cfg(unix)]
    shared: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("executor transport: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "Shared BPF executor unavailable at {path}: {source}. On the hosting node, check: systemctl status taru-init taru-policy"
    )]
    SharedUnavailable {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid executor protocol data: {0}")]
    Json(#[from] serde_json::Error),
    #[error("executor operation timed out")]
    Timeout,
    #[error("executor transport deadline exceeded")]
    TransportTimeout,
    #[error("executor refused the request: {0}")]
    Rejected(String),
    #[error("unexpected executor response")]
    Protocol,
    #[error("Unix sockets are unavailable on this platform")]
    Unsupported,
    #[error("bundled confinement is unsupported on this host")]
    UnsupportedSandbox,
    #[error("invalid sandbox configuration: {0}")]
    Configuration(String),
    #[error("required bundled helper `{path}` is unavailable: {source}")]
    Helper {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("unknown sandbox profile `{0}`")]
    UnknownProfile(String),
    #[error("this executor does not support executable-backed tools")]
    ExecutableUnsupported,
    #[error("executor is busy")]
    Busy,
    #[error("sandbox could not launch the command: {0}")]
    Isolation(String),
    #[error("sandbox output limit exceeded")]
    OutputLimit,
    #[error("could not bind tool input: {0}")]
    Input(String),
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShellCommand {
    command: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SharedShellCommand {
    command: String,
    /// Explicitly request read access to one host-configured resource by name.
    read_resource: Option<String>,
}
fn valid_command(command: &str) -> bool {
    !command.trim().is_empty() && command.len() <= 8192 && !command.contains('\0')
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn shared_socket_errors_are_actionable_on_connect_and_readiness_check() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("executor.sock");
        let Err(error) = LinuxExecutor::connect_shared(&socket).await else {
            panic!("missing socket must fail");
        };
        assert!(
            error
                .to_string()
                .contains("systemctl status taru-init taru-policy")
        );
        assert!(matches!(
            error,
            ExecutorError::SharedUnavailable { path, source }
                if path == socket && source.kind() == ErrorKind::NotFound
        ));
        assert!(matches!(
            LinuxExecutor::connect(&socket).await,
            Err(ExecutorError::Io(source)) if source.kind() == ErrorKind::NotFound
        ));

        drop(UnixListener::bind(&socket).unwrap());
        let executor = Executor::from(LinuxExecutor {
            socket: socket.clone(),
            shared: true,
        });
        assert!(matches!(
            executor.check_shell_readiness("workspace", &[]).await,
            Err(ExecutorError::SharedUnavailable { path, source })
                if path == socket && source.kind() == ErrorKind::ConnectionRefused
        ));
    }

    #[tokio::test]
    async fn unverified_broker_cannot_satisfy_a_required_guarantee() {
        let executor = Executor::from(LinuxExecutor {
            socket: PathBuf::new(),
            shared: false,
        });
        assert!(matches!(
            executor.check_shell_readiness("workspace", &[ExecutionRequirement::NoNetwork]).await,
            Err(ExecutorError::Configuration(reason)) if reason.contains("NoNetwork")
        ));
    }
}

impl LinuxExecutor {
    /// Checks the broker protocol at an app-controlled Unix socket path.
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self, ExecutorError> {
        Self::connect_mode(path.as_ref(), false).await
    }

    /// Requires the host-managed BPF workspace service. Never accepts the local broker.
    pub async fn connect_shared(path: impl AsRef<Path>) -> Result<Self, ExecutorError> {
        Self::connect_mode(path.as_ref(), true).await
    }

    async fn connect_mode(path: &Path, shared: bool) -> Result<Self, ExecutorError> {
        #[cfg(unix)]
        {
            let executor = Self {
                socket: std::path::absolute(path)?,
                shared,
            };
            match (shared, executor.request(protocol::Request::Ping).await?) {
                (false, protocol::Response::Ready) | (true, protocol::Response::SharedReady) => {
                    Ok(executor)
                }
                (_, protocol::Response::Error { reason }) => Err(ExecutorError::Rejected(reason)),
                _ => Err(ExecutorError::Protocol),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (path, shared);
            Err(ExecutorError::Unsupported)
        }
    }

    #[cfg(unix)]
    async fn request(
        &self,
        request: protocol::Request,
    ) -> Result<protocol::Response, ExecutorError> {
        use std::time::Duration;
        use tokio::net::UnixStream;

        let deadline = match request {
            protocol::Request::Ping
            | protocol::Request::CheckShell { .. }
            | protocol::Request::CheckWorker { .. }
            | protocol::Request::Inspect { .. } => Duration::from_secs(5),
            protocol::Request::RunShared {
                read_resource: Some(_),
                ..
            } => Duration::from_secs(SHARED_EXECUTION_MAX_SECONDS + 25),
            protocol::Request::RunShared { .. } | protocol::Request::RunWorker { .. } => {
                Duration::from_secs(SHARED_EXECUTION_MAX_SECONDS + 5)
            }
            _ => Duration::from_secs(35),
        };
        tokio::time::timeout(deadline, async {
            let mut stream = UnixStream::connect(&self.socket).await.map_err(|source| {
                if self.shared
                    && matches!(
                        source.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    )
                {
                    ExecutorError::SharedUnavailable {
                        path: self.socket.clone(),
                        source,
                    }
                } else {
                    ExecutorError::Io(source)
                }
            })?;
            if self.shared && stream.peer_cred()?.uid() != 0 {
                return Err(ExecutorError::Rejected(
                    "shared executor must be a host administrator service".into(),
                ));
            }
            protocol::write(&mut stream, &request).await?;
            protocol::read(&mut stream, protocol::MAX_RESPONSE).await
        })
        .await
        .map_err(|_| ExecutorError::TransportTimeout)?
    }

    #[cfg(unix)]
    async fn inspect(
        &self,
        profile: &str,
        worker: Option<&str>,
    ) -> Result<ExecutionPolicy, ExecutorError> {
        let backend = if self.shared {
            ExecutionBackend::HostService
        } else {
            ExecutionBackend::LocalBroker
        };
        match self
            .request(protocol::Request::Inspect {
                profile: profile.into(),
                worker: worker.map(str::to_owned),
            })
            .await?
        {
            protocol::Response::Policy(policy)
                if policy.backend == backend
                    && policy.profile == profile
                    && policy.worker.as_deref() == worker =>
            {
                Ok(*policy)
            }
            protocol::Response::Error { reason } => Err(ExecutorError::Rejected(reason)),
            _ => Err(ExecutorError::Protocol),
        }
    }

    pub(super) async fn check_worker(
        &self,
        worker: &str,
        profile: &str,
        requirements: &[ExecutionRequirement],
    ) -> Result<(), ExecutorError> {
        #[cfg(unix)]
        {
            return match self
                .request(protocol::Request::CheckWorker {
                    worker: worker.into(),
                    profile: profile.into(),
                    requirements: requirements.to_vec(),
                })
                .await?
            {
                protocol::Response::SharedReady => Ok(()),
                protocol::Response::Error { reason } => Err(ExecutorError::Rejected(reason)),
                _ => Err(ExecutorError::Protocol),
            };
        }
        #[cfg(not(unix))]
        {
            let _ = (worker, profile, requirements);
            Err(ExecutorError::Unsupported)
        }
    }

    pub(super) async fn run_worker(
        &self,
        worker: String,
        profile: String,
        arguments: String,
        requirements: Vec<ExecutionRequirement>,
    ) -> Result<serde_json::Value, ExecutorError> {
        #[cfg(unix)]
        {
            return match self
                .request(protocol::Request::RunWorker {
                    worker,
                    profile,
                    arguments,
                    requirements,
                })
                .await?
            {
                protocol::Response::Output(output) => Ok(serde_json::to_value(output)?),
                protocol::Response::Error { reason } => Err(ExecutorError::Rejected(reason)),
                _ => Err(ExecutorError::Protocol),
            };
        }
        #[cfg(not(unix))]
        {
            let _ = (worker, profile, arguments, requirements);
            Err(ExecutorError::Unsupported)
        }
    }

    async fn run(
        &self,
        profile: String,
        command: String,
        read_resource: Option<String>,
        requirements: Vec<ExecutionRequirement>,
    ) -> Result<serde_json::Value, ExecutorError> {
        #[cfg(unix)]
        {
            let request = if self.shared {
                protocol::Request::RunShared {
                    profile,
                    command,
                    read_resource,
                    requirements,
                }
            } else {
                protocol::Request::Run { profile, command }
            };
            match self.request(request).await? {
                protocol::Response::Output(output) => Ok(serde_json::to_value(output)?),
                protocol::Response::Error { reason } => Err(ExecutorError::Rejected(reason)),
                _ => Err(ExecutorError::Protocol),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (profile, command, read_resource, requirements);
            Err(ExecutorError::Unsupported)
        }
    }
}

impl Executor {
    /// Inspects a bundled profile or the shell policy of a broker.
    /// This does not launch a command, stage data, or request approval.
    pub async fn inspect_profile(&self, profile: &str) -> Result<ExecutionPolicy, ExecutorError> {
        match self {
            Self::Bundled(local) => {
                Ok(local
                    .get_profile(profile)?
                    .policy(ExecutionBackend::Bundled, profile, None))
            }
            #[cfg(unix)]
            Self::Broker(broker) => broker.inspect(profile, None).await,
            #[cfg(not(unix))]
            Self::Broker(_) => Err(ExecutorError::Unsupported),
        }
    }

    /// Inspects the host policy for an installed worker and its authorized profile.
    /// For a bundled worker, use [`Self::inspect_profile`] with its profile.
    pub async fn inspect_worker(
        &self,
        worker: &str,
        profile: &str,
    ) -> Result<ExecutionPolicy, ExecutorError> {
        #[cfg(unix)]
        {
            self.shared_broker()?.inspect(profile, Some(worker)).await
        }
        #[cfg(not(unix))]
        {
            let _ = (worker, profile);
            Err(ExecutorError::Unsupported)
        }
    }

    pub(super) fn shared_broker(&self) -> Result<&LinuxExecutor, ExecutorError> {
        #[cfg(unix)]
        if let Self::Broker(broker) = self
            && broker.shared
        {
            return Ok(broker);
        }
        Err(ExecutorError::ExecutableUnsupported)
    }
    pub(crate) fn for_run(&self) -> Self {
        match self {
            Self::Bundled(local) => Self::Bundled(local.for_run()),
            Self::Broker(_) => self.clone(),
        }
    }

    pub(crate) async fn workspace_tools(&self, profile: &str) -> Result<Vec<Tool>, ExecutorError> {
        #[cfg(target_os = "linux")]
        if let Self::Bundled(local) = self {
            return Ok(checkout::tools(local.run_profile(profile).await?));
        }
        let _ = profile;
        Ok(Vec::new())
    }

    pub(crate) async fn check_shell_readiness(
        &self,
        profile: &str,
        requirements: &[ExecutionRequirement],
    ) -> Result<(), ExecutorError> {
        #[cfg(unix)]
        if let Self::Broker(broker) = self
            && broker.shared
        {
            let request = if requirements.is_empty() {
                protocol::Request::Ping
            } else {
                protocol::Request::CheckShell {
                    profile: profile.into(),
                    requirements: requirements.to_vec(),
                }
            };
            return match broker.request(request).await? {
                protocol::Response::SharedReady => Ok(()),
                protocol::Response::Error { reason } => Err(ExecutorError::Rejected(reason)),
                _ => Err(ExecutorError::Protocol),
            };
        }
        self.check_local_requirements(profile, requirements)
    }

    pub(super) fn check_local_requirements(
        &self,
        profile: &str,
        requirements: &[ExecutionRequirement],
    ) -> Result<(), ExecutorError> {
        for requirement in requirements {
            if !matches!(
                (self, requirement),
                (Self::Bundled(_), ExecutionRequirement::NoNetwork)
            ) {
                return Err(ExecutorError::Configuration(format!(
                    "profile `{profile}` on this executor cannot guarantee {requirement:?}"
                )));
            }
            #[cfg(target_os = "linux")]
            sandbox::close_on_exec_from(u32::MAX).map_err(|error| {
                ExecutorError::Configuration(format!(
                    "profile `{profile}` cannot guarantee NoNetwork: descriptor isolation unavailable: {error}"
                ))
            })?;
        }
        Ok(())
    }

    pub(crate) fn shell_tool(
        &self,
        profile: String,
        requirements: Vec<ExecutionRequirement>,
    ) -> Tool {
        let executor = self.clone();
        #[cfg(unix)]
        let shared = matches!(self, Self::Broker(broker) if broker.shared);
        #[cfg(not(unix))]
        let shared = false;
        let mut schema = if shared {
            schema_for!(SharedShellCommand)
        } else {
            schema_for!(ShellCommand)
        }
        .to_value();
        if let Some(fields) = schema.as_object_mut() {
            fields.remove("$schema");
            fields.remove("title");
        }
        Tool::with_preparation(
            ToolDefinition {
                name: SHELL_TOOL.into(),
                description: "Run a shell command in the app-configured executor workspace.".into(),
                parameters: schema,
            },
            move |name, arguments| {
                let (command, read_resource) = if shared {
                    serde_json::from_value::<SharedShellCommand>(arguments)
                        .map(|args| (args.command, args.read_resource))
                } else {
                    serde_json::from_value::<ShellCommand>(arguments)
                        .map(|args| (args.command, None))
                }
                .map_err(|source| ProviderError::InvalidToolArguments {
                    tool: name.into(),
                    source,
                })?;
                if !valid_command(&command) {
                    return Err(ProviderError::InvalidShellCommand);
                }
                let executor = executor.clone();
                let profile = profile.clone();
                let requirements = requirements.clone();
                Ok((
                    ApprovalRule::NoReview,
                    Box::new(move || {
                        (
                            None,
                            Box::pin(async move {
                                match executor {
                                    Self::Broker(broker) => {
                                        broker
                                            .run(profile, command, read_resource, requirements)
                                            .await
                                    }
                                    Self::Bundled(local) => {
                                        local
                                            .shell(
                                                &profile,
                                                command,
                                                requirements
                                                    .contains(&ExecutionRequirement::NoNetwork),
                                            )
                                            .await
                                    }
                                }
                                .map_err(ProviderError::Executor)
                            }),
                        )
                    }),
                ))
            },
        )
    }

    pub(crate) fn validate_shell(&self, profile: &str) -> Result<(), ExecutorError> {
        if let Self::Bundled(local) = self {
            local.get_profile(profile)?;
        }
        #[cfg(unix)]
        if matches!(self, Self::Broker(broker) if broker.shared) && profile != "workspace" {
            return Err(ExecutorError::UnknownProfile(profile.into()));
        }
        Ok(())
    }

    pub(crate) fn executable(&self, profile: &str) -> Result<&BundledExecutor, ExecutorError> {
        let Self::Bundled(local) = self else {
            return Err(ExecutorError::ExecutableUnsupported);
        };
        local.get_profile(profile)?;
        Ok(local)
    }
}
