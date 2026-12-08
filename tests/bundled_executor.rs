#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::stream;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use taru::ToolDiscovery::{Eager, Lazy};
use taru::error::{AgentBuildError, ProviderError};
use taru::executor::ExecutorError;
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::{
    Agent, AgentRuntime, ApprovalDecision, BoundInput, BundledExecutor, ExecutableTool,
    ExecutionRequirement, Permission, SandboxProfile, Tool, ToolCatalog, ToolSet,
};

struct Fixture {
    _root: tempfile::TempDir,
    workspace: PathBuf,
    bundle: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let bundle = root.path().join("libexec");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&bundle).unwrap();
        Self {
            _root: root,
            workspace,
            bundle,
        }
    }

    fn install(&self, name: &str, file: impl AsRef<Path>) {
        fs::copy(file, self.bundle.join(name)).unwrap();
    }

    fn executor(&self) -> BundledExecutor {
        BundledExecutor::workspace_with_bundle(&self.workspace, &self.bundle).unwrap()
    }

    fn install_linux_helpers(&self) {
        self.install("bwrap", required_path("TARU_TEST_BWRAP"));
        self.install("busybox", required_path("TARU_TEST_BUSYBOX"));
    }
}

fn required_path(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")))
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Invoice {
    document_id: String,
}

fn worker(path: impl AsRef<Path>) -> Tool {
    ExecutableTool::new(
        "invoice",
        "Read the approved invoice",
        path,
        |input: Invoice| async move {
            if input.document_id != "invoice-1" {
                return Err(ExecutorError::Input("invoice unavailable".into()));
            }
            Ok(vec![BoundInput::new(
                "invoice",
                "First invoice",
                b"Total: 42.00\n".to_vec(),
            )])
        },
    )
    .require_approval()
    .into_tool()
    .unwrap()
}

#[taru::tool(description = "Return a count")]
async fn native() -> Result<u8, &'static str> {
    Ok(1)
}

fn set(tool: Tool) -> ToolSet {
    ToolSet::builder()
        .name("invoices")
        .description("Invoice tools")
        .tool(tool)
        .build()
        .unwrap()
}

fn catalog(tool: Tool) -> ToolCatalog {
    ToolCatalog::builder()
        .name("docs")
        .description("Document tools")
        .tool_set(set(tool))
        .build()
        .unwrap()
}

struct Scripted {
    path: Option<&'static str>,
    args: Value,
}

