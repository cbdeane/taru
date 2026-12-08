use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::checkout::CheckoutConfig;
#[cfg(target_os = "linux")]
use super::sandbox::{Job, Sandbox};
use super::{
    ExecutionBackend, ExecutionPolicy, ExecutorError, PolicyLimit, PolicySource, ProfileLimits,
    WorkspaceAccess,
};

/// A validated set of grants and limits for one local execution.
#[derive(Clone)]
pub struct SandboxProfile {
    pub(super) workspace: Option<PathBuf>,
    pub(super) directories: BTreeMap<String, (PathBuf, bool)>,
    pub(super) inputs: BTreeSet<String>,
    pub(super) scratch_bytes: Option<u64>,
    pub(super) timeout: PolicyLimit<Duration>,
    pub(super) output_limit: PolicyLimit<usize>,
    pub(super) checkout: Option<CheckoutConfig>,
    pub(super) https_inputs: BTreeMap<String, (String, super::Permission)>,
    #[cfg(target_os = "linux")]
    pub(super) private: Option<Arc<super::checkout::PrivateCheckout>>,
}

/// Builds a profile. No app data or writable scratch is exposed by default.
pub struct SandboxProfileBuilder {
    directories: Vec<(PathBuf, bool)>,
    inputs: Vec<String>,
    scratch_bytes: Option<u64>,
    timeout: Option<Duration>,
    output_limit: Option<usize>,
    checkout: Option<CheckoutConfig>,
    https_inputs: BTreeMap<String, (String, super::Permission)>,
}

/// Wall-clock and per-stream output budgets for a bundled execution.
pub struct ExecutionLimits {
    timeout: Duration,
    output_kib: usize,
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            output_kib: 32,
        }
    }
}

impl ExecutionLimits {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn output_kib(mut self, output_kib: usize) -> Self {
        self.output_kib = output_kib;
        self
    }
}

impl SandboxProfile {
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> SandboxProfileBuilder {
        SandboxProfileBuilder {
            directories: Vec::new(),
            inputs: Vec::new(),
            scratch_bytes: None,
            timeout: None,
            output_limit: None,
            checkout: None,
            https_inputs: BTreeMap::new(),
        }
    }

    pub(super) fn policy(
        &self,
        backend: ExecutionBackend,
        profile: &str,
        worker: Option<String>,
    ) -> ExecutionPolicy {
        let workspace = if self.checkout.is_some() {
            WorkspaceAccess::PrivateCheckout
        } else if self.workspace.is_some() {
            WorkspaceAccess::ReadOnly
        } else {
            WorkspaceAccess::Absent
        };
        let https_staging = self
            .https_inputs
            .values()
            .any(|(_, decision)| *decision != super::Permission::Deny)
            || self.checkout.as_ref().is_some_and(|checkout| {
                checkout
                    .downloads
                    .values()
                    .any(|(_, decision)| *decision != super::Permission::Deny)
            });
        ExecutionPolicy {
            backend,
            profile: profile.into(),
            worker,
            workspace,
            writable_directory_mounts: self
                .directories
                .values()
                .filter(|(_, writable)| *writable)
                .count(),
            network: Vec::new(),
            https_staging,
            protected_reads: None,
            limits: ProfileLimits {
                wall_time: self.timeout,
                output_bytes_per_stream: self.output_limit,
                scratch_bytes: self.scratch_bytes.map(|value| PolicyLimit {
                    value,
                    source: if backend == ExecutionBackend::Bundled {
                        PolicySource::Application
                    } else {
                        PolicySource::Backend
                    },
                }),
                max_tasks: None,
                memory_bytes: None,
                cpu_millicores: None,
                open_files_per_process: None,
                approved_read_wall_time: None,
                active_executions: PolicyLimit {
                    value: 1,
                    source: PolicySource::Backend,
                },
            },
        }
    }
}

