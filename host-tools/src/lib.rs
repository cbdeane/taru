use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;
use std::time::Duration;

mod resources;
pub mod service;
use resources::{BINDING_SIZE, Binding, MAX_RESOURCES, Resources};

use libbpf_rs::{
    Link, MapCore, MapFlags, MapHandle, MapType, ObjectBuilder, ProgramAttachType, ProgramHandle,
    libbpf_sys as sys, query::LinkTypeInfo,
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const CONFIG: &str = "settings";
const RULES: &str = "tenant_rules";
const PROGRAM: &str = "program";
const LINK: &str = "link";
const NAME: &str = "taru_open_v4";
const PROTECTED: &str = "protected_files";
const RENEW: &str = "taru_renew";
const ZERO: [u8; 4] = [0; 4];
// Matches the in-flight renewal state bit in file_open.bpf.c.
const RENEWAL_PENDING: u64 = 1 << 63;

#[derive(Debug, PartialEq, Eq)]
struct Settings {
    managed: u64,
    inode: u64,
    device: u32,
    depth: u32,
}

impl Settings {
    const SCHEMA: u64 = 4;
    const SIZE: usize = 32;

    fn encode(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..8].copy_from_slice(&self.managed.to_ne_bytes());
        bytes[8..16].copy_from_slice(&self.inode.to_ne_bytes());
        bytes[16..20].copy_from_slice(&self.device.to_ne_bytes());
        bytes[20..24].copy_from_slice(&self.depth.to_ne_bytes());
        bytes[24..].copy_from_slice(&Self::SCHEMA.to_ne_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::SIZE || bytes[24..] != Self::SCHEMA.to_ne_bytes() {
            return Err("unsupported Taru settings schema".into());
        }
        Ok(Self {
            managed: u64::from_ne_bytes(bytes[..8].try_into()?),
            inode: u64::from_ne_bytes(bytes[8..16].try_into()?),
            device: u32::from_ne_bytes(bytes[16..20].try_into()?),
            depth: u32::from_ne_bytes(bytes[20..24].try_into()?),
        })
    }
}

pub fn require_root() -> Result<()> {
    // SAFETY: geteuid takes no arguments.
    if unsafe { libc::geteuid() } != 0 {
        return Err("run on the test host with administrator privileges".into());
    }
    Ok(())
}

fn private_dir(path: &Path, magic: libc::c_long) -> Result<File> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(format!("expected a directory: {}", path.display()).into());
    }
    let dir = File::open(path)?;
    let meta = dir.metadata()?;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(format!(
            "expected a root-owned, non-writable directory: {}",
            path.display()
        )
        .into());
    }
    let mut fs_type = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: dir is live and fs_type points at writable storage.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), fs_type.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: fstatfs succeeded and initialized the structure.
    if unsafe { fs_type.assume_init() }.f_type != magic {
        return Err(format!("unexpected filesystem: {}", path.display()).into());
    }
    Ok(dir)
}

fn cgroup(path: &Path) -> Result<(u64, u32)> {
    let root = Path::new(CGROUP_ROOT);
    let relative = path.strip_prefix(root)?;
    if path.canonicalize()? != path || relative.as_os_str().is_empty() {
        return Err("use a canonical host cgroup path below /sys/fs/cgroup".into());
    }
    let dir = private_dir(path, libc::CGROUP2_SUPER_MAGIC)?;
    // kernfs exposes the cgroup ID as the inode number on 64-bit kernels.
    Ok((
        dir.metadata()?.ino(),
        relative.components().count().try_into()?,
    ))
}

fn empty(path: &Path) -> Result<()> {
    if !fs::read_to_string(path.join("cgroup.events"))?
        .lines()
        .any(|line| line == "populated 0")
    {
        return Err(format!("cgroup must be empty: {}", path.display()).into());
    }
    Ok(())
}

fn check_host() -> Result<()> {
    require_root()?;
    if !Path::new("/sys/kernel/btf/vmlinux").is_file() {
        return Err("kernel BTF is unavailable at /sys/kernel/btf/vmlinux".into());
    }
    let lsm = fs::read_to_string("/sys/kernel/security/lsm")
        .map_err(|e| format!("cannot read active LSMs (is securityfs mounted?): {e}"))?;
    if !lsm.trim().split(',').any(|name| name == "bpf") {
        return Err("BPF LSM is not enabled on this host".into());
    }
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    if !mountinfo.lines().any(|line| {
        line.split_once(" - ").is_some_and(|(mount, kind)| {
            let fields: Vec<_> = mount.split_whitespace().take(5).collect();
            fields.get(3..5) == Some(&["/", CGROUP_ROOT]) && kind.starts_with("cgroup2 ")
        })
    }) {
        return Err("the full host cgroup v2 hierarchy must be mounted at /sys/fs/cgroup".into());
    }
    Ok(())
}