impl Provider for Scripted {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let event = match request.messages.last().unwrap() {
            ConversationItem::Message(_) if self.path.is_some() => {
                assert_eq!(request.tools.len(), 1);
                assert_eq!(request.tools[0].name, "taru_discover_tools");
                call(
                    "discover",
                    &request.tools[0].name,
                    json!({"action": "select", "path": self.path}),
                )
            }
            ConversationItem::Message(_) => {
                call("invoke", &request.tools[0].name, self.args.clone())
            }
            ConversationItem::ToolResult { call_id, .. } if call_id == "discover" => {
                let tool = request
                    .tools
                    .iter()
                    .find(|tool| tool.name != "taru_discover_tools")
                    .unwrap();
                call("invoke", &tool.name, self.args.clone())
            }
            ConversationItem::ToolResult { output, .. } => {
                ModelEvent::TextDelta(output.to_string())
            }
            _ => panic!("unexpected conversation"),
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ModelEvent {
    ModelEvent::ToolCall(ModelToolCall {
        call_id: id.into(),
        name: name.into(),
        arguments,
    })
}

struct CheckoutScript;

impl Provider for CheckoutScript {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let event = match request.messages.last().unwrap() {
            ConversationItem::Message(_) => call(
                "edit",
                "taru_shell",
                json!({
                    "command": "cat note.txt; printf edited > draft; /bin/busybox mv draft note.txt; test ! -e .git"
                }),
            ),
            ConversationItem::ToolResult {
                call_id, output, ..
            } if call_id == "edit" => {
                assert_eq!(output["exit_code"], 0);
                assert_eq!(output["stdout"], "original");
                call("read", "taru_shell", json!({"command": "cat note.txt"}))
            }
            ConversationItem::ToolResult {
                call_id, output, ..
            } if call_id == "read" => {
                assert_eq!(output["stdout"], "edited");
                call("publish", "taru_publish_file", json!({"name": "note.txt"}))
            }
            ConversationItem::ToolResult { output, .. } => {
                ModelEvent::TextDelta(output.to_string())
            }
            _ => panic!("unexpected conversation"),
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

struct ApplyScript;

impl Provider for ApplyScript {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let event = match request.messages.last().unwrap() {
            ConversationItem::Message(_) => call(
                "edit",
                "taru_shell",
                json!({
                    "command": "/bin/busybox mv src/old src/new && printf added > src/added && printf live > /directories/live/result"
                }),
            ),
            ConversationItem::ToolResult {
                call_id, output, ..
            } if call_id == "edit" => {
                assert_eq!(output["exit_code"], 0, "{output}");
                call("apply", "taru_apply_changes", json!({"name": "src"}))
            }
            ConversationItem::ToolResult { output, .. } => {
                ModelEvent::TextDelta(output.to_string())
            }
            _ => panic!("unexpected conversation"),
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

#[tokio::test]
#[ignore = "requires TARU_TEST_BWRAP and TARU_TEST_BUSYBOX"]
async fn scoped_apply_can_replace_multiple_files_and_live_writes_are_separate() {
    let fixture = Fixture::new();
    fixture.install_linux_helpers();
    let source = fixture.workspace.join("src");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("old"), "keep contents").unwrap();
    let live = fixture.workspace.with_file_name("live");
    fs::create_dir(&live).unwrap();
    let profile = SandboxProfile::new()
        .private_checkout(&fixture.workspace)
        .write_directory(&live)
        .apply_changes("src", Permission::Ask)
        .build()
        .unwrap();
    let executor = BundledExecutor::from_bundle(&fixture.bundle)
        .unwrap()
        .profile("workspace", profile)
        .unwrap();
    let agent = Agent::builder()
        .provider(ApplyScript)
        .model("fake")
        .shell("workspace")
        .build()
        .unwrap();
    let checked = source.clone();
    let runtime = AgentRuntime::new()
        .with_executor(executor)
        .with_approval_handler(Duration::from_secs(1), move |request| {
            assert_eq!(
                fs::read_to_string(checked.join("old")).unwrap(),
                "keep contents"
            );
            assert!(!checked.join("new").exists());
            let preview = request.preview.unwrap();
            for name in ["old", "new", "added", "keep contents"] {
                assert!(preview.contains(name), "{preview}");
            }
            async { ApprovalDecision::Approve }
        });
    assert!(
        runtime
            .run(&agent, "edit")
            .await
            .unwrap()
            .text()
            .contains("applied")
    );
    assert!(!source.join("old").exists());
    assert_eq!(
        fs::read_to_string(source.join("new")).unwrap(),
        "keep contents"
    );
    assert_eq!(fs::read_to_string(source.join("added")).unwrap(), "added");
    assert_eq!(fs::read_to_string(live.join("result")).unwrap(), "live");
}

#[tokio::test]
#[ignore = "requires TARU_TEST_BWRAP and TARU_TEST_BUSYBOX"]
async fn isolated_checkout_persists_for_the_run_and_publishes_only_after_review() {
    let fixture = Fixture::new();
    fixture.install_linux_helpers();
    let source = fixture.workspace.join("note.txt");
    fs::write(&source, "original").unwrap();
    fs::create_dir(fixture.workspace.join(".git")).unwrap();
    let profile = SandboxProfile::new()
        .isolated_checkout(&fixture.workspace)
        .publish_file("note.txt", Permission::Ask)
        .build()
        .unwrap();
    let executor = BundledExecutor::from_bundle(&fixture.bundle)
        .unwrap()
        .profile("workspace", profile)
        .unwrap();
    let agent = Agent::builder()
        .model("fake")
        .provider(CheckoutScript)
        .shell("workspace")
        .build()
        .unwrap();

    let for_review = source.clone();
    let denied = AgentRuntime::new()
        .with_executor(executor.clone())
        .with_approval_handler(Duration::from_secs(1), move |request| {
            assert_eq!(fs::read_to_string(&for_review).unwrap(), "original");
            let preview = request.preview.unwrap();
            assert!(preview.contains("original") && preview.contains("edited"));
            async { ApprovalDecision::Deny }
        });
    assert!(denied.run(&agent, "edit").await.is_err());
    assert_eq!(fs::read_to_string(&source).unwrap(), "original");

    let destination = source.clone();
    let conflicted = AgentRuntime::new()
        .with_executor(executor.clone())
        .with_approval_handler(Duration::from_secs(1), move |_| {
            fs::write(&destination, "external update").unwrap();
            async { ApprovalDecision::Approve }
        });
    assert!(matches!(conflicted.run(&agent, "edit").await,
        Err(ProviderError::Executor(ExecutorError::Rejected(reason))) if reason.contains("publication conflict")));
    assert_eq!(fs::read_to_string(&source).unwrap(), "external update");

    fs::write(&source, "original").unwrap();
    let approved = AgentRuntime::new()
        .with_executor(executor)
        .with_approval_handler(Duration::from_secs(1), |_| async {
            ApprovalDecision::Approve
        });
    assert!(
        approved
            .run(&agent, "edit")
            .await
            .unwrap()
            .text()
            .contains("published")
    );
    assert_eq!(fs::read_to_string(&source).unwrap(), "edited");
}

#[tokio::test]
#[ignore = "requires Linux sandbox helpers, TARU_TEST_WORKER and public HTTPS"]
async fn two_profiles_can_stage_distinct_network_inputs_without_shell_egress() {
    let fixture = Fixture::new();
    fixture.install_linux_helpers();
    let artifact = "https://registry.npmjs.org/is-number/-/is-number-7.0.0.tgz";
    let metadata = "https://registry.npmjs.org/is-number/7.0.0";
    let shell = SandboxProfile::new()
        .isolated_checkout(&fixture.workspace)
        .https_download("package.tgz", artifact, Permission::Allow)
        .build()
        .unwrap();
    let worker_profile = SandboxProfile::new()
        .https_input("invoice", metadata, Permission::Ask)
        .https_input("other", "https://localhost:1/denied", Permission::Deny)
        .build()
        .unwrap();
    let executor = BundledExecutor::from_bundle(&fixture.bundle)
        .unwrap()
        .profile("workspace", shell)
        .unwrap()
        .profile("worker", worker_profile)
        .unwrap();

    struct DownloadScript;
    impl Provider for DownloadScript {
        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
            let event = match request.messages.last().unwrap() {
                ConversationItem::Message(_) => {
                    call("download", "taru_download", json!({"name": "package.tgz"}))
                }
                ConversationItem::ToolResult {
                    call_id, output, ..
                } if call_id == "download" => {
                    assert_eq!(output["path"], "/workspace/package.tgz");
                    call(
                        "check",
                        "taru_shell",
                        json!({
                            "command": "/bin/busybox tar -tzf package.tgz && /bin/busybox nc -w 1 127.0.0.1 443 2>&1 | grep 'Operation not permitted'"
                        }),
                    )
                }
                ConversationItem::ToolResult { output, .. } => {
                    assert_eq!(output["exit_code"], 0);
                    ModelEvent::TextDelta(output["stdout"].as_str().unwrap().into())
                }
                _ => panic!("unexpected conversation"),
            };
            Ok(Box::pin(stream::iter([
                Ok(event),
                Ok(ModelEvent::Completed),
            ])))
        }
    }