impl SandboxProfileBuilder {
    pub fn limits(self, limits: ExecutionLimits) -> Self {
        self.timeout(limits.timeout)
            .output_limit(limits.output_kib.saturating_mul(1024))
    }
    /// Fetches a fixed HTTPS resource before starting a worker and binds it read-only.
    /// The slot may not also be supplied by the tool's input resolver.
    pub fn https_input(
        mut self,
        slot: impl Into<String>,
        url: impl Into<String>,
        permission: super::Permission,
    ) -> Self {
        self.https_inputs
            .insert(slot.into(), (url.into(), permission));
        self
    }

    /// Snapshot a trusted source tree into a writable workspace private to each run.
    pub fn isolated_checkout(mut self, source: impl AsRef<Path>) -> Self {
        self.checkout
            .get_or_insert_with(CheckoutConfig::default)
            .source = source.as_ref().into();
        self
    }

    /// Edit a private copy; the source changes only through a separate publication.
    pub fn private_checkout(self, source: impl AsRef<Path>) -> Self {
        self.isolated_checkout(source)
    }

    /// Apply a configured top-level subtree as one atomic replacement.
    pub fn apply_changes(
        mut self,
        directory: impl Into<String>,
        permission: super::Permission,
    ) -> Self {
        self.checkout
            .get_or_insert_with(CheckoutConfig::default)
            .apply
            .insert(directory.into(), permission);
        self
    }

    /// Configure publication of one existing top-level UTF-8 file back to the source.
    pub fn publish_file(mut self, name: impl Into<String>, permission: super::Permission) -> Self {
        self.checkout
            .get_or_insert_with(CheckoutConfig::default)
            .publish
            .insert(name.into(), permission);
        self
    }

    /// Make one fixed HTTPS GET available; the bytes are staged under `/workspace`.
    pub fn https_download(
        mut self,
        name: impl Into<String>,
        url: impl Into<String>,
        permission: super::Permission,
    ) -> Self {
        self.checkout
            .get_or_insert_with(CheckoutConfig::default)
            .downloads
            .insert(name.into(), (url.into(), permission));
        self
    }

    /// Mounts a trusted directory at `/directories/<directory-name>`.
    pub fn read_only_directory(mut self, path: impl AsRef<Path>) -> Self {
        self.directories.push((path.as_ref().to_owned(), false));
        self
    }

    /// Read a directory under `/directories/<directory-name>`.
    pub fn read_directory(self, path: impl AsRef<Path>) -> Self {
        self.read_only_directory(path)
    }

    /// Mount a trusted live directory read-write. In-place deletes and renames are allowed.
    pub fn write_directory(mut self, path: impl AsRef<Path>) -> Self {
        self.directories.push((path.as_ref().to_owned(), true));
        self
    }

    /// Permits app-resolved bytes at `/inputs/<slot>` for one invocation.
    pub fn read_only_inputs(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.inputs.extend(names.into_iter().map(Into::into));
        self
    }

    pub fn scratch(self) -> Self {
        self.scratch_bytes(16 * 1024 * 1024)
    }

