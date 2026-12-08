use std::collections::BTreeSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;

use super::*;
use crate::executor::APPLY_TOOL;

const MAX_TREE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TREE_ENTRIES: usize = 512;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::executor::checkout) struct Entry {
    mode: u32,
    text: Option<String>,
}

pub(in crate::executor::checkout) type Tree = BTreeMap<PathBuf, Entry>;

fn mount_id(path: &Path) -> io::Result<u64> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut info = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: path is NUL-terminated and info points to writable statx storage.
    if unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_MNT_ID,
            info.as_mut_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statx completed successfully.
    let info = unsafe { info.assume_init() };
    if info.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(io::Error::other(
            "subtree publication requires mount identity support",
        ));
    }
    Ok(info.stx_mnt_id)
}

fn check_metadata(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    // SAFETY: these getters take no arguments.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    if meta.uid() != uid || meta.gid() != gid {
        return Err(io::Error::other(
            "apply-back requires app-owned files and directories",
        ));
    }
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the NUL-terminated path remains live; a null buffer requests the size.
    let size = unsafe { libc::llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EOPNOTSUPP) {
            return Err(error);
        }
    }
    if size > 0 {
        return Err(io::Error::other(
            "apply-back does not replace files with extended attributes",
        ));
    }
    Ok(())
}

pub(super) fn read(root: &Path) -> io::Result<Tree> {
    let parent = root
        .parent()
        .ok_or_else(|| io::Error::other("subtree has no parent"))?;
    if !root.symlink_metadata()?.is_dir() {
        return Err(io::Error::other(
            "apply-back requires an existing ordinary directory",
        ));
    }
    let mut scan = Scan {
        root,
        mount: mount_id(parent)?,
        remaining: MAX_TREE_BYTES,
        tree: BTreeMap::new(),
    };
    scan.entry(Path::new(""), 0)?;
    Ok(scan.tree)
}

struct Scan<'a> {
    root: &'a Path,
    mount: u64,
    remaining: u64,
    tree: Tree,
}

impl Scan<'_> {
    fn entry(&mut self, relative: &Path, depth: usize) -> io::Result<()> {
        if depth > 32 || self.tree.len() >= MAX_TREE_ENTRIES {
            return Err(io::Error::other(
                "apply-back subtree exceeds its depth or entry limit",
            ));
        }
        let path = if relative.as_os_str().is_empty() {
            self.root.to_owned()
        } else {
            self.root.join(relative)
        };
        let meta = path.symlink_metadata()?;
        if mount_id(&path)? != self.mount || meta.mode() & 0o7000 != 0 {
            return Err(io::Error::other(
                "apply-back does not support mount points or special mode bits",
            ));
        }
        check_metadata(&path, &meta)?;
        let text = if meta.is_dir() {
            None
        } else {
            if !meta.is_file() || meta.nlink() != 1 {
                return Err(io::Error::other(
                    "apply-back requires regular files without hard links",
                ));
            }
            let mut text = String::new();
            open_regular(&path)?
                .take(self.remaining + 1)
                .read_to_string(&mut text)?;
            self.remaining = self
                .remaining
                .checked_sub(text.len() as u64)
                .ok_or_else(|| io::Error::other("apply-back subtree exceeds 2 MiB"))?;
            Some(text)
        };
        self.tree.insert(
            relative.into(),
            Entry {
                mode: meta.mode() & 0o777,
                text,
            },
        );
        if meta.is_dir() {
            for child in fs::read_dir(path)? {
                let name = child?.file_name();
                if name == ".git"
                    || name
                        .to_str()
                        .is_none_or(|name| name.chars().any(char::is_control))
                {
                    return Err(io::Error::other(
                        "apply-back does not support repository metadata or invalid filenames",
                    ));
                }
                self.entry(&relative.join(name), depth + 1)?;
            }
        }
        Ok(())
    }
}

pub(super) fn normalize_modes(before: &Tree, after: &mut Tree) {
    for (path, candidate) in after {
        if let Some(original) = before.get(path) {
            if candidate.text.is_none() && original.text.is_none() {
                // The private copy uses a standard writable directory mode.
                candidate.mode = original.mode;
            } else if candidate.text.is_some()
                && original.text.is_some()
                && candidate.mode == original.mode | 0o600
            {
                candidate.mode = original.mode;
            }
        }
    }
}

