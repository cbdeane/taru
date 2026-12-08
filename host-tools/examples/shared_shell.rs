//! Offline client for the shared workspace service.
use futures_util::stream;
use serde_json::json;
use taru::error::ProviderError;
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::{
    Agent, AgentRuntime, ExecutableTool, ExecutionRequirement, Executor, LinuxExecutor,
    ToolDiscovery,
};

struct Call(serde_json::Value);

impl Provider for Call {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let event = match request.messages.last() {
            Some(ConversationItem::Message(_)) => ModelEvent::ToolCall(ModelToolCall {
                name: request.tools[0].name.clone(),
                call_id: "shell".into(),
                arguments: self.0.clone(),
            }),
            Some(ConversationItem::ToolResult { output, .. }) => {
                ModelEvent::TextDelta(output.to_string())
            }
            _ => unreachable!("offline shell fixture"),
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [socket, flag] if flag == "--inspect" => {
            let executor = Executor::from(LinuxExecutor::connect_shared(socket).await?);
            println!(
                "{}",
                serde_json::to_string(&executor.inspect_profile("workspace").await?)?
            );
            return Ok(());
        }
        [socket, flag, worker, profile] if flag == "--inspect-worker" => {
            let executor = Executor::from(LinuxExecutor::connect_shared(socket).await?);
            println!(
                "{}",
                serde_json::to_string(&executor.inspect_worker(worker, profile).await?)?
            );
            return Ok(());
        }
        _ => (),
    }
    let offline = std::env::var_os("TARU_EXAMPLE_REQUIRE_OFFLINE").is_some();
    let approval = std::env::var("TARU_EXAMPLE_REQUIRE_READ_APPROVAL").ok();
    let (socket, agent) = match args.as_slice() {
        [socket, flag, worker, profile] if flag == "--worker" => (
            socket,
            Agent::builder().provider(Call(json!({}))).model("offline")
                .tool(
                    ExecutableTool::shared::<NoArguments>("worker", "Run the installed example worker", worker).into_tool()?,
                    if offline {
                        ToolDiscovery::Eager.confined(profile).require(ExecutionRequirement::NoNetwork)
                    } else {
                        ToolDiscovery::Eager.confined(profile)
                    },
                ).build()?,
        ),
        [socket, command] | [socket, command, _] => {
            let mut arguments = json!({"command": command});
            if let Some(resource) = args.get(2) {
                arguments["read_resource"] = json!(resource);
            }
            let requirements = offline.then_some(ExecutionRequirement::NoNetwork).into_iter()
                .chain(approval.map(ExecutionRequirement::HostReadApproval));
            (socket, Agent::builder().provider(Call(arguments)).model("offline")
                .shell_with_requirements("workspace", requirements).build()?)
        }
        _ => return Err("usage: shared_shell SOCKET COMMAND [READ_RESOURCE] | shared_shell SOCKET --worker ID PROFILE | shared_shell SOCKET --inspect | shared_shell SOCKET --inspect-worker ID PROFILE".into()),
    };
    let runtime = AgentRuntime::new().with_executor(LinuxExecutor::connect_shared(socket).await?);
    println!(
        "{}",
        runtime
            .run(&agent, "Run the configured offline example.")
            .await?
            .text()
    );
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct NoArguments {}