    /// Mount private tmpfs scratch with this capacity (rounded by Linux to pages).
    pub fn scratch_bytes(mut self, bytes: u64) -> Self {
        self.scratch_bytes = Some(bytes);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Caps stdout and stderr independently. Overflow fails the invocation.
    pub fn output_limit(mut self, bytes_per_stream: usize) -> Self {
        self.output_limit = Some(bytes_per_stream);
        self
    }

    pub fn build(self) -> Result<SandboxProfile, ExecutorError> {
        if self.scratch_bytes == Some(0) {
            return Err(ExecutorError::Configuration(
                "scratch capacity must be positive".into(),
            ));
        }
        let defaults = ExecutionLimits::default();
        let timeout = profile_limit(self.timeout, defaults.timeout);
        let output_limit = profile_limit(self.output_limit, defaults.output_kib * 1024);
        if timeout.value.is_zero() || output_limit.value == 0 || output_limit.value > 1024 * 1024 {
            return Err(ExecutorError::Configuration(
                "timeout must be positive and output limit must be between 1 byte and 1 MiB".into(),
            ));
        }
        let mut directories = BTreeMap::new();
        for (path, writable) in self.directories {
            let path = directory(&path)?;
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| crate::tool::valid_name(name))
                .ok_or_else(|| {
                    ExecutorError::Configuration(format!(
                        "invalid sandbox directory name: {}",
                        path.display()
                    ))
                })?
                .to_owned();
            if directories.insert(name.clone(), (path, writable)).is_some() {
                return Err(ExecutorError::Configuration(format!(
                    "duplicate directory `{name}`"
                )));
            }
        }
        let checkout = self.checkout.map(CheckoutConfig::validate).transpose()?;
        for (path, _) in directories.values().filter(|(_, writable)| *writable) {
            if directories.values().any(|(other, writable)| {
                !*writable && (path.starts_with(other) || other.starts_with(path))
            }) || checkout.as_ref().is_some_and(|checkout| {
                path.starts_with(&checkout.source) || checkout.source.starts_with(path)
            }) {
                return Err(ExecutorError::Configuration(format!(
                    "writable directory `{}` overlaps a read-only directory or checkout source",
                    path.display()
                )));
            }
        }
        let mut inputs = BTreeSet::new();
        for name in self.inputs {
            if !crate::tool::valid_name(&name) || !inputs.insert(name.clone()) {
                return Err(ExecutorError::Configuration(format!(
                    "invalid or duplicate input slot `{name}`"
                )));
            }
        }
        if self.https_inputs.len() > 16 {
            return Err(ExecutorError::Configuration(
                "at most 16 downloaded input slots are supported".into(),
            ));
        }
        for (slot, (url, _)) in &self.https_inputs {
            if !crate::tool::valid_name(slot) || inputs.contains(slot) {
                return Err(ExecutorError::Configuration(format!(
                    "invalid or duplicate input slot `{slot}`"
                )));
            }
            super::checkout::validate_url(url)?;
        }
        Ok(SandboxProfile {
            workspace: None,
            directories,
            inputs,
            scratch_bytes: self.scratch_bytes,
            timeout,
            output_limit,
            checkout,
            https_inputs: self.https_inputs,
            #[cfg(target_os = "linux")]
            private: None,
        })
    }
}

fn profile_limit<T>(value: Option<T>, default: T) -> PolicyLimit<T> {
    match value {
        Some(value) => PolicyLimit {
            value,
            source: PolicySource::Application,
        },
        None => PolicyLimit {
            value: default,
            source: PolicySource::Backend,
        },
    }
}

pub(super) fn directory(path: &Path) -> Result<PathBuf, ExecutorError> {
    let resolved = path.canonicalize().map_err(|error| {
        ExecutorError::Configuration(format!("directory `{}`: {error}", path.display()))
    })?;
    if !resolved.is_dir() {
        return Err(ExecutorError::Configuration(format!(
            "not a directory: {}",
            path.display()
        )));
    }
    Ok(resolved)
}

/// A local executor using app-packaged, non-setuid Bubblewrap and static BusyBox.
#[derive(Clone)]
pub struct BundledExecutor {
    profiles: BTreeMap<String, Arc<SandboxProfile>>,
    #[cfg(target_os = "linux")]
    sandbox: Arc<Sandbox>,
    #[cfg(target_os = "linux")]
    run_profiles: BTreeMap<String, Arc<tokio::sync::OnceCell<Arc<SandboxProfile>>>>,
}

impl BundledExecutor {
    /// Uses the adjacent bundle without granting access to a workspace.
    pub fn new() -> Result<Self, ExecutorError> {
        Self::from_bundle(adjacent_bundle()?)
    }