pub(super) fn tool(profile: Arc<SandboxProfile>) -> Option<Tool> {
    let config = profile.checkout.as_ref()?;
    let names: Vec<_> = config
        .apply
        .iter()
        .filter_map(|(name, policy)| (*policy != Permission::Deny).then_some(name))
        .collect();
    if names.is_empty() {
        return None;
    }
    let mut parameters = schema_for!(Resource).to_value();
    parameters
        .as_object_mut()
        .expect("object schema")
        .remove("$schema");
    parameters["properties"]["name"]["enum"] = json!(names);
    Some(Tool::with_blocking_preparation(
        ToolDefinition {
            name: APPLY_TOOL.into(),
            description: "Apply a configured edited directory back as one atomic change.".into(),
            parameters,
        },
        move |tool, args| {
            let Resource { name } = serde_json::from_value(args).map_err(|source| {
                ProviderError::InvalidToolArguments {
                    tool: tool.into(),
                    source,
                }
            })?;
            let result = prepare(&profile, name).map_err(ProviderError::Executor)?;
            Ok(result)
        },
    ))
}

fn prepare(
    profile: &Arc<SandboxProfile>,
    name: String,
) -> Result<(ApprovalRule, crate::tool::PrepareInvocation), ExecutorError> {
    let config = profile.checkout.as_ref().expect("configured checkout");
    let rule = match config.apply.get(&name) {
        Some(Permission::Ask) => ApprovalRule::AskEveryTime,
        Some(Permission::Allow) => ApprovalRule::NoReview,
        _ => {
            return Err(ExecutorError::Rejected(
                "subtree publication is not permitted".into(),
            ));
        }
    };
    let before = &profile
        .private
        .as_ref()
        .expect("initialized checkout")
        .trees[&name];
    let mut after = read(
        &profile
            .workspace
            .as_ref()
            .expect("initialized checkout")
            .join(&name),
    )?;
    normalize_modes(before, &mut after);
    if before == &after {
        return Err(ExecutorError::Rejected(
            "workspace directory has not changed".into(),
        ));
    }
    let preview = if rule == ApprovalRule::AskEveryTime {
        Some(preview(&name, before, &after)?)
    } else {
        None
    };
    let profile = Arc::clone(profile);
    Ok((
        rule,
        Box::new(move || {
            (
                preview,
                Box::pin(async move {
                    crate::blocking::run(move || apply(&profile, &name, &after))
                        .await
                        .map_err(|error| ProviderError::Executor(io::Error::other(error).into()))?
                        .map_err(ProviderError::Executor)
                }),
            )
        }),
    ))
}

fn preview(name: &str, before: &Tree, after: &Tree) -> Result<String, ExecutorError> {
    let paths: BTreeSet<_> = before.keys().chain(after.keys()).collect();
    let describe = |entry: Option<&Entry>| {
        entry.map(|entry| json!({"mode": format!("{:03o}", entry.mode), "text": entry.text}))
    };
    let changes: Vec<_> = paths
        .into_iter()
        .filter_map(|path| {
            let (old, new) = (before.get(path), after.get(path));
            (old != new)
                .then(|| json!({"path": path, "before": describe(old), "after": describe(new)}))
        })
        .collect();
    let preview = json!({"directory": name, "changes": changes}).to_string();
    if preview.len() > 32 * 1024 {
        return Err(ExecutorError::Rejected(
            "change set is too large for exact review (32 KiB)".into(),
        ));
    }
    Ok(preview)
}

fn apply(
    profile: &SandboxProfile,
    name: &str,
    after: &Tree,
) -> Result<serde_json::Value, ExecutorError> {
    let source = &profile
        .checkout
        .as_ref()
        .expect("configured checkout")
        .source;
    let _lock = lock_source(source)?;
    let destination = source.join(name);
    let before = &profile
        .private
        .as_ref()
        .expect("initialized checkout")
        .trees[name];
    if &read(&destination)? != before {
        return Err(ExecutorError::Rejected(
            "publication conflict: original directory changed".into(),
        ));
    }
    let staging = tempfile::tempdir_in(source)?;
    let replacement = staging.path().join("replacement");
    for (path, entry) in after {
        let target = replacement.join(path);
        if let Some(text) = &entry.text {
            let mut file = File::create(&target)?;
            file.write_all(text.as_bytes())?;
            file.set_permissions(fs::Permissions::from_mode(entry.mode))?;
            file.sync_all()?;
        } else {
            fs::create_dir(target)?;
        }
    }
    for (path, entry) in after.iter().rev().filter(|(_, entry)| entry.text.is_none()) {
        let directory = File::open(replacement.join(path))?;
        directory.set_permissions(fs::Permissions::from_mode(entry.mode))?;
        directory.sync_all()?;
    }
    if &read(&replacement)? != after {
        return Err(ExecutorError::Rejected(
            "staged directory does not match the approved change set".into(),
        ));
    }
    File::open(staging.path())?.sync_all()?;
    let old = CString::new(destination.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let new = CString::new(replacement.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: both path pointers remain valid; exchange is atomic and has no fallback.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            new.as_ptr(),
            libc::AT_FDCWD,
            old.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(json!({ "applied": name }))
}
