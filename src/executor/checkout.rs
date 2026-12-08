use std::collections::BTreeMap;
use std::path::PathBuf;

use super::ExecutorError;

/// Controls an explicitly configured workspace operation. Unlisted operations are denied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Allow,
    Deny,
    Ask,
}

#[derive(Clone, Default)]
pub(super) struct CheckoutConfig {
    pub source: PathBuf,
    pub publish: BTreeMap<String, Permission>,
    pub downloads: BTreeMap<String, (String, Permission)>,
    pub apply: BTreeMap<String, Permission>,
}

impl CheckoutConfig {
    pub fn validate(mut self) -> Result<Self, ExecutorError> {
        if self.source.as_os_str().is_empty() {
            return Err(ExecutorError::Configuration(
                "workspace operations require an isolated checkout".into(),
            ));
        }
        self.source = super::bundled::directory(&self.source)?;
        for name in self
            .publish
            .keys()
            .chain(self.downloads.keys())
            .chain(self.apply.keys())
        {
            if name.len() > 64 || !name.split('.').all(crate::tool::valid_name) {
                return Err(ExecutorError::Configuration(format!(
                    "invalid top-level workspace filename `{name}`"
                )));
            }
        }
        for (url, _) in self.downloads.values() {
            validate_url(url)?;
        }
        Ok(self)
    }
}

