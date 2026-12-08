use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use schemars::{JsonSchema, schema_for};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{ExecutionRequirement, Executor, ExecutorError, Permission};
use crate::error::ProviderError;
use crate::tool::{ToolImplementation, ToolInvocation};
use crate::{ApprovalRule, Tool, ToolDefinition};

/// An app-authorized input snapshot. The tool sees these exact bytes, read-only.
pub struct BoundInput {
    pub(super) slot: String,
    label: String,
    pub(super) bytes: Vec<u8>,
}

impl BoundInput {
    /// `label` is an app-provided description of the input for human review.
    pub fn new(slot: impl Into<String>, label: impl Into<String>, bytes: Vec<u8>) -> Self {
        Self {
            slot: slot.into(),
            label: label.into(),
            bytes,
        }
    }
}

type Resolve = dyn Fn(&str, Value) -> Result<(String, InputsFuture), ProviderError> + Send + Sync;
type InputsFuture = BoxFuture<'static, Result<Vec<BoundInput>, ExecutorError>>;
pub(crate) type PreparedExecution =
    BoxFuture<'static, Result<(Option<String>, ToolInvocation), ProviderError>>;

#[derive(Clone)]
enum Target {
    Local(PathBuf),
    Shared(String),
}

#[derive(Clone)]
pub(crate) struct Executable {
    target: Target,
    resolve: Arc<Resolve>,
    approval: ApprovalRule,
}

/// Builds a tool that launches a fixed, app-packaged executable without a shell.
pub struct ExecutableTool {
    definition: ToolDefinition,
    target: Target,
    resolve: Arc<Resolve>,
    approval: ApprovalRule,
}

impl ExecutableTool {
    /// The static worker receives the validated JSON arguments as its first
    /// argument. Use Serde and `JsonSchema` on the Rust input type.
    /// The resolver must authorize selectors in the application's scope.
    pub fn new<A, F, Fut>(
        name: impl Into<String>,
        description: impl Into<String>,
        path: impl AsRef<Path>,
        resolve: F,
    ) -> Self
    where
        A: DeserializeOwned + Serialize + JsonSchema + Send + 'static,
        F: Fn(A) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<BoundInput>, ExecutorError>> + Send + 'static,
    {
        Self::with_target(
            name,
            description,
            Target::Local(path.as_ref().into()),
            resolve,
        )
    }

    /// Calls a host-installed worker by ID. The host binds the ID to one execution profile.
    /// Only the typed JSON arguments are sent; no local executable path or input files are sent.
    pub fn shared<A>(
        name: impl Into<String>,
        description: impl Into<String>,
        worker: impl Into<String>,
    ) -> Self
    where
        A: DeserializeOwned + Serialize + JsonSchema + Send + 'static,
    {
        Self::with_target(
            name,
            description,
            Target::Shared(worker.into()),
            |_: A| async { Ok(Vec::new()) },
        )
    }

    fn with_target<A, F, Fut>(
        name: impl Into<String>,
        description: impl Into<String>,
        target: Target,
        resolve: F,
    ) -> Self
    where
        A: DeserializeOwned + Serialize + JsonSchema + Send + 'static,
        F: Fn(A) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<BoundInput>, ExecutorError>> + Send + 'static,
    {
        let resolve = Arc::new(resolve);
        let mut parameters = schema_for!(A).to_value();
        if let Some(fields) = parameters.as_object_mut() {
            fields.remove("$schema");
            fields.remove("title");
        }
        Self {
            definition: ToolDefinition {
                name: name.into(),
                description: description.into(),
                parameters,
            },
            target,
            resolve: Arc::new(move |name, arguments| {
                let arguments: A = serde_json::from_value(arguments).map_err(|source| {
                    ProviderError::InvalidToolArguments {
                        tool: name.into(),
                        source,
                    }
                })?;
                let encoded = serde_json::to_string(&arguments)
                    .map_err(|source| ProviderError::Executor(ExecutorError::Json(source)))?;
                let resolve = Arc::clone(&resolve);
                Ok((encoded, Box::pin(async move { resolve(arguments).await })))
            }),
            approval: ApprovalRule::NoReview,
        }
    }

