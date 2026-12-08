use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use super::network::{Network, Settings};
use crate::Result;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    profiles: BTreeMap<String, Settings>,
    workers: BTreeMap<String, WorkerConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerConfig {
    path: PathBuf,
    profile: String,
}

pub struct Workers {
    profiles: BTreeMap<String, Network>,
    workers: BTreeMap<String, WorkerConfig>,
}

impl Workers {
    pub fn load(workspace: &Path, uid: u32, gid: u32) -> Result<Self> {
        let config = match std::env::var_os("TARU_WORKER_CONFIG") {
            Some(path) => {
                let path = trusted_file(Path::new(&path), workspace)?;
                if path.metadata()?.len() > 64 * 1024 {
                    return Err("worker config exceeds 64 KiB".into());
                }
                serde_json::from_slice::<Config>(&fs::read(path)?)?
            }
            None => Config::default(),
        };
        if config.profiles.len() > 16 || config.workers.len() > 64 {
            return Err("worker config allows at most 16 profiles and 64 workers".into());
        }
        let mut profiles = BTreeMap::new();
        for (name, settings) in config.profiles {
            validate_name(&name)?;
            let network = Network::from_settings(settings, workspace, uid, gid)?;
            drop(network.open()?);
            profiles.insert(name, network);
        }
        let mut workers = config.workers;
        for (name, worker) in &mut workers {
            validate_name(name)?;
            if !profiles.contains_key(&worker.profile) {
                return Err(format!(
                    "worker `{name}` refers to unknown profile `{}`",
                    worker.profile
                )
                .into());
            }
            worker.path = trusted_file(&worker.path, workspace)?;
            let mode = worker.path.metadata()?.mode();
            if mode & 0o001 == 0 || mode & 0o6000 != 0 {
                return Err(format!(
                    "worker `{name}` must be executable by the worker UID and non-setuid"
                )
                .into());
            }
        }
        Ok(Self { profiles, workers })
    }

    pub fn worker(&self, name: &str, profile: &str) -> Result<Arc<Path>> {
        self.workers
            .get(name)
            .filter(|worker| worker.profile == profile)
            .map(|worker| Arc::from(worker.path.as_path()))
            .ok_or_else(|| {
                format!("worker `{name}` is not installed for profile `{profile}`").into()
            })
    }

    pub fn network(&self, profile: &str) -> Result<&Network> {
        self.profiles
            .get(profile)
            .ok_or_else(|| format!("unknown worker profile `{profile}`").into())
    }
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(format!("invalid worker or profile name `{name}`").into());
    }
    Ok(())
}

pub(super) fn trusted_file(path: &Path, workspace: &Path) -> Result<PathBuf> {
    let canonical = path.canonicalize()?;
    if !path.is_absolute() || canonical.starts_with(workspace) {
        return Err("worker assets require absolute paths outside the workspace".into());
    }
    for entry in canonical.ancestors() {
        let metadata = entry.symlink_metadata()?;
        if metadata.uid() != 0
            || metadata.mode() & 0o022 != 0
            || (entry == canonical && !metadata.is_file())
            || (entry != canonical && !metadata.is_dir())
        {
            return Err(format!(
                "worker asset path must be root-controlled: {}",
                entry.display()
            )
            .into());
        }
    }
    Ok(canonical)
}