pub fn initialize(pins: &Path, managed: &Path, fixture: &Path) -> Result<()> {
    check_host()?;
    let (id, depth) = cgroup(managed)?;
    let file = fs::symlink_metadata(fixture)?;
    if !file.is_file() || file.uid() != 0 || file.mode() & 0o022 != 0 {
        return Err(
            "fixture must be a root-owned regular file, not writable by group or others".into(),
        );
    }
    let device = (libc::major(file.dev()) << 20) | libc::minor(file.dev());
    let requested = Settings {
        managed: id,
        inode: file.ino(),
        device,
        depth,
    };
    let resources = Resources::load(fixture)?;
    let bindings = resources.bindings()?;
    let parent = pins.parent().ok_or("pin directory requires a parent")?;
    private_dir(parent, libc::BPF_FS_MAGIC as libc::c_long)?;
    match DirBuilder::new().mode(0o700).create(pins) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing = Installation::open(pins)?;
            if existing.settings != requested {
                return Err("refusing to replace an enforcer with different settings".into());
            }
            resources.verify(&existing.protected)?;
            println!("ready: link {}", existing.link_id);
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    let result = install(pins, managed, &requested, &bindings);
    if result.is_err() {
        for name in [LINK, PROGRAM, RULES, CONFIG, RENEW, PROTECTED] {
            let _ = fs::remove_file(pins.join(name));
        }
        let _ = fs::remove_dir(pins);
    }
    result
}

fn install(pins: &Path, managed: &Path, settings: &Settings, bindings: &[Binding]) -> Result<()> {
    empty(managed)?;
    let mut object = ObjectBuilder::default()
        .open_memory(include_bytes!(concat!(env!("OUT_DIR"), "/file_open.o")))?
        .load()
        .map_err(|e| {
            format!("loading BPF file_open program (check host authority and kernel support): {e}")
        })?;
    for mut map in object.maps_mut() {
        if map.name() == CONFIG {
            map.update(&ZERO, &settings.encode(), MapFlags::ANY)?;
            map.pin(pins.join(CONFIG))?;
            MapHandle::from_pinned_path(pins.join(CONFIG))?.freeze()?;
        } else if map.name() == RULES {
            map.pin(pins.join(RULES))?;
        } else if map.name() == PROTECTED {
            for (key, slot) in bindings {
                map.update(key, slot, MapFlags::NO_EXIST)?;
            }
            map.pin(pins.join(PROTECTED))?;
            MapHandle::from_pinned_path(pins.join(PROTECTED))?.freeze()?;
        }
    }
    object
        .progs_mut()
        .find(|p| p.name() == RENEW)
        .ok_or("missing BPF renewal program")?
        .pin(pins.join(RENEW))?;
    let mut program = object
        .progs_mut()
        .find(|p| p.name() == NAME)
        .ok_or("missing BPF program")?;
    program.pin(pins.join(PROGRAM))?;
    let mut link = program
        .attach_lsm()
        .map_err(|e| format!("attaching BPF LSM file_open: {e}"))?;
    link.pin(pins.join(LINK))?;
    verify(pins)
}

struct Installation {
    settings: Settings,
    policies: MapHandle,
    protected: MapHandle,
    renewal: ProgramHandle,
    link_id: u32,
    _link: Link,
}