    /// Uses an app-selected bundle without granting workspace access.
    pub fn from_bundle(bundle: impl AsRef<Path>) -> Result<Self, ExecutorError> {
        #[cfg(target_os = "linux")]
        {
            let bundle = bundle.as_ref();
            let sandbox = Sandbox::new(&bundle.join("bwrap"), &bundle.join("busybox"))?;
            Ok(Self {
                profiles: BTreeMap::new(),
                sandbox: Arc::new(sandbox),
                run_profiles: BTreeMap::new(),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = bundle;
            Err(ExecutorError::UnsupportedSandbox)
        }
    }

    /// Uses `libexec/{bwrap,busybox}` next to the application executable.
    pub fn workspace(path: impl AsRef<Path>) -> Result<Self, ExecutorError> {
        Self::workspace_with_bundle(path, adjacent_bundle()?)
    }

    /// Uses an app-selected, trusted bundle directory instead of the release layout.
    pub fn workspace_with_bundle(
        path: impl AsRef<Path>,
        bundle: impl AsRef<Path>,
    ) -> Result<Self, ExecutorError> {
        let executor = Self::from_bundle(bundle)?;
        executor.profile(
            "workspace",
            SandboxProfile {
                workspace: Some(directory(path.as_ref())?),
                ..SandboxProfile::new().scratch().build()?
            },
        )
    }

    /// Adds an independent profile. An existing profile cannot be replaced.
    pub fn profile(
        mut self,
        name: impl Into<String>,
        profile: SandboxProfile,
    ) -> Result<Self, ExecutorError> {
        let name = name.into();
        if !crate::tool::valid_name(&name) || self.profiles.contains_key(&name) {
            return Err(ExecutorError::Configuration(format!(
                "invalid or duplicate profile `{name}`"
            )));
        }
        self.profiles.insert(name, Arc::new(profile));
        Ok(self)
    }

    pub(super) fn get_profile(&self, name: &str) -> Result<&SandboxProfile, ExecutorError> {
        self.profiles
            .get(name)
            .map(Arc::as_ref)
            .ok_or_else(|| ExecutorError::UnknownProfile(name.into()))
    }

    pub(super) fn for_run(&self) -> Self {
        #[allow(unused_mut)]
        let mut executor = self.clone();
        #[cfg(target_os = "linux")]
        {
            executor.run_profiles = self
                .profiles
                .iter()
                .filter(|(_, profile)| profile.checkout.is_some())
                .map(|(name, _)| (name.clone(), Arc::new(tokio::sync::OnceCell::new())))
                .collect();
        }
        executor
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn run_profile(
        &self,
        name: &str,
    ) -> Result<Arc<SandboxProfile>, ExecutorError> {
        let profile = Arc::clone(
            self.profiles
                .get(name)
                .ok_or_else(|| ExecutorError::UnknownProfile(name.into()))?,
        );
        if let Some(cell) = self.run_profiles.get(name) {
            return cell
                .get_or_try_init(|| async move {
                    tokio::task::spawn_blocking(move || super::checkout::snapshot(&profile))
                        .await
                        .map_err(std::io::Error::other)?
                        .map(Arc::new)
                })
                .await
                .cloned();
        }
        Ok(profile)
    }

    pub(super) async fn shell(
        &self,
        name: &str,
        command: String,
        isolate_descriptors: bool,
    ) -> Result<serde_json::Value, ExecutorError> {
        self.get_profile(name)?;
        #[cfg(target_os = "linux")]
        {
            self.run(name, Job::Shell(command), isolate_descriptors)
                .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (command, isolate_descriptors);
            Err(ExecutorError::UnsupportedSandbox)
        }
    }

    pub(super) async fn worker(
        &self,
        name: &str,
        executable: Arc<Path>,
        arguments: String,
        inputs: Vec<super::BoundInput>,
        isolate_descriptors: bool,
    ) -> Result<serde_json::Value, ExecutorError> {
        #[cfg(target_os = "linux")]
        {
            self.run(
                name,
                Job::Worker {
                    executable,
                    arguments,
                    inputs,
                },
                isolate_descriptors,
            )
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (name, executable, arguments, inputs, isolate_descriptors);
            Err(ExecutorError::UnsupportedSandbox)
        }
    }

    #[cfg(target_os = "linux")]
    async fn run(
        &self,
        name: &str,
        job: Job,
        isolate_descriptors: bool,
    ) -> Result<serde_json::Value, ExecutorError> {
        let profile = self.run_profile(name).await?;
        let output = self
            .sandbox
            .execute(profile, job, isolate_descriptors)
            .await?;
        Ok(serde_json::to_value(output)?)
    }
}

fn adjacent_bundle() -> Result<PathBuf, ExecutorError> {
    let app = std::env::current_exe()?;
    let parent = app
        .parent()
        .ok_or_else(|| ExecutorError::Configuration("missing app directory".into()))?;
    Ok(parent.join("libexec"))
}
