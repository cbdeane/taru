use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use libbpf_rs::{MapCore, MapFlags};
use taru::executor::{
    ExecutionPolicy, ExecutionRequirement, ExecutorError, ManagedShell, PolicyLimit, PolicySource,
    ProtectedRead as Decision, SharedExecutionLimits, SharedShellPolicy, serve_shared_workspace,
};
use tokio::net::UnixListener;
use uuid::Uuid;

use crate::{Installation, Resources, Result, cgroup, check_host, empty, monotonic_ns};

mod ask;
mod network;
mod workers;
pub use ask::review;

struct Reviews {
    root: PathBuf,
    app_uid: u32,
    limits: ask::Limits,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ReviewScope {
    session: Uuid,
    revision: u32,
}

struct ActiveApproval {
    request: Rc<ask::Ask>,
    revision: u32,
    scope: Option<ReviewScope>,
    key: [u8; 8],
    resource: u32,
    ceiling: u64,
    renew_at: u64,
}

const RENEW_INTERVAL_NS: u64 = 10_000_000_000;
const LEASE_NS: u64 = ask::LEASE.as_nanos() as u64;

#[derive(Default)]
struct Remembered {
    scope: Option<ReviewScope>,
    commands: HashMap<(u32, String), Rc<ask::Ask>>,
}

impl Remembered {
    fn update_scope(&mut self, scope: Option<ReviewScope>) {
        if self.scope != scope {
            self.commands.clear();
            self.scope = scope;
        }
    }
}

struct WorkspacePolicy {
    pins: PathBuf,
    managed: PathBuf,
    execution: PathBuf,
    fixture: PathBuf,
    resources: Resources,
    uid: u32,
    gid: u32,
    decisions: BTreeMap<u32, Decision>,
    reviews: Option<Reviews>,
    active_approval: RefCell<Option<ActiveApproval>>,
    remembered: RefCell<Remembered>,
    budgets: ExecutionBudgets,
    network: network::Network,
    workers: workers::Workers,
    relays: RefCell<Option<tokio::task::JoinSet<()>>>,
}

#[derive(Default)]
struct ExecutionBudgets {
    processes: Option<u32>,
    memory_bytes: Option<u64>,
    cpu_millis: Option<u32>,
    open_files: Option<u32>,
    scratch_bytes: Option<u64>,
    execution: SharedExecutionLimits,
}

impl ExecutionBudgets {
    fn load(managed: &Path) -> Result<Self> {
        fn positive<T: std::str::FromStr + PartialEq + Default>(name: &str) -> Result<Option<T>> {
            match std::env::var(name) {
                Ok(value) => value
                    .parse::<T>()
                    .ok()
                    .filter(|limit| *limit != T::default())
                    .map(Some)
                    .ok_or_else(|| format!("{name} must be a positive integer").into()),
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }
        let budgets = Self {
            processes: positive("TARU_MAX_PROCESSES")?,
            memory_bytes: positive("TARU_MAX_MEMORY_BYTES")?,
            cpu_millis: positive("TARU_CPU_MILLICORES")?,
            open_files: positive("TARU_MAX_OPEN_FILES")?,
            scratch_bytes: positive("TARU_SCRATCH_BYTES")?,
            execution: SharedExecutionLimits::new(
                positive("TARU_EXECUTION_TIMEOUT_SECS")?.map(Duration::from_secs),
                positive("TARU_MAX_OUTPUT_BYTES_PER_STREAM")?,
            )?,
        };
        if budgets.cpu_millis.is_some_and(|limit| limit < 10) {
            return Err(
                "TARU_CPU_MILLICORES must be at least 10 (the kernel requires a 1 ms quota)".into(),
            );
        }
        for (controller, requested) in [
            ("pids", budgets.processes.is_some()),
            ("memory", budgets.memory_bytes.is_some()),
            ("cpu", budgets.cpu_millis.is_some()),
        ] {
            if requested {
                fs::write(
                    managed.join("cgroup.subtree_control"),
                    format!("+{controller}"),
                )
                .map_err(|error| {
                    format!("cannot enable required cgroup controller {controller}: {error}")
                })?;
            }
        }
        Ok(budgets)
    }

    fn configure(&self, group: &Path) -> Result<()> {
        if let Some(limit) = self.processes {
            fs::write(group.join("pids.max"), limit.to_string())?;
        }
        if let Some(limit) = self.memory_bytes {
            fs::write(group.join("memory.max"), limit.to_string())?;
            fs::write(group.join("memory.swap.max"), "0")?;
            fs::write(group.join("memory.oom.group"), "1")?;
        }
        if let Some(millicores) = self.cpu_millis {
            // With a 100 ms period, one millicore is 100 microseconds.
            let quota = u64::from(millicores) * 100;
            fs::write(group.join("cpu.max"), format!("{quota} 100000"))?;
        }
        Ok(())
    }

    fn describe(&self, snapshot: &mut ExecutionPolicy) {
        fn operator<T>(value: T) -> PolicyLimit<T> {
            PolicyLimit {
                value,
                source: PolicySource::Operator,
            }
        }
        let limits = &mut snapshot.limits;
        self.execution.describe(limits);
        limits.max_tasks = self.processes.map(operator);
        limits.memory_bytes = self.memory_bytes.map(operator);
        limits.cpu_millicores = self.cpu_millis.map(operator);
        limits.open_files_per_process = self.open_files.map(operator);
        if snapshot.worker.is_none()
            && let Some(bytes) = self.scratch_bytes
        {
            limits.scratch_bytes = Some(operator(bytes));
        }
    }
}

impl WorkspacePolicy {
    fn installation(&self) -> Result<Installation> {
        let installation = Installation::open(&self.pins)?;
        let (managed, depth) = cgroup(&self.managed)?;
        let fixture = fs::symlink_metadata(&self.fixture)?;
        let device = (libc::major(fixture.dev()) << 20) | libc::minor(fixture.dev());
        let settings = &installation.settings;
        if settings.managed != managed
            || settings.depth != depth
            || !fixture.is_file()
            || fixture.uid() != 0
            || fixture.mode() & 0o022 != 0
            || settings.device != device
            || settings.inode != fixture.ino()
        {
            return Err(
                "managed cgroup or fixture does not match the active BPF installation".into(),
            );
        }
        self.resources.verify(&installation.protected)?;
        Ok(installation)
    }