    let shell_agent = Agent::builder()
        .model("fake")
        .provider(DownloadScript)
        .shell_with_requirements("workspace", [ExecutionRequirement::NoNetwork])
        .build()
        .unwrap();
    let shell_runtime = AgentRuntime::new().with_executor(executor.clone());
    assert!(
        shell_runtime
            .run(&shell_agent, "download")
            .await
            .unwrap()
            .text()
            .contains("package/package.json")
    );
    assert!(!fixture.workspace.join("package.tgz").exists());

    let worker = ExecutableTool::new(
        "worker",
        "Read metadata",
        required_path("TARU_TEST_WORKER"),
        |_: Invoice| async { Ok(Vec::new()) },
    )
    .into_tool()
    .unwrap();
    let worker_agent = Agent::builder()
        .model("fake")
        .provider(Scripted {
            path: None,
            args: json!({"document_id": "unused"}),
        })
        .tool(
            worker,
            Eager
                .confined("worker")
                .require(ExecutionRequirement::NoNetwork),
        )
        .build()
        .unwrap();
    let runtime = AgentRuntime::new()
        .with_executor(executor)
        .with_approval_handler(Duration::from_secs(1), move |request| {
            assert!(request.preview.unwrap().contains(metadata));
            async { ApprovalDecision::Approve }
        });
    let result = runtime.run(&worker_agent, "read").await.unwrap();
    let output: Value = serde_json::from_str(result.text()).unwrap();
    assert_eq!(output["exit_code"], 0);
    let package: Value = serde_json::from_str(output["stdout"].as_str().unwrap()).unwrap();
    assert_eq!(package["name"], "is-number");
}

#[tokio::test]
async fn validates_bundle_and_all_registered_profiles_before_inference() {
    let fixture = Fixture::new();
    assert!(matches!(
        BundledExecutor::workspace_with_bundle(&fixture.workspace, &fixture.bundle),
        Err(ExecutorError::Helper { path, .. }) if path.ends_with("bwrap")
    ));
    let current = std::env::current_exe().unwrap();
    fixture.install("bwrap", &current);
    fixture.install("busybox", &current);
    let builder = || {
        Agent::builder().model("fake").provider(Scripted {
            path: None,
            args: Value::Null,
        })
    };

    assert!(matches!(
        builder().tool_catalog(catalog(native::tool()), Lazy.confined("invoices")).build(),
        Err(AgentBuildError::NativeToolCannotBeConfined(path)) if path == "docs.invoices.native"
    ));
    assert!(matches!(
        builder().tool(worker(&current), Eager).build(),
        Err(AgentBuildError::ExecutableToolRequiresProfile(name)) if name == "invoice"
    ));
    let agent = builder()
        .tool_set(set(worker(current)), Lazy.confined("missing"))
        .build()
        .unwrap();
    assert!(matches!(
        AgentRuntime::new().run(&agent, "check").await,
        Err(ProviderError::MissingExecutor)
    ));
    let runtime = AgentRuntime::new().with_executor(fixture.executor());
    assert!(matches!(runtime.run(&agent, "check").await,
        Err(ProviderError::Executor(ExecutorError::UnknownProfile(name))) if name == "missing"
    ));
    let agent = builder()
        .shell_with_requirements(
            "workspace",
            [ExecutionRequirement::HostReadApproval("report".into())],
        )
        .build()
        .unwrap();
    assert!(matches!(
        runtime.run(&agent, "check").await,
        Err(ProviderError::Executor(ExecutorError::Configuration(reason)))
            if reason.contains("HostReadApproval") && reason.contains("report")
    ));
}

#[tokio::test]
async fn inspects_bundled_policy_without_launching_or_staging() {
    use taru::Executor;
    use taru::executor::{ExecutionBackend, PolicySource, WorkspaceAccess};

    let fixture = Fixture::new();
    let executable = std::env::current_exe().unwrap();
    fixture.install("bwrap", &executable);
    fixture.install("busybox", &executable);
    let profile = SandboxProfile::new()
        .private_checkout(&fixture.workspace)
        .scratch_bytes(8192)
        .output_limit(2048)
        .https_download(
            "package",
            "https://example.invalid/package",
            Permission::Ask,
        )
        .build()
        .unwrap();
    let executor = Executor::from(fixture.executor().profile("checkout", profile).unwrap());
    let policy = executor.inspect_profile("checkout").await.unwrap();
    assert_eq!(policy.backend, ExecutionBackend::Bundled);
    assert_eq!(policy.workspace, WorkspaceAccess::PrivateCheckout);
    assert!(policy.network.is_empty());
    assert!(policy.https_staging);
    assert!(policy.protected_reads.is_none());
    assert_eq!(policy.limits.wall_time.source, PolicySource::Backend);
    assert_eq!(
        policy.limits.output_bytes_per_stream.source,
        PolicySource::Application
    );
    assert_eq!(policy.limits.output_bytes_per_stream.value, 2048);
    assert_eq!(policy.limits.scratch_bytes.unwrap().value, 8192);
    assert!(
        !serde_json::to_string(&policy)
            .unwrap()
            .contains("example.invalid")
    );
    assert!(matches!(
        executor.inspect_profile("unknown").await,
        Err(ExecutorError::UnknownProfile(name)) if name == "unknown"
    ));
}

#[tokio::test]
async fn sandbox_startup_failure_is_not_a_command_exit() {
    let fixture = Fixture::new();
    let bwrap = fixture.bundle.join("bwrap");
    fs::write(
        &bwrap,
        "#!/bin/sh\nprintf 'namespace blocked\\n' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&bwrap, fs::Permissions::from_mode(0o700)).unwrap();
    fixture.install("busybox", std::env::current_exe().unwrap());
    let agent = Agent::builder()
        .model("fake")
        .provider(Scripted {
            path: None,
            args: json!({"command": "printf 'must not run'"}),
        })
        .shell("workspace")
        .build()
        .unwrap();
    let runtime = AgentRuntime::new().with_executor(fixture.executor());
    assert!(matches!(runtime.run(&agent, "check").await,
        Err(ProviderError::Executor(ExecutorError::Isolation(detail))) if detail == "namespace blocked"
    ));
}

#[tokio::test]
#[ignore = "requires TARU_TEST_BWRAP, TARU_TEST_BUSYBOX and TARU_TEST_WORKER"]
async fn executable_access_and_approval_are_identical_across_registrations() {
    let fixture = Fixture::new();
    fixture.install_linux_helpers();
    fs::write(
        fixture.workspace.join("other"),
        "not part of the invoice profile",
    )
    .unwrap();
    let executable = required_path("TARU_TEST_WORKER");
    let profile = SandboxProfile::new()
        .read_only_inputs(["invoice"])
        .build()
        .unwrap();
    let executor = fixture
        .executor()
        .profile("invoice-reader", profile)
        .unwrap();
    let reviews = Arc::new(AtomicUsize::new(0));
    let runtime = AgentRuntime::new()
        .with_executor(executor.clone())
        .with_approval_handler(Duration::from_secs(2), {
            let reviews = Arc::clone(&reviews);
            move |request| {
                let reviews = reviews.clone();
                async move {
                    let preview: Value =
                        serde_json::from_str(request.preview.as_deref().unwrap()).unwrap();
                    assert_eq!(preview["profile"], "invoice-reader");
                    assert_eq!(preview["inputs"][0]["label"], "First invoice");
                    reviews.fetch_add(1, Ordering::SeqCst);
                    ApprovalDecision::Approve
                }
            }
        });
    for path in [
        None,
        Some("invoices.invoice"),
        Some("docs.invoices.invoice"),
    ] {
        let tool = worker(&executable);
        let builder = Agent::builder().model("fake").provider(Scripted {
            path,
            args: json!({"document_id": "invoice-1"}),
        });
        let agent = match path {
            None => builder.tool(tool, Eager.confined("invoice-reader")),
            Some("invoices.invoice") => {
                builder.tool_set(set(tool), Lazy.confined("invoice-reader"))
            }
            Some(_) => builder.tool_catalog(catalog(tool), Lazy.confined("invoice-reader")),
        }
        .build()
        .unwrap();
        let result = runtime.run(&agent, "read the invoice").await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(result.text()).unwrap(),
            json!({
                "stdout": "Total: 42.00\n", "stderr": "", "exit_code": 0,
            })
        );
    }
    assert_eq!(reviews.load(Ordering::SeqCst), 3);
    let denied = AgentRuntime::new()
        .with_executor(executor)
        .with_approval_handler(Duration::from_secs(2), |_| async { ApprovalDecision::Deny });
    for (id, authorized) in [("invoice-1", true), ("invoice-2", false)] {
        let agent = Agent::builder()
            .model("fake")
            .provider(Scripted {
                path: None,
                args: json!({"document_id": id}),
            })
            .tool(worker(&executable), Eager.confined("invoice-reader"))
            .build()
            .unwrap();
        let result = denied.run(&agent, "read the invoice").await;
        if authorized {
            assert!(matches!(result, Err(ProviderError::ApprovalDenied(_))));
        } else {
            assert!(matches!(
                result,
                Err(ProviderError::Executor(ExecutorError::Input(_)))
            ));
        }
    }
}

#[tokio::test]
#[ignore = "requires TARU_TEST_BWRAP and TARU_TEST_BUSYBOX"]
async fn local_executor_enforces_deadline_output_and_busy_limit_and_cleans_up_children() {
    let fixture = Fixture::new();
    fixture.install_linux_helpers();
    let profile = SandboxProfile::new()
        .timeout(Duration::from_millis(150))
        .output_limit(128)
        .build()
        .unwrap();
    let executor = fixture.executor().profile("short", profile).unwrap();
    let deadline = SandboxProfile::new()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let executor = executor.profile("deadline", deadline).unwrap();
    let runtime = AgentRuntime::new().with_executor(executor);
    let shell = |profile, command| {
        Agent::builder()
            .model("fake")
            .provider(Scripted {
                path: None,
                args: json!({"command": command}),
            })
            .shell(profile)
            .build()
            .unwrap()
    };
    assert!(matches!(
        runtime
            .run(&shell("short", "head -c 129 /bin/busybox"), "check")
            .await,
        Err(ProviderError::Executor(ExecutorError::OutputLimit))
    ));
    let timed_marker = uuid::Uuid::new_v4().to_string();
    let timed_command = format!("sh -c '/bin/busybox sleep 60 & wait' {timed_marker} & wait");
    let agent = shell("deadline", timed_command.as_str());
    let timed = runtime.start(&agent, "check deadline").await.unwrap();
    wait_for_child(&timed_marker, true).await;
    assert!(matches!(
        timed.result().await,
        Err(ProviderError::Executor(ExecutorError::Timeout))
    ));
    wait_for_child(&timed_marker, false).await;
    let marker = uuid::Uuid::new_v4().to_string();
    let command = format!("sh -c 'while :; do /bin/busybox sleep 1; done' {marker} & wait");
    let agent = shell("workspace", command.as_str());
    let handle = runtime.start(&agent, "start a child").await.unwrap();
    wait_for_child(&marker, true).await;
    assert!(matches!(
        runtime.run(&shell("workspace", "echo idle"), "check").await,
        Err(ProviderError::Executor(ExecutorError::Busy))
    ));
    runtime.cancel(handle.id());
    assert!(matches!(
        handle.result().await,
        Err(ProviderError::RunCancelled)
    ));
    wait_for_child(&marker, false).await;
}

async fn wait_for_child(marker: &str, present: bool) {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let found = fs::read_dir("/proc").unwrap().flatten().any(|entry| {
                fs::read(entry.path().join("cmdline")).is_ok_and(|bytes| {
                    bytes
                        .split(|byte| *byte == 0)
                        .any(|arg| arg == marker.as_bytes())
                })
            });
            if found == present {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("child {marker}: expected present={present}"));
}