impl Installation {
    fn open(pins: &Path) -> Result<Self> {
        let dir = private_dir(pins, libc::BPF_FS_MAGIC as libc::c_long)
            .map_err(|e| format!("cannot open Taru installation at {}: {e}", pins.display()))?;
        if dir.metadata()?.mode() & 0o077 != 0 {
            return Err("pin directory must be private to the host administrator".into());
        }
        let link = Link::open(pins.join(LINK))?;
        let link_info = link.info()?;
        let program = ProgramHandle::from_pinned_path(pins.join(PROGRAM))?;
        let config = MapHandle::from_pinned_path(pins.join(CONFIG))?;
        let policies = MapHandle::from_pinned_path(pins.join(RULES))?;
        let protected = MapHandle::from_pinned_path(pins.join(PROTECTED))?;
        let renewal = ProgramHandle::from_pinned_path(pins.join(RENEW))?;
        let config_info = config.info()?;
        let policy_info = policies.info()?;
        let frozen = config.query_fdinfo()?.frozen == Some(true);
        // SAFETY: the hook name is a static NUL-terminated string.
        let hook =
            unsafe { sys::libbpf_find_vmlinux_btf_id(c"file_open".as_ptr(), sys::BPF_LSM_MAC) };
        if hook <= 0 {
            return Err("could not resolve the kernel's BPF LSM file_open hook".into());
        }
        let (info, ids) = program_info::<3>(&program)?;
        let (renew_info, renew_ids) = program_info::<1>(&renewal)?;
        if !matches!(link_info.info, LinkTypeInfo::Tracing(ref info) if matches!(info.attach_type, ProgramAttachType::LsmMac) && info.target_btf_id == hook as u32)
            || link_info.prog_id != info.id
            || info.type_ != sys::BPF_PROG_TYPE_LSM
            || !frozen
            || !has_name(&info, NAME)
            || info.nr_map_ids != 3
            || !ids.contains(&config_info.info.id)
            || !ids.contains(&policy_info.info.id)
            || !ids.contains(&protected.info()?.info.id)
            || protected.query_fdinfo()?.frozen != Some(true)
            || protected.map_type() != MapType::Hash
            || protected.key_size() != 16
            || protected.value_size() != BINDING_SIZE as u32
            || protected.max_entries() != MAX_RESOURCES
            || renew_info.type_ != sys::BPF_PROG_TYPE_SYSCALL
            || !has_name(&renew_info, RENEW)
            || renew_info.nr_map_ids != 1
            || renew_ids != [policy_info.info.id]
            || config.map_type() != MapType::Array
            || config.key_size() != 4
            || config.value_size() != Settings::SIZE as u32
            || config.max_entries() != 1
            || policies.map_type() != MapType::HashOfMaps
            || policies.key_size() != 8
            || policies.value_size() != 4
            || policies.max_entries() != 64
        {
            return Err(
                "pinned link, program and maps are not a compatible Taru installation".into(),
            );
        }
        let settings = Settings::decode(
            &config
                .lookup(&ZERO, MapFlags::ANY)?
                .ok_or("missing settings")?,
        )?;
        Ok(Self {
            settings,
            policies,
            protected,
            renewal,
            link_id: link_info.id,
            _link: link,
        })
    }

    fn key(&self, path: &Path) -> Result<[u8; 8]> {
        let (id, depth) = cgroup(path)?;
        let (parent, _) = cgroup(path.parent().ok_or("workload has no cgroup parent")?)?;
        if parent != self.settings.managed || depth != self.settings.depth + 1 {
            return Err("workload must be a direct child of the configured managed cgroup".into());
        }
        Ok(id.to_ne_bytes())
    }

    fn register(&self, key: &[u8; 8], deadline: u64) -> Result<()> {
        self.register_rules(key, [(0, deadline, 0)])
    }

    fn register_rules(
        &self,
        key: &[u8; 8],
        rules: impl IntoIterator<Item = (u32, u64, u64)>,
    ) -> Result<()> {
        let inner = MapHandle::create(
            MapType::Hash,
            Some("open_rule"),
            4,
            16,
            MAX_RESOURCES,
            &sys::bpf_map_create_opts {
                sz: std::mem::size_of::<sys::bpf_map_create_opts>() as _,
                ..Default::default()
            },
        )?;
        for (slot, deadline, ceiling) in rules {
            let mut value = [0; 16];
            value[..8].copy_from_slice(&deadline.to_ne_bytes());
            value[8..].copy_from_slice(&ceiling.to_ne_bytes());
            inner.update(&slot.to_ne_bytes(), &value, MapFlags::NO_EXIST)?;
        }
        inner.freeze()?;
        self.policies
            .update(
                key,
                &inner.as_fd().as_raw_fd().to_ne_bytes(),
                MapFlags::NO_EXIST,
            )
            .map_err(|e| {
                format!(
                    "cannot publish workload policy (already registered or capacity exceeded): {e}"
                )
            })?;
        Ok(())
    }