pub(super) fn validate_url(url: &str) -> Result<(), ExecutorError> {
    let parsed =
        reqwest::Url::parse(url).map_err(|e| ExecutorError::Configuration(e.to_string()))?;
    if parsed.scheme() != "https"
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ExecutorError::Configuration(
            "downloads require an HTTPS URL without credentials or a fragment".into(),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use schemars::{JsonSchema, schema_for};
    use serde::Deserialize;
    use serde_json::json;

    use super::*;
    use crate::error::ProviderError;
    use crate::executor::{DOWNLOAD_TOOL, PUBLISH_TOOL, SandboxProfile};
    use crate::{ApprovalRule, Tool, ToolDefinition};

    const MAX_SOURCE: u64 = 128 * 1024 * 1024;
    const MAX_ARTIFACT: usize = 64 * 1024 * 1024;
    const MAX_REVIEW_FILE: u64 = 8192;

    pub(in crate::executor) struct PrivateCheckout {
        pub _directory: tempfile::TempDir,
        baseline: BTreeMap<String, (Vec<u8>, u32)>,
        trees: BTreeMap<String, tree::Tree>,
    }

    pub(in crate::executor) fn snapshot(
        profile: &SandboxProfile,
    ) -> Result<SandboxProfile, ExecutorError> {
        let config = profile
            .checkout
            .as_ref()
            .ok_or_else(|| ExecutorError::Configuration("missing checkout configuration".into()))?;
        let directory = tempfile::tempdir()?;
        if directory.path().canonicalize()?.starts_with(&config.source) {
            return Err(ExecutorError::Configuration(
                "checkout source must not contain the executor's temporary directory".into(),
            ));
        }
        // Keep the actual checkout under a private parent, separate from the sandbox mount root.
        let workspace = directory.path().join("workspace");
        fs::create_dir(&workspace)?;
        let mut bytes_left = MAX_SOURCE;
        let mut entries_left = 8192;
        copy_tree(
            &config.source,
            &workspace,
            0,
            &mut bytes_left,
            &mut entries_left,
        )?;
        let mut baseline = BTreeMap::new();
        for (name, permission) in &config.publish {
            if *permission != Permission::Deny {
                let (bytes, _) = read_review_file(&workspace.join(name))?;
                // The copy intentionally grants owner write access; preserve original mode on publication.
                let original = open_regular(&config.source.join(name))?
                    .metadata()?
                    .permissions()
                    .mode();
                baseline.insert(name.clone(), (bytes, original & 0o777));
            }
        }
        let mut trees = BTreeMap::new();
        for (name, permission) in &config.apply {
            if *permission != Permission::Deny {
                let original = tree::read(&config.source.join(name))?;
                let mut copied = tree::read(&workspace.join(name))?;
                tree::normalize_modes(&original, &mut copied);
                if original != copied {
                    return Err(ExecutorError::Rejected(
                        "checkout source changed while copying".into(),
                    ));
                }
                trees.insert(name.clone(), original);
            }
        }
        Ok(SandboxProfile {
            workspace: Some(workspace),
            private: Some(Arc::new(PrivateCheckout {
                _directory: directory,
                baseline,
                trees,
            })),
            ..profile.clone()
        })
    }

    fn open_regular(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a regular file",
            ));
        }
        Ok(file)
    }

    fn copy_tree(
        source: &Path,
        dest: &Path,
        depth: usize,
        bytes: &mut u64,
        entries: &mut usize,
    ) -> io::Result<()> {
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            if entry.file_name() == ".git" {
                continue;
            }
            if depth >= 64 || *entries == 0 {
                return Err(io::Error::other(
                    "checkout snapshot exceeds its depth or entry limit",
                ));
            }
            *entries -= 1;
            let target = dest.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                fs::create_dir(&target)?;
                copy_tree(&entry.path(), &target, depth + 1, bytes, entries)?;
            } else {
                if !entry.file_type()?.is_file() {
                    return Err(io::Error::other(format!(
                        "checkout must contain only regular files and directories: {}",
                        entry.path().display()
                    )));
                }
                let file = open_regular(&entry.path())?;
                let mode = file.metadata()?.permissions().mode() & 0o777;
                let mut output = File::create(&target)?;
                let copied = io::copy(&mut file.take(*bytes + 1), &mut output)?;
                *bytes = bytes
                    .checked_sub(copied)
                    .ok_or_else(|| io::Error::other("checkout snapshot exceeds 128 MiB"))?;
                output.set_permissions(fs::Permissions::from_mode(mode | 0o600))?;
            }
        }
        Ok(())
    }

    fn read_review_file(path: &Path) -> io::Result<(Vec<u8>, u32)> {
        let file = open_regular(path)?;
        let mode = file.metadata()?.permissions().mode() & 0o777;
        let mut bytes = Vec::new();
        file.take(MAX_REVIEW_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_REVIEW_FILE || std::str::from_utf8(&bytes).is_err() {
            return Err(io::Error::other(
                "publication requires UTF-8 files of at most 8 KiB",
            ));
        }
        Ok((bytes, mode))
    }

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Resource {
        name: String,
    }

    pub(in crate::executor) fn tools(profile: Arc<SandboxProfile>) -> Vec<Tool> {
        let Some(config) = profile.checkout.as_ref() else {
            return Vec::new();
        };
        let mut tools: Vec<_> = [true, false].into_iter().filter_map(|publish| {
            let names: Vec<_> = if publish {
                config.publish.iter().filter_map(|(name, policy)| (*policy != Permission::Deny).then_some(name)).collect()
            } else {
                config.downloads.iter().filter_map(|(name, (_, policy))| (*policy != Permission::Deny).then_some(name)).collect()
            };
            if names.is_empty() {
                return None;
            }
            let description = if publish {
                "Publish a configured edited file to its original checkout."
            } else {
                "Download a configured HTTPS artifact into the private checkout under its name."
            };
            let mut parameters = schema_for!(Resource).to_value();
            parameters.as_object_mut().expect("object schema").remove("$schema");
            parameters["properties"]["name"]["enum"] = json!(names);
            let config = config.clone();
            let profile = Arc::clone(&profile);
            Some(Tool::with_blocking_preparation(
                ToolDefinition { name: if publish { PUBLISH_TOOL } else { DOWNLOAD_TOOL }.into(), description: description.into(), parameters },
                move |tool, args| {
                    let Resource { name } = serde_json::from_value(args).map_err(|source| ProviderError::InvalidToolArguments { tool: tool.into(), source })?;
                    let (permission, url) = if publish {
                        (config.publish.get(&name).copied(), None)
                    } else {
                        config.downloads.get(&name).map_or((None, None), |(url, permission)| (Some(*permission), Some(url.clone())))
                    };
                    let rule = match permission {
                        Some(Permission::Allow) => ApprovalRule::NoReview,
                        Some(Permission::Ask) => ApprovalRule::AskEveryTime,
                        _ => return Err(ProviderError::Executor(ExecutorError::Rejected("workspace operation is not permitted".into()))),
                    };
                    let directory = profile.workspace.as_ref().expect("checkout initialized");
                    let snapshot = if publish {
                        let (before, mode) = &profile.private.as_ref().expect("checkout initialized").baseline[&name];
                        let (after, _) = read_review_file(&directory.join(&name)).map_err(ExecutorError::from).map_err(ProviderError::Executor)?;
                        if &after == before {
                            return Err(ProviderError::Executor(ExecutorError::Rejected("workspace file has not changed".into())));
                        }
                        Some((before.clone(), *mode, after))
                    } else {
                        None
                    };
                    let preview = if let Some((before, _, after)) = &snapshot {
                        json!({ "file": name, "before": String::from_utf8_lossy(before), "after": String::from_utf8_lossy(after) })
                    } else {
                        json!({ "name": name, "method": "GET", "url": url })
                    }.to_string();
                    let profile = Arc::clone(&profile);
                    Ok((rule, Box::new(move || {
                        (Some(preview), Box::pin(async move {
                            let result = match snapshot {
                                Some((before, mode, after)) => crate::blocking::run(move || publish_file(&profile, &name, &before, mode, &after)).await.map_err(|error| ProviderError::Executor(io::Error::other(error).into()))?,
                                None => download(profile, name, &url.expect("configured download")).await,
                            };
                            result.map_err(ProviderError::Executor)
                        }))
                    })))
                },
            ))
        }).collect();
        if let Some(tool) = tree::tool(profile) {
            tools.push(tool);
        }
        tools
    }

    fn publish_file(
        profile: &SandboxProfile,
        name: &str,
        before: &[u8],
        mode: u32,
        after: &[u8],
    ) -> Result<serde_json::Value, ExecutorError> {
        let source = &profile
            .checkout
            .as_ref()
            .expect("configured checkout")
            .source;
        let _lock = lock_source(source)?;
        let destination = source.join(name);
        let (current, current_mode) = read_review_file(&destination)?;
        if current != before || current_mode != mode {
            return Err(ExecutorError::Rejected(
                "publication conflict: original file changed".into(),
            ));
        }
        let mut staged = tempfile::NamedTempFile::new_in(source)?;
        staged.write_all(after)?;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        staged.as_file().sync_all()?;
        staged.persist(&destination).map_err(|error| error.error)?;
        Ok(json!({ "published": name }))
    }

    fn lock_source(source: &Path) -> io::Result<File> {
        let lock = File::open(source)?;
        // SAFETY: the descriptor stays open until the atomic publication completes.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(lock)
    }
    async fn download(
        profile: Arc<SandboxProfile>,
        name: String,
        url: &str,
    ) -> Result<serde_json::Value, ExecutorError> {
        // Keep the private checkout alive even if the waiter is dropped while
        // the worker is touching its temporary file.
        let (mut file, mut profile) = crate::blocking::run(move || {
            let directory = profile.workspace.as_ref().expect("checkout is initialized");
            Ok::<_, io::Error>((tempfile::NamedTempFile::new_in(directory)?, profile))
        })
        .await
        .map_err(io::Error::other)??;
        let mut response = response(url).await?;
        let mut len = 0;
        while let Some(chunk) = response.chunk().await.map_err(network_error)? {
            len = count_bytes(len, chunk.len(), MAX_ARTIFACT)?;
            (file, profile) = crate::blocking::run(move || {
                file.write_all(&chunk)?;
                Ok::<_, io::Error>((file, profile))
            })
            .await
            .map_err(io::Error::other)??;
        }
        crate::blocking::run(move || {
            let directory = profile.workspace.as_ref().expect("checkout is initialized");
            file.persist_noclobber(directory.join(&name))
                .map_err(|error| error.error)?;
            Ok(json!({ "path": format!("/workspace/{name}"), "bytes": len }))
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(in crate::executor) async fn fetch(
        url: &str,
        max_bytes: usize,
        output: &mut Vec<u8>,
    ) -> Result<usize, ExecutorError> {
        let mut response = response(url).await?;
        let mut len = 0;
        while let Some(chunk) = response.chunk().await.map_err(network_error)? {
            len = count_bytes(len, chunk.len(), max_bytes)?;
            output.extend_from_slice(&chunk);
        }
        Ok(len)
    }

    fn count_bytes(len: usize, chunk: usize, max_bytes: usize) -> Result<usize, ExecutorError> {
        len.checked_add(chunk)
            .filter(|len| *len <= max_bytes)
            .ok_or_else(|| ExecutorError::Rejected("download exceeds its byte limit".into()))
    }

    async fn response(url: &str) -> Result<reqwest::Response, ExecutorError> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(network_error)?;
        let response = client.get(url).send().await.map_err(network_error)?;
        if !response.status().is_success() {
            return Err(ExecutorError::Rejected(format!(
                "download returned HTTP {}",
                response.status()
            )));
        }
        Ok(response)
    }

    fn network_error(error: reqwest::Error) -> ExecutorError {
        ExecutorError::Rejected(format!("HTTPS download failed: {}", error.without_url()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::tool::registry::ToolRegistry;

        #[tokio::test]
        async fn subtree_publication_stays_bound_to_reviewed_tree() {
            let root = tempfile::tempdir().unwrap();
            let source = root.path().join("src");
            fs::create_dir(&source).unwrap();
            fs::write(source.join("old"), "original").unwrap();
            let profile = SandboxProfile::new()
                .private_checkout(root.path())
                .apply_changes("src", Permission::Ask)
                .build()
                .unwrap();
            let profile = Arc::new(
                crate::blocking::run(move || snapshot(&profile))
                    .await
                    .unwrap()
                    .unwrap(),
            );
            let draft = profile.workspace.as_ref().unwrap().join("src");
            fs::rename(draft.join("old"), draft.join("new")).unwrap();
            fs::write(draft.join("new"), "reviewed").unwrap();
            let registry = ToolRegistry::bind(Vec::new()).unwrap();
            let mut run = registry.for_run();
            for tool in tools(profile) {
                run.add_builtin(tool);
            }

            let pending = run
                .prepare(crate::executor::APPLY_TOOL, json!({"name":"src"}))
                .await
                .unwrap();
            let result = run
                .invoke(
                    pending,
                    |_, _, preview| async {
                        assert!(preview.unwrap().contains("reviewed"));
                        fs::write(source.join("old"), "conflict").unwrap();
                        Ok(())
                    },
                    || {},
                )
                .await;
            assert!(
                matches!(result, Err(ProviderError::Executor(ExecutorError::Rejected(reason))) if reason.contains("publication conflict"))
            );
            assert_eq!(fs::read_to_string(source.join("old")).unwrap(), "conflict");

            fs::write(source.join("old"), "original").unwrap();
            let pending = run
                .prepare(crate::executor::APPLY_TOOL, json!({"name":"src"}))
                .await
                .unwrap();
            run.invoke(
                pending,
                |_, _, preview| async {
                    assert!(preview.unwrap().contains("reviewed"));
                    fs::write(draft.join("new"), "not reviewed").unwrap();
                    Ok(())
                },
                || {},
            )
            .await
            .unwrap();
            assert!(!source.join("old").exists());
            assert_eq!(fs::read_to_string(source.join("new")).unwrap(), "reviewed");
        }

        #[tokio::test]
        async fn publication_stays_bound_to_reviewed_contents() {
            let root = tempfile::tempdir().unwrap();
            let source = root.path().join("note.txt");
            fs::write(&source, "original").unwrap();
            let profile = SandboxProfile::new()
                .isolated_checkout(root.path())
                .publish_file("note.txt", Permission::Ask)
                .build()
                .unwrap();
            let profile = Arc::new(
                crate::blocking::run(move || snapshot(&profile))
                    .await
                    .unwrap()
                    .unwrap(),
            );
            let draft = profile.workspace.as_ref().unwrap().join("note.txt");
            fs::write(&draft, "reviewed").unwrap();
            let registry = ToolRegistry::bind(Vec::new()).unwrap();
            let mut run = registry.for_run();
            for tool in tools(profile) {
                run.add_builtin(tool);
            }

            let pending = run
                .prepare(PUBLISH_TOOL, json!({"name":"note.txt"}))
                .await
                .unwrap();
            let result = run
                .invoke(
                    pending,
                    |_, _, preview| async {
                        assert!(preview.unwrap().contains("reviewed"));
                        Err(ProviderError::RunCancelled)
                    },
                    || panic!("cancelled review must not dispatch"),
                )
                .await;
            assert!(matches!(result, Err(ProviderError::RunCancelled)));
            assert_eq!(fs::read_to_string(&source).unwrap(), "original");

            let pending = run
                .prepare(PUBLISH_TOOL, json!({"name":"note.txt"}))
                .await
                .unwrap();
            let result = run
                .invoke(
                    pending,
                    |_, _, preview| async {
                        assert!(preview.unwrap().contains("reviewed"));
                        fs::write(&source, "conflict").unwrap();
                        Ok(())
                    },
                    || {},
                )
                .await;
            assert!(
                matches!(result, Err(ProviderError::Executor(ExecutorError::Rejected(reason))) if reason.contains("publication conflict"))
            );
            assert_eq!(fs::read_to_string(&source).unwrap(), "conflict");

            fs::write(&source, "original").unwrap();
            let pending = run
                .prepare(PUBLISH_TOOL, json!({"name":"note.txt"}))
                .await
                .unwrap();
            run.invoke(
                pending,
                |_, _, preview| async {
                    assert!(preview.unwrap().contains("reviewed"));
                    fs::write(&draft, "not reviewed").unwrap();
                    Ok(())
                },
                || {},
            )
            .await
            .unwrap();
            assert_eq!(fs::read_to_string(&source).unwrap(), "reviewed");
        }
    }

    #[path = "tree.rs"]
    mod tree;
}

#[cfg(target_os = "linux")]
pub(super) use linux::{PrivateCheckout, fetch, snapshot, tools};