    fn execution(&self) -> PathBuf {
        self.execution.clone()
    }

    fn review_scope(&self, revision: u32) -> Result<Option<ReviewScope>> {
        let Some(Reviews { root, .. }) = &self.reviews else {
            return Ok(None);
        };
        let scope = ask::session(root)?.map(|session| ReviewScope { session, revision });
        self.remembered.borrow_mut().update_scope(scope);
        Ok(scope)
    }

    fn remembered_request(&self, command: &(u32, String)) -> Result<Option<Rc<ask::Ask>>> {
        let mut remembered = self.remembered.borrow_mut();
        if let Some(request) = remembered.commands.get(command) {
            if !request.revoked()? {
                return Ok(Some(Rc::clone(request)));
            }
            remembered.commands.remove(command);
        }
        Ok(None)
    }

    async fn register(
        &self,
        command: Option<&str>,
        resource: Option<&str>,
    ) -> Result<ManagedShell> {
        let approval = resource
            .map(|name| {
                self.resources
                    .get(name)
                    .filter(|resource| self.decisions.get(&resource.slot) == Some(&Decision::Ask))
                    .map(|resource| (name, resource))
                    .ok_or("requested resource is not eligible for approval")
            })
            .transpose()?;
        let allowed = self
            .decisions
            .iter()
            .filter(|(_, decision)| command.is_some() && **decision == Decision::Allow)
            .map(|(&slot, _)| (slot, u64::MAX, 0));
        let mut installation = self.installation()?;
        let group = self.execution();
        fs::create_dir(&group)?;
        self.budgets.configure(&group)?;
        let key = installation.key(&group)?;
        let placement = OpenOptions::new()
            .write(true)
            .open(group.join("cgroup.procs"))?;
        let mut managed = ManagedShell::new(placement, self.uid, self.gid)?
            .with_execution_limits(self.budgets.execution);
        if let Some(limit) = self.budgets.open_files {
            managed = managed.limit_open_files(limit)?;
        }
        if let (Some(_), Some(bytes)) = (command, self.budgets.scratch_bytes) {
            managed = managed.limit_scratch(bytes)?;
        }
        if let Some((name, resource)) = approval {
            let Reviews {
                root,
                app_uid,
                limits,
            } = self
                .reviews
                .as_ref()
                .ok_or("read approval has no review channel")?;
            let command = command.ok_or("read approval requires a shell command")?;
            let action = (resource.slot, command.to_owned());
            let revision = installation.link_id;
            let scope = self.review_scope(revision)?;
            let mut remember = false;
            let (request, grant_scope) = if let Some(request) = self.remembered_request(&action)? {
                (request, scope)
            } else {
                // Do not keep the attachment alive while waiting for the reviewer.
                drop(installation);
                let request = Rc::new(ask::Ask::publish(
                    root,
                    ask::Review {
                        uid: *app_uid,
                        key,
                        revision,
                        session: scope.map(|scope| scope.session),
                    },
                    (name, &resource.path),
                    command,
                    limits,
                )?);
                let approval = request.wait().await?;
                installation = self.installation()?;
                if installation.link_id != revision || installation.key(&group)? != key {
                    return Err("read approval no longer matches active enforcement".into());
                }
                let grant_scope = match approval {
                    ask::Approval::Once => None,
                    ask::Approval::Session(session) => {
                        let expected = Some(ReviewScope { session, revision });
                        if scope != expected {
                            return Err("read approval does not match the request session".into());
                        }
                        if self.remembered.borrow().commands.len() >= 128 {
                            return Err(
                                "review session has reached its remembered approval limit".into()
                            );
                        }
                        remember = true;
                        expected
                    }
                };
                (request, grant_scope)
            };
            let _decision_lock = ask::lock_decisions(root)?;
            if grant_scope.is_some() && self.review_scope(revision)? != grant_scope {
                return Err("read approval session is no longer active".into());
            }
            if request.revoked()? {
                return Err("read approval revoked".into());
            }
            let deadline = tokio::time::Instant::now() + limits.runtime;
            let now = monotonic_ns()?;
            let ceiling = now + u64::try_from(limits.runtime.as_nanos())?;
            installation.register_rules(
                &key,
                allowed.chain([(resource.slot, ceiling.min(now + LEASE_NS), ceiling)]),
            )?;
            if remember {
                self.remembered
                    .borrow_mut()
                    .commands
                    .insert(action, Rc::clone(&request));
            }
            self.active_approval.replace(Some(ActiveApproval {
                request,
                revision,
                scope: grant_scope,
                key,
                resource: resource.slot,
                ceiling,
                renew_at: if ceiling > now + LEASE_NS {
                    now + RENEW_INTERVAL_NS
                } else {
                    ceiling
                },
            }));
            return Ok(managed.expires_at(deadline));
        }
        let deny_fixture = (!matches!(self.decisions.get(&0), Some(Decision::Allow))
            || command.is_none())
        .then_some((0, 0, 0));
        installation.register_rules(&key, allowed.chain(deny_fixture))?;
        Ok(managed)
    }

