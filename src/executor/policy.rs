use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Snapshot of a profile's configured execution controls. Admission still
/// verifies prerequisites, and inherited OS or cgroup limits may be stricter.
#[derive(Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ExecutionPolicy {
    pub backend: ExecutionBackend,
    pub profile: String,
    /// The authenticated host worker binding, when inspecting a shared worker.
    pub worker: Option<String>,
    pub workspace: WorkspaceAccess,
    /// Live read-write mounts outside `/workspace`; these have no Taru quota.
    pub writable_directory_mounts: usize,
    /// Taru-configured sandbox network services. No services means Taru
    /// supplies no relays and blocks socket creation.
    pub network: Vec<NetworkService>,
    /// Whether the trusted executor may stage configured HTTPS inputs or downloads.
    pub https_staging: bool,
    /// Operator-configured protected-file decisions. `None` means the backend
    /// does not enforce named read rules. Otherwise unlisted protected files
    /// deny by default; ordinary files remain subject to the mount view and DAC.
    pub protected_reads: Option<BTreeMap<String, ProtectedRead>>,
    pub limits: ProfileLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ExecutionBackend {
    Bundled,
    LocalBroker,
    HostService,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkspaceAccess {
    Absent,
    ReadOnly,
    PrivateCheckout,
}

/// A type of service provided by the host operator on isolated loopback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NetworkService {
    TcpRelay,
    UdpRelay,
    HttpReadGateway,
    HttpsReadGateway,
    GitOverSshReadGateway,
    PrivateDns,
}

/// Host policy for a new read-capable open by a shell. `Ask` still requires approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProtectedRead {
    Allow,
    Deny,
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PolicySource {
    Application,
    Operator,
    Backend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyLimit<T> {
    pub value: T,
    pub source: PolicySource,
}

/// Configured bounds, excluding inherited limits. An absent optional cap does
/// not imply unlimited resources. Scratch bounds cover only the private tmpfs.
#[derive(Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ProfileLimits {
    pub wall_time: PolicyLimit<Duration>,
    pub output_bytes_per_stream: PolicyLimit<usize>,
    pub scratch_bytes: Option<PolicyLimit<u64>>,
    pub max_tasks: Option<PolicyLimit<u32>>,
    pub memory_bytes: Option<PolicyLimit<u64>>,
    pub cpu_millicores: Option<PolicyLimit<u32>>,
    pub open_files_per_process: Option<PolicyLimit<u32>>,
    /// The runtime used after a host read approval, in place of `wall_time`.
    pub approved_read_wall_time: Option<PolicyLimit<Duration>>,
    /// Slots for this executor or broker, shared by its profiles.
    pub active_executions: PolicyLimit<u32>,
}