    /// Requires fresh review after binding the input and before launching the worker.
    pub fn require_approval(mut self) -> Self {
        self.approval = ApprovalRule::AskEveryTime;
        self
    }

    /// Resolves the trusted application-supplied executable path.
    pub fn into_tool(self) -> Result<Tool, ExecutorError> {
        let target = match self.target {
            Target::Local(path) => {
                let path = path.canonicalize().map_err(|error| {
                    ExecutorError::Configuration(format!("worker `{}`: {error}", path.display()))
                })?;
                if !path.is_file() {
                    return Err(ExecutorError::Configuration(format!(
                        "worker is not a regular file: {}",
                        path.display()
                    )));
                }
                Target::Local(path)
            }
            Target::Shared(worker) if crate::tool::valid_name(&worker) => Target::Shared(worker),
            Target::Shared(_) => {
                return Err(ExecutorError::Configuration(
                    "invalid shared worker ID".into(),
                ));
            }
        };
        Ok(Tool {
            definition: self.definition,
            implementation: ToolImplementation::Executable(Executable {
                target,
                resolve: self.resolve,
                approval: self.approval,
            }),
        })
    }
}

impl Executable {
    pub(crate) fn validate_executor(
        &self,
        executor: &Executor,
        profile: &str,
    ) -> Result<(), ExecutorError> {
        match &self.target {
            Target::Local(_) => executor.executable(profile).map(|_| ()),
            Target::Shared(_) => executor.shared_broker().map(|_| ()),
        }
    }

    pub(crate) async fn check_readiness(
        &self,
        executor: &Executor,
        profile: &str,
        requirements: &[ExecutionRequirement],
    ) -> Result<(), ExecutorError> {
        if let Target::Shared(worker) = &self.target {
            executor
                .shared_broker()?
                .check_worker(worker, profile, requirements)
                .await?;
        } else {
            executor.check_local_requirements(profile, requirements)?;
        }
        Ok(())
    }