    fn attach_network(
        &self,
        shell: ManagedShell,
        network: &network::Network,
    ) -> Result<ManagedShell> {
        if let Some((namespace, relays)) = network.open()? {
            self.relays.replace(Some(relays));
            let shell = shell.isolated_network(namespace);
            return Ok(if network.has_resolver() {
                shell.isolated_resolver(network::DNS_ADDRESS)?
            } else {
                shell
            });
        }
        Ok(shell)
    }

    fn check_active(&self, active: &mut ActiveApproval, installation: &Installation) -> Result<()> {
        if installation.link_id != active.revision
            || installation.key(&self.execution())? != active.key
        {
            return Err("active read approval policy or execution changed".into());
        }
        let now = monotonic_ns()?;
        if now >= active.ceiling {
            return Err("read grant expired".into());
        }
        let Some(Reviews { root, .. }) = &self.reviews else {
            return Err("active read approval requires Ask policy".into());
        };
        let renewing = now >= active.renew_at;
        let _decision_lock = renewing.then(|| ask::lock_decisions(root)).transpose()?;
        if active.scope.is_some() && active.scope != self.review_scope(installation.link_id)? {
            return Err("read approval session is no longer active".into());
        }
        if active.request.revoked()? {
            return Err("read approval revoked".into());
        }
        if renewing {
            if !installation.renew(&active.key, active.resource)? {
                return Err("read grant expired or kernel rejected renewal".into());
            }
            active.renew_at = if now + LEASE_NS >= active.ceiling {
                active.ceiling
            } else {
                now + RENEW_INTERVAL_NS
            };
        }
        Ok(())
    }