    fn renew(&self, key: &[u8; 8], resource: u32) -> Result<bool> {
        // Syscall-type programs copy their context back to this buffer.
        let mut context = [0; 16];
        context[..8].copy_from_slice(key);
        context[8..12].copy_from_slice(&resource.to_ne_bytes());
        let mut opts = sys::bpf_test_run_opts {
            sz: std::mem::size_of::<sys::bpf_test_run_opts>() as _,
            ctx_in: context.as_mut_ptr().cast(),
            ctx_size_in: context.len() as u32,
            ..Default::default()
        };
        // SAFETY: the mutable context and options remain live for the synchronous syscall.
        if unsafe { sys::bpf_prog_test_run_opts(self.renewal.as_fd().as_raw_fd(), &mut opts) } != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(opts.retval == 0)
    }
}

fn program_info<const N: usize>(program: &ProgramHandle) -> Result<(sys::bpf_prog_info, [u32; N])> {
    let mut ids = [0; N];
    let mut info = sys::bpf_prog_info {
        nr_map_ids: N as u32,
        map_ids: ids.as_mut_ptr() as u64,
        ..Default::default()
    };
    let mut size = std::mem::size_of_val(&info) as u32;
    // SAFETY: the program FD, info, size and map ID storage remain live.
    let status = unsafe {
        sys::bpf_obj_get_info_by_fd(
            program.as_fd().as_raw_fd(),
            (&mut info as *mut sys::bpf_prog_info).cast(),
            &mut size,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok((info, ids))
}

fn has_name(info: &sys::bpf_prog_info, name: &str) -> bool {
    info.name.iter().map(|&byte| byte as u8).eq(name
        .bytes()
        .chain(std::iter::repeat_n(0, info.name.len() - name.len())))
}

pub fn verify(pins: &Path) -> Result<()> {
    check_host()?;
    let installation = Installation::open(pins)?;
    println!("ready: link {}", installation.link_id);
    Ok(())
}

fn monotonic_ns() -> Result<u64> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: now is valid writable storage for clock_gettime.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let now = Duration::new(now.tv_sec.try_into()?, now.tv_nsec.try_into()?);
    Ok(now.as_nanos().try_into()?)
}

fn inspect(installation: &Installation, key: &[u8; 8]) -> Result<()> {
    let id = installation
        .policies
        .lookup(key, MapFlags::ANY)?
        .ok_or("workload is not registered")?;
    let rules = MapHandle::from_map_id(u32::from_ne_bytes(id.as_slice().try_into()?))?;
    let mut catalog = Vec::new();
    for identity in installation.protected.keys() {
        let value = installation
            .protected
            .lookup(&identity, MapFlags::ANY)?
            .ok_or("missing protected catalog entry")?;
        let (slot, name) = value.split_at(4);
        let name = name.split(|&byte| byte == 0).next().unwrap_or_default();
        catalog.push((
            u32::from_ne_bytes(slot.try_into()?),
            std::str::from_utf8(name)?.to_owned(),
        ));
    }
    catalog.sort_unstable();
    for (slot, name) in catalog {
        let decision = match rules.lookup(&slot.to_ne_bytes(), MapFlags::ANY)? {
            None => "deny",
            Some(rule) => {
                match u64::from_ne_bytes(rule.get(..8).ok_or("invalid file-open rule")?.try_into()?)
                {
                    0 => "deny",
                    u64::MAX => "allow",
                    deadline if (deadline & !RENEWAL_PENDING) > monotonic_ns()? => "leased",
                    _ => "expired",
                }
            }
        };
        println!(
            "{decision}: cgroup {} (link {}) resource {name}",
            u64::from_ne_bytes(*key),
            installation.link_id
        );
    }
    Ok(())
}

pub fn policy(pins: &Path, command: &str, group: &Path) -> Result<()> {
    check_host()?;
    let installation = Installation::open(pins)?;
    let key = installation.key(group)?;
    match command {
        "allow" | "deny" => {
            installation.register(&key, if command == "allow" { u64::MAX } else { 0 })?;
            println!(
                "{command}: cgroup {} (link {})",
                u64::from_ne_bytes(key),
                installation.link_id
            );
        }
        "inspect" => inspect(&installation, &key)?,
        "retire" => {
            empty(group)?;
            installation.policies.delete(&key)?;
            println!("retired: cgroup {}", u64::from_ne_bytes(key));
        }
        _ => return Err("unknown policy command".into()),
    }
    Ok(())
}
