use futures_util::stream;
use serde_json::json;

use super::*;
use crate::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use crate::{Agent, AgentRuntime, tool};

#[tool(description = "Add two integers")]
async fn add(a: i64, b: i64) -> Result<i64, &'static str> {
    a.checked_add(b).ok_or("integer overflow")
}

#[tool(description = "Return an integer unchanged")]
async fn echo(value: i64) -> Result<i64, &'static str> {
    Ok(value)
}

fn set(name: &str) -> ToolSet {
    ToolSet::builder()
        .name(name)
        .description("Integer arithmetic")
        .tool(add::tool())
        .build()
        .unwrap()
}

struct DiscoveringProvider;

impl Provider for DiscoveringProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let names: Vec<_> = request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        let result = |call_id: &str| {
            let Some(ConversationItem::ToolResult {
                call_id: actual,
                output,
            }) = request.messages.last()
            else {
                panic!("expected result for {call_id}");
            };
            assert_eq!(actual, call_id);
            output
        };
        let event = match request.messages.len() {
            1 => {
                assert_eq!(names.len(), 2);
                assert!(request.tools[0].description.starts_with("public_math.add:"));
                assert_eq!(names[1], DISCOVERY_NAME);
                assert!(request.tools[1].description.contains("utilities"));
                call(
                    "browse",
                    DISCOVERY_NAME,
                    json!({"action": "list", "path": "utilities"}),
                )
            }
            3 => {
                assert_eq!(names.len(), 2);
                let listing = result("browse");
                assert_eq!(listing["entries"][0]["path"], "utilities.math");
                assert_eq!(listing["entries"].as_array().unwrap().len(), 16);
                assert_eq!(listing["next_offset"], 16);
                call(
                    "search",
                    DISCOVERY_NAME,
                    json!({"action": "search", "query": "UTILITIES.MATH.ADD"}),
                )
            }
            5 => {
                assert_eq!(names.len(), 2);
                assert_eq!(
                    result("search")["entries"],
                    json!([
                        { "path": "utilities.math.add", "description": "Add two integers", "kind": "tool" }
                    ])
                );
                call(
                    "select",
                    DISCOVERY_NAME,
                    json!({"action": "select", "path": "utilities.math.add"}),
                )
            }
            7 => {
                let selection = result("select");
                let name = selection["name"].as_str().unwrap();
                assert_eq!(selection["path"], "utilities.math.add");
                assert_eq!(names.len(), 3);
                assert!(names.contains(&name));
                assert!(!names.contains(&"echo"));
                let definition = request.tools.iter().find(|tool| tool.name == name).unwrap();
                assert_eq!(definition.parameters["required"], json!(["a", "b"]));
                call("add", name, json!({"a":19,"b":23}))
            }
            9 => {
                assert_eq!(*result("add"), json!(42));
                ModelEvent::TextDelta("42".into())
            }
            other => panic!("unexpected conversation length {other}"),
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

fn call(call_id: &str, name: &str, arguments: Value) -> ModelEvent {
    ModelEvent::ToolCall(ModelToolCall {
        call_id: call_id.into(),
        name: name.into(),
        arguments,
    })
}

#[tokio::test]
async fn catalog_discovery_exposes_only_the_selected_tool_for_one_run() {
    let mut catalog = ToolCatalog::builder()
        .name("utilities")
        .description("Internal utilities")
        .tool_set(set("math"));
    for index in 0..20 {
        catalog = catalog.tool_set(set(&format!("other_{index}")));
    }
    let agent = Agent::builder()
        .provider(DiscoveringProvider)
        .model("fake-model")
        .tool_set(set("public_math"), ToolDiscovery::Eager)
        .tool_catalog(catalog.build().unwrap(), ToolDiscovery::Lazy)
        .tool(echo::tool(), ToolDiscovery::Lazy)
        .build()
        .unwrap();
    let runtime = AgentRuntime::new();
    for _ in 0..2 {
        assert_eq!(
            runtime
                .run(&agent, "What is 19 + 23?")
                .await
                .unwrap()
                .text(),
            "42"
        );
    }
}

#[tokio::test]
async fn direct_lazy_registration_isolated_from_other_agent_registries() {
    let lazy = ToolRegistry::bind(vec![(
        ToolRegistration::Tool(echo::tool()),
        ToolDiscovery::Lazy.into(),
    )])
    .unwrap();
    let eager = ToolRegistry::bind(vec![(
        ToolRegistration::Tool(echo::tool()),
        ToolDiscovery::Eager.into(),
    )])
    .unwrap();
    let empty = ToolRegistry::bind(Vec::new()).unwrap();
    let mut run = lazy.for_run();
    assert!(matches!(
        run.prepare("echo", json!({"value":1})).await,
        Err(ProviderError::ToolNotExposed(_))
    ));
    assert!(matches!(
        empty.for_run().prepare("echo", json!({"value":1})).await,
        Err(ProviderError::UnregisteredTool(_))
    ));
    assert_eq!(eager.for_run().definitions()[0].name, "echo");

    let select = run
        .prepare(DISCOVERY_NAME, json!({"action":"select","path":"echo"}))
        .await
        .unwrap();
    assert_eq!(
        run.invoke(
            select,
            |_, _, _| async { panic!("unexpected approval") },
            || {}
        )
        .await
        .unwrap()["name"],
        "echo"
    );
    let invoke = run.prepare("echo", json!({"value":1})).await.unwrap();
    assert_eq!(
        run.invoke(
            invoke,
            |_, _, _| async { panic!("unexpected approval") },
            || {}
        )
        .await
        .unwrap(),
        json!(1)
    );
    assert_eq!(lazy.for_run().definitions()[0].name, DISCOVERY_NAME);
}

#[test]
fn collections_and_agents_reject_duplicate_paths() {
    assert!(matches!(
        ToolSet::builder().name("math").tool(add::tool()).tool(add::tool()).build(),
        Err(AgentBuildError::DuplicateTool(name)) if name == "add"
    ));
    assert!(matches!(
        ToolCatalog::builder().name("utilities").tool_set(set("math")).tool_set(set("math")).build(),
        Err(AgentBuildError::DuplicateToolSet(name)) if name == "math"
    ));
    assert!(matches!(
        Agent::builder().provider(DiscoveringProvider).model("fake-model")
            .tool_set(set("echo"), ToolDiscovery::Lazy)
            .tool(echo::tool(), ToolDiscovery::Eager)
            .build(),
        Err(AgentBuildError::DuplicateToolPath(path)) if path == "echo"
    ));
}

#[tokio::test]
async fn indexed_discovery_preserves_order_and_registration_boundaries() {
    let registry = ToolRegistry::bind(vec![
        (
            ToolRegistration::Set(set("first")),
            ToolDiscovery::Lazy.into(),
        ),
        (
            ToolRegistration::Tool(echo::tool()),
            ToolDiscovery::Eager.into(),
        ),
        (
            ToolRegistration::Set(set("last")),
            ToolDiscovery::Lazy.into(),
        ),
    ])
    .unwrap();
    let mut run = registry.for_run();
    async fn discover(run: &mut RunTools<'_>, args: Value) -> Value {
        let pending = run.prepare(DISCOVERY_NAME, args).await.unwrap();
        run.invoke(
            pending,
            |_, _, _| async { panic!("unexpected approval") },
            || {},
        )
        .await
        .unwrap()
    }
    let roots = discover(&mut run, json!({"action":"list"})).await;
    assert_eq!(roots["entries"][0]["path"], "first");
    assert_eq!(roots["entries"][1]["path"], "last");
    let search = discover(
        &mut run,
        json!({"action":"search","query":"  ADD TWO  ","offset":1}),
    )
    .await;
    assert_eq!(
        search["entries"],
        json!([{"path":"last.add","description":"Add two integers","kind":"tool"}])
    );
    assert_eq!(search["next_offset"], Value::Null);
    for args in [
        json!({"action":"list","path":"first.add"}),
        json!({"action":"list","path":""}),
        json!({"action":"select","path":"echo"}),
        json!({"action":"select","path":"first"}),
        json!({"action":"select","path":"unknown"}),
    ] {
        assert!(discover(&mut run, args).await["error"].is_string());
    }
    assert!(matches!(
        run.prepare("taru_tool_0", json!({"a":1,"b":2})).await,
        Err(ProviderError::ToolNotExposed(_))
    ));
    assert!(matches!(
        run.prepare("taru_tool_2", json!({"a":1,"b":2})).await,
        Err(ProviderError::UnregisteredTool(_))
    ));
    for path in ["last.add", "first.add", "last.add"] {
        let selected = discover(&mut run, json!({"action":"select","path":path})).await;
        assert_eq!(selected["path"], path);
    }
    let definitions = run.definitions();
    assert_eq!(
        definitions
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        ["taru_tool_0", "echo", "taru_tool_1", DISCOVERY_NAME]
    );
    let pending = run
        .prepare("taru_tool_0", json!({"a":1,"b":2}))
        .await
        .unwrap();
    assert_eq!(
        run.invoke(
            pending,
            |_, _, _| async { panic!("unexpected approval") },
            || {}
        )
        .await
        .unwrap(),
        json!(3)
    );
    assert_eq!(
        registry
            .for_run()
            .definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        ["echo", DISCOVERY_NAME]
    );
}