    pub(crate) fn prepare(
        &self,
        executor: &Executor,
        profile: String,
        requirements: &[ExecutionRequirement],
        name: &str,
        arguments: Value,
    ) -> Result<(ApprovalRule, PreparedExecution), ProviderError> {
        if arguments.to_string().len() > 32 * 1024 {
            return Err(ProviderError::Executor(ExecutorError::Input(
                "tool arguments exceed 32 KiB".into(),
            )));
        }
        let (encoded, resolve) = (self.resolve)(name, arguments)?;
        if encoded.len() > 32 * 1024 {
            return Err(ProviderError::Executor(ExecutorError::Input(
                "validated tool arguments exceed 32 KiB".into(),
            )));
        }
        let path = match &self.target {
            Target::Local(path) => Arc::from(path.as_path()),
            Target::Shared(worker) => {
                if encoded.len() > super::MAX_WORKER_ARGUMENTS {
                    return Err(ProviderError::Executor(ExecutorError::Input(
                        "shared worker arguments exceed 8 KiB".into(),
                    )));
                }
                let broker = executor
                    .shared_broker()
                    .map_err(ProviderError::Executor)?
                    .clone();
                let worker = worker.clone();
                let requirements = requirements.to_vec();
                let approval = self.approval;
                return Ok((
                    approval,
                    Box::pin(async move {
                        let preview = (approval != ApprovalRule::NoReview).then(|| {
                            json!({
                                "worker": worker, "profile": profile, "arguments": encoded
                            })
                            .to_string()
                        });
                        let invocation: ToolInvocation = Box::pin(async move {
                            broker
                                .run_worker(worker, profile, encoded, requirements)
                                .await
                                .map_err(ProviderError::Executor)
                        });
                        Ok((preview, invocation))
                    }),
                ));
            }
        };
        let executor = executor
            .executable(&profile)
            .map_err(ProviderError::Executor)?
            .clone();
        let isolate_descriptors = requirements.contains(&ExecutionRequirement::NoNetwork);
        let downloads: Vec<_> = executor
            .get_profile(&profile)
            .map_err(ProviderError::Executor)?
            .https_inputs
            .iter()
            .filter(|(_, (_, permission))| *permission != Permission::Deny)
            .map(|(slot, (url, permission))| (slot.clone(), url.clone(), *permission))
            .collect();
        let approval = if downloads
            .iter()
            .any(|(_, _, permission)| *permission == Permission::Ask)
        {
            ApprovalRule::AskEveryTime
        } else {
            self.approval
        };
        let preparation: PreparedExecution = Box::pin(async move {
            let inputs = resolve.await.map_err(ProviderError::Executor)?;
            let remaining = validate_inputs(&executor, &profile, &inputs, downloads.len())
                .map_err(ProviderError::Executor)?;
            let preview = (approval != ApprovalRule::NoReview).then(|| {
                let resources: Vec<_> = inputs.iter().map(|input| {
                    json!({"slot": input.slot, "label": input.label, "size": input.bytes.len()})
                }).collect();
                let requests: Vec<_> = downloads
                    .iter()
                    .map(|(slot, url, _)| json!({"slot": slot, "method": "GET", "url": url}))
                    .collect();
                let mut preview =
                    json!({"profile": profile, "inputs": resources, "arguments": encoded});
                if !requests.is_empty() {
                    preview["downloads"] = json!(requests);
                }
                preview.to_string()
            });
            let run: ToolInvocation = Box::pin(async move {
                let inputs = bind_downloads(inputs, downloads, remaining)
                    .await
                    .map_err(ProviderError::Executor)?;
                executor
                    .worker(&profile, path, encoded, inputs, isolate_descriptors)
                    .await
                    .map_err(ProviderError::Executor)
            });
            Ok((preview, run))
        });
        Ok((approval, preparation))
    }
}

fn validate_inputs(
    executor: &super::BundledExecutor,
    profile: &str,
    inputs: &[BoundInput],
    download_count: usize,
) -> Result<usize, ExecutorError> {
    let profile = executor.get_profile(profile)?;
    if inputs.len() + download_count > 16 {
        return Err(ExecutorError::Input(
            "at most 16 inputs can be bound".into(),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut remaining = 16_usize * 1024 * 1024;
    for input in inputs {
        if !profile.inputs.contains(&input.slot) || !seen.insert(&input.slot) {
            return Err(ExecutorError::Input(format!(
                "unauthorized or duplicate input slot `{}`",
                input.slot
            )));
        }
        if input.label.trim().is_empty() || input.label.len() > 256 {
            return Err(ExecutorError::Input(
                "input label must be nonblank and at most 256 bytes".into(),
            ));
        }
        remaining = remaining
            .checked_sub(input.bytes.len())
            .ok_or_else(|| ExecutorError::Input("input snapshots exceed 16 MiB in total".into()))?;
    }
    Ok(remaining)
}

async fn bind_downloads(
    inputs: Vec<BoundInput>,
    downloads: Vec<(String, String, Permission)>,
    remaining: usize,
) -> Result<Vec<BoundInput>, ExecutorError> {
    #[cfg(target_os = "linux")]
    {
        tokio::time::timeout(std::time::Duration::from_secs(30), async move {
            let mut inputs = inputs;
            let mut remaining = remaining;
            for (slot, url, _) in downloads {
                let mut bytes = Vec::new();
                remaining -= super::checkout::fetch(&url, remaining, &mut bytes).await?;
                inputs.push(BoundInput::new(slot, "Configured HTTPS download", bytes));
            }
            Ok(inputs)
        })
        .await
        .map_err(|_| ExecutorError::Timeout)?
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (inputs, downloads, remaining);
        Err(ExecutorError::UnsupportedSandbox)
    }
}