    fn retire(&self) -> Result<()> {
        let group = self.execution();
        if !group.try_exists()? {
            return Ok(());
        }
        // No successor is admitted until the previous process tree is gone.
        fs::write(group.join("cgroup.kill"), "1")?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while empty(&group).is_err() {
            if Instant::now() >= deadline {
                return Err("shared execution cgroup did not drain".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let installation = self.installation()?;
        let key = installation.key(&group)?;
        if installation.policies.lookup(&key, MapFlags::ANY)?.is_some() {
            installation.policies.delete(&key)?;
        }
        fs::remove_dir(group)?;
        Ok(())
    }
}

fn service_lock(path: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = lock.metadata()?;
    if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o077 != 0 {
        return Err(format!("unsafe service lock: {}", path.display()).into());
    }
    // SAFETY: lock remains open until its owner exits.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!(
            "cannot acquire broker ownership lock {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )
        .into());
    }
    Ok(lock)
}

fn uid_assignment(state: &Path, uid: u32, assignment: &str) -> Result<Option<PathBuf>> {
    // A crashed broker may leave processes in its cgroup. Reserve the UID's
    // role and counterpart for this boot, not just while the lock is held.
    let binding = state.join(format!("{uid}.assignment"));
    match fs::read_link(&binding) {
        Ok(previous) if previous == Path::new(assignment) => Ok(None),
        Ok(_) => {
            Err(format!("UID {uid} already has a different broker assignment this boot").into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Some(binding)),
        Err(error) => Err(error.into()),
    }
}

fn claim_uids(state: &Path, app_uid: u32, worker_uid: u32, managed: &Path) -> Result<[File; 2]> {
    let locks = [
        service_lock(&state.join(app_uid.to_string()))?,
        service_lock(&state.join(worker_uid.to_string()))?,
    ];
    let app_assignment = format!("app:{worker_uid}:{}", managed.display());
    let worker_assignment = format!("worker:{app_uid}");
    let assignments = [
        (
            uid_assignment(state, app_uid, &app_assignment)?,
            app_assignment,
        ),
        (
            uid_assignment(state, worker_uid, &worker_assignment)?,
            worker_assignment,
        ),
    ];
    for (binding, assignment) in assignments {
        if let Some(binding) = binding {
            std::os::unix::fs::symlink(assignment, binding)?;
        }
    }
    Ok(locks)
}

fn unavailable(error: Box<dyn std::error::Error>) -> ExecutorError {
    ExecutorError::Rejected(format!("shared BPF workspace unavailable: {error}"))
}

impl SharedShellPolicy for WorkspacePolicy {
    fn verify(&self) -> std::result::Result<(), ExecutorError> {
        let installation = self.installation().map_err(unavailable)?;
        self.review_scope(installation.link_id)
            .map_err(unavailable)?;
        if let Some(active) = self.active_approval.borrow_mut().as_mut() {
            self.check_active(active, &installation)
                .map_err(|error| ExecutorError::Rejected(error.to_string()))?;
        }
        Ok(())
    }

    fn inspect(&self, snapshot: &mut ExecutionPolicy) -> std::result::Result<(), ExecutorError> {
        self.budgets.describe(snapshot);
        let mut reads = BTreeMap::new();
        let network = if snapshot.worker.is_some() {
            self.workers
                .network(&snapshot.profile)
                .map_err(unavailable)?
        } else {
            for (name, resource) in self.resources.entries() {
                if let Some(decision) = self.decisions.get(&resource.slot) {
                    reads.insert(name.into(), *decision);
                }
            }
            if let Some(reviews) = &self.reviews {
                snapshot.limits.approved_read_wall_time = Some(PolicyLimit {
                    value: reviews.limits.runtime,
                    source: if reviews.limits.runtime_configured {
                        PolicySource::Operator
                    } else {
                        PolicySource::Backend
                    },
                });
            }
            &self.network
        };
        snapshot.protected_reads = Some(reads);
        snapshot.network = network.services();
        Ok(())
    }

    fn check_requirements(
        &self,
        profile: &str,
        worker: bool,
        requirements: &[ExecutionRequirement],
    ) -> std::result::Result<(), ExecutorError> {
        let network = if worker {
            self.workers.network(profile).map_err(unavailable)?
        } else {
            &self.network
        };
        for requirement in requirements {
            let satisfied = match requirement {
                ExecutionRequirement::NoNetwork => network.is_offline(),
                ExecutionRequirement::HostReadApproval(name) if !worker => {
                    self.resources.get(name).is_some_and(|resource| {
                        self.decisions.get(&resource.slot) == Some(&Decision::Ask)
                    })
                }
                _ => false,
            };
            if !satisfied {
                return Err(ExecutorError::Rejected(format!(
                    "operator policy for profile `{profile}` does not provide {requirement:?}"
                )));
            }
        }
        Ok(())
    }

    async fn prepare(
        &self,
        command: &str,
        resource: Option<&str>,
    ) -> std::result::Result<ManagedShell, ExecutorError> {
        let shell = self
            .register(Some(command), resource)
            .await
            .map_err(unavailable)?;
        self.attach_network(shell, &self.network)
            .map_err(unavailable)
    }

    fn worker(&self, worker: &str, profile: &str) -> std::result::Result<Arc<Path>, ExecutorError> {
        self.workers
            .worker(worker, profile)
            .map_err(|error| ExecutorError::Rejected(error.to_string()))
    }

    async fn prepare_worker(
        &self,
        profile: &str,
    ) -> std::result::Result<ManagedShell, ExecutorError> {
        let network = self.workers.network(profile).map_err(unavailable)?;
        let shell = self.register(None, None).await.map_err(unavailable)?;
        self.attach_network(shell, network).map_err(unavailable)
    }

    fn cleanup(&self) -> std::result::Result<(), ExecutorError> {
        self.relays.take();
        self.retire().map_err(unavailable)?;
        self.active_approval.take();
        Ok(())
    }
}

pub async fn serve(args: &[OsString]) -> Result<()> {
    let [
        socket,
        pins,
        managed,
        workspace,
        fixture,
        bwrap,
        busybox,
        app_uid,
        uid,
        gid,
        fixture_read,
    ] = args
    else {
        return Err("usage: taru-policy serve SOCKET PIN_DIR CGROUP WORKSPACE FIXTURE BWRAP BUSYBOX APP_UID SHELL_UID SHELL_GID allow|deny|ask".into());
    };
    check_host()?;
    let parse_id = |id: &OsString| -> Result<u32> {
        let id: u32 = id.to_str().ok_or("expected numeric credentials")?.parse()?;
        if id == 0 || id == u32::MAX {
            return Err("shared service requires non-root numeric credentials".into());
        }
        Ok(id)
    };
    let app_uid = parse_id(app_uid)?;
    let uid = parse_id(uid)?;
    let gid = parse_id(gid)?;
    if app_uid == uid {
        return Err("the app and sandbox must use separate host UIDs".into());
    }
    let workspace = Path::new(workspace).canonicalize()?;
    let fixture = Path::new(fixture).canonicalize()?;
    if !fixture.starts_with(&workspace) {
        return Err("the test fixture must be inside the workspace".into());
    }
    let socket = Path::new(socket);
    let parent = socket
        .parent()
        .ok_or("socket must have a parent directory")?;
    ask::trusted_directory(parent)?;
    if parent.starts_with(&workspace) {
        return Err("socket directory must be root-controlled and outside the workspace".into());
    }
    let _socket_lock = service_lock(&parent.join("service.lock"))?;
    let ownership = Path::new("/run/taru-ownership");
    ask::trusted_directory(Path::new("/run"))?;
    match DirBuilder::new().mode(0o700).create(ownership) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    ask::trusted_directory(ownership)?;
    if ownership.metadata()?.mode() & 0o077 != 0 {
        return Err("broker ownership directory must be private".into());
    }
    let managed = Path::new(managed);
    cgroup(managed)?;
    let _uid_locks = claim_uids(ownership, app_uid, uid, managed)?;
    let decision = match fixture_read.to_str() {
        Some("allow") => Decision::Allow,
        Some("deny") => Decision::Deny,
        Some("ask") => Decision::Ask,
        _ => return Err("expected allow, deny, or ask".into()),
    };
    let resources = Resources::load(&fixture)?;
    let mut decisions = BTreeMap::from([(0, decision)]);
    for (name, decision) in crate::resources::read_map::<Decision>("TARU_RESOURCE_READS")? {
        let resource = resources
            .get(&name)
            .ok_or_else(|| format!("unknown protected file: {name}"))?;
        if resource.slot == 0 {
            return Err("configure fixture with TARU_FIXTURE_READ".into());
        }
        if decision != Decision::Deny && !resource.path.starts_with(&workspace) {
            return Err(
                format!("protected file `{name}` must be inside the granted workspace").into(),
            );
        }
        decisions.insert(resource.slot, decision);
    }
    let reviews = if decisions
        .values()
        .any(|decision| *decision == Decision::Ask)
    {
        Some(Reviews {
            root: ask::root(socket)?,
            app_uid,
            limits: ask::Limits::from_environment()?,
        })
    } else {
        None
    };
    let policy = WorkspacePolicy {
        pins: pins.into(),
        managed: managed.into(),
        execution: managed.join(format!("app-{app_uid}")),
        fixture,
        resources,
        uid,
        gid,
        decisions,
        reviews,
        active_approval: RefCell::new(None),
        remembered: RefCell::new(Remembered::default()),
        budgets: {
            cgroup(Path::new(managed))?;
            ExecutionBudgets::load(Path::new(managed))?
        },
        network: network::Network::load(&workspace, uid, gid)?,
        workers: workers::Workers::load(&workspace, uid, gid)?,
        relays: RefCell::new(None),
    };
    policy.cleanup()?;
    policy.verify()?;
    // Validate namespace and listener setup before announcing readiness.
    drop(policy.network.open()?);
    if let Some(Reviews { root, limits, .. }) = &policy.reviews {
        if limits.runtime > ask::LEASE && policy.installation()?.renew(&[0; 8], 0)? {
            return Err("kernel renewal probe unexpectedly accepted an unknown cgroup".into());
        }
        ask::reset(root)?;
    }
    match fs::symlink_metadata(socket) {
        Ok(meta) if meta.uid() == 0 && meta.file_type().is_socket() => fs::remove_file(socket)?,
        Ok(_) => return Err("refusing to replace a non-service socket path".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o666))?;
    serve_shared_workspace(
        listener,
        app_uid,
        Path::new(bwrap),
        Path::new(busybox),
        &workspace,
        policy,
    )
    .await?;
    Ok(())
}
