use futures_util::stream;
use serde_json::json;
use taru::error::{AgentBuildError, ProviderError};
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::{Agent, AgentRuntime};

struct ShellProvider;

impl Provider for ShellProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let tool = &request.tools[0];
        assert_eq!(tool.name, "taru_shell");
        let event = match request.messages.last().unwrap() {
            ConversationItem::Message(input) => ModelEvent::ToolCall(ModelToolCall {
                name: tool.name.clone(),
                call_id: "shell".into(),
                arguments: json!({"command": input.content}),
            }),
            ConversationItem::ToolResult { output, .. } => {
                ModelEvent::TextDelta(output.to_string())
            }
            _ => panic!("unexpected conversation item"),
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

#[tokio::test]
async fn shell_requires_valid_profile_and_executor() {
    let builder = || Agent::builder().model("fake").provider(ShellProvider);
    assert!(matches!(
        builder().shell("../host").build(),
        Err(AgentBuildError::InvalidShellProfile)
    ));
    let agent = builder().shell("workspace").build().unwrap();
    assert!(matches!(
        AgentRuntime::new().run(&agent, "echo test").await,
        Err(ProviderError::MissingExecutor)
    ));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires Bubblewrap, static BusyBox, and Linux user namespaces"]
async fn shell_executes_via_the_confined_workspace_broker() {
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;
    use std::time::Duration;
    use taru::LinuxExecutor;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let root = Fixture(std::env::temp_dir().join(format!("taru-shell-{}", uuid::Uuid::new_v4())));
    DirBuilder::new().mode(0o700).create(&root.0).unwrap();
    let workspace = root.0.join("workspace");
    let private = root.0.join("private.txt");
    let socket = root.0.join("executor.sock");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("input"), "approved input\n").unwrap();
    fs::write(&private, "host-only\n").unwrap();
    let executable = |name| PathBuf::from(std::env::var_os(name).unwrap());
    let broker = tokio::spawn(taru::executor::serve_workspace(
        socket.clone(),
        executable("TARU_TEST_BWRAP"),
        executable("TARU_TEST_BUSYBOX"),
        workspace.clone(),
    ));
    let executor = tokio::time::timeout(Duration::from_secs(2), async {
        while !socket.exists() {
            assert!(!broker.is_finished());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        LinuxExecutor::connect(&socket).await.unwrap()
    })
    .await
    .unwrap();

    let runtime = AgentRuntime::new().with_executor(executor);
    let builder = || Agent::builder().model("fake").provider(ShellProvider);
    let agent = builder().shell("workspace").build().unwrap();
    let command = format!(
        "if cat '{}'; then exit 8; fi; \
         if (echo denied > input); then exit 9; fi; \
         if /bin/busybox nc -z -w 1 127.0.0.1 1; then exit 10; fi; \
         cat input >/scratch/result && cat /scratch/result",
        private.display()
    );
    let reply = runtime.run(&agent, &command).await.unwrap();
    let output: serde_json::Value = serde_json::from_str(reply.text()).unwrap();
    assert_eq!(output["exit_code"], 0, "{output}");
    assert_eq!(output["stdout"], "approved input\n");
    assert!(
        output["stderr"]
            .as_str()
            .unwrap()
            .contains("Operation not permitted"),
        "{output}"
    );
    assert_eq!(
        fs::read_to_string(workspace.join("input")).unwrap(),
        "approved input\n"
    );
    assert!(matches!(
        runtime.run(&agent, "/bin/busybox head -c 33000 /bin/busybox").await,
        Err(ProviderError::Executor(taru::executor::ExecutorError::Rejected(reason)))
            if reason.contains("output limit")
    ));
    let unknown = builder().shell("unknown").build().unwrap();
    assert!(matches!(
        runtime.run(&unknown, "echo denied").await,
        Err(ProviderError::Executor(
            taru::executor::ExecutorError::Rejected(_)
        ))
    ));
    broker.abort();
}
