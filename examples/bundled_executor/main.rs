//! Offline demo. See §6.6 of the engineering spec for packaging instructions.

use std::path::PathBuf;

use futures_util::stream;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use taru::error::ProviderError;
use taru::executor::ExecutorError;
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::{
    Agent, AgentRuntime, BoundInput, BundledExecutor, ExecutableTool, SandboxProfile,
    ToolDiscovery::Eager,
};

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Invoice {
    document_id: String,
}

struct DemoProvider;

impl Provider for DemoProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let event = match request.messages.last().unwrap() {
            ConversationItem::Message(_) => ModelEvent::ToolCall(ModelToolCall {
                name: "taru_shell".into(),
                call_id: "list".into(),
                arguments: json!({"command": "ls"}),
            }),
            ConversationItem::ToolResult { call_id, output } if call_id == "list" => {
                assert_eq!(output["exit_code"], 0, "{output}");
                println!("Workspace: {}", output["stdout"].as_str().unwrap().trim());
                ModelEvent::ToolCall(ModelToolCall {
                    name: "read_invoice".into(),
                    call_id: "invoice".into(),
                    arguments: json!({"document_id": "invoice-1"}),
                })
            }
            ConversationItem::ToolResult { output, .. } => {
                assert_eq!(output["exit_code"], 0, "{output}");
                ModelEvent::TextDelta(output["stdout"].as_str().unwrap().trim().to_owned())
            }
            _ => unreachable!(),
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [workspace, worker] = args.as_slice() else {
        return Err("usage: bundled_executor WORKSPACE STATIC_INVOICE_WORKER".into());
    };
    let tool = ExecutableTool::new(
        "read_invoice",
        "Read one invoice by document ID.",
        worker,
        |input: Invoice| async move {
            if input.document_id != "invoice-1" {
                return Err(ExecutorError::Input("invoice unavailable".into()));
            }
            Ok(vec![BoundInput::new(
                "invoice",
                "Invoice 1",
                b"Total: 42.00\n".to_vec(),
            )])
        },
    )
    .into_tool()?;
    let profile = SandboxProfile::new()
        .read_only_inputs(["invoice"])
        .build()?;
    let executor = BundledExecutor::workspace(workspace)?.profile("invoice-reader", profile)?;
    let agent = Agent::builder()
        .provider(DemoProvider)
        .model("offline-demo")
        .shell("workspace")
        .tool(tool, Eager.confined("invoice-reader"))
        .build()?;
    let response = AgentRuntime::new()
        .with_executor(executor)
        .run(&agent, "Show the workspace and read invoice 1.")
        .await?;
    println!("{}", response.text());
    Ok(())
}
