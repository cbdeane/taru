use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::stream;
use serde_json::json;

use super::*;
use crate::provider::ModelUsage;
use crate::provider::{ModelEvent, ModelStream, ModelToolCall, Provider};
use crate::{Compaction, Summarizer, ToolDiscovery, tool};

#[tool(description = "Echo an integer")]
async fn echo(value: u32) -> Result<u32, &'static str> {
    Ok(value)
}

struct BudgetProvider {
    calls: Arc<AtomicUsize>,
}

impl Provider for BudgetProvider {
    fn estimate_input_tokens(&self, request: &ModelRequest) -> usize {
        assert_eq!(request.instructions.as_deref(), Some("Echo the input."));
        assert_eq!(request.tools[0].name, "echo");
        10 * request.messages.len()
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        assert!(matches!(&request.messages[0],
            ConversationItem::Message(message) if message.role == Role::User && message.content == "Start"));
        let number = self.calls.fetch_add(1, Ordering::Relaxed);
        let events = if number < 2 {
            let mut events = vec![Ok(ModelEvent::TextDelta(format!("Turn {number}")))];
            for index in 0..=number {
                events.push(Ok(ModelEvent::ToolCall(ModelToolCall {
                    call_id: format!("call_{number}_{index}"),
                    name: "echo".into(),
                    arguments: json!({"value": index}),
                })));
            }
            events.push(Ok(ModelEvent::Completed));
            events
        } else {
            let items = &request.messages[1..];
            assert_eq!(items.len(), 5);
            assert!(
                matches!(&items[0], ConversationItem::Message(message) if message.content == "Turn 1")
            );
            for index in 0..2 {
                let id = format!("call_1_{index}");
                assert!(
                    matches!(&items[1 + index], ConversationItem::ToolCall { call_id, .. } if call_id == &id)
                );
                assert!(
                    matches!(&items[3 + index], ConversationItem::ToolResult { call_id, output } if call_id == &id && *output == json!(index))
                );
            }
            vec![
                Ok(ModelEvent::TextDelta("Finished".into())),
                Ok(ModelEvent::Completed),
            ]
        };
        Ok(Box::pin(stream::iter(events)))
    }
}

fn agent_builder(calls: Arc<AtomicUsize>) -> crate::AgentBuilder {
    Agent::builder()
        .provider(BudgetProvider { calls })
        .model("fake-model")
        .system_prompt("Echo the input.")
        .tool(echo::tool(), ToolDiscovery::Eager)
}

fn agent(calls: Arc<AtomicUsize>, max_input_tokens: usize) -> Agent {
    agent_builder(calls)
        .compaction(Compaction::TokenThreshold { max_input_tokens })
        .build()
        .unwrap()
}

#[tokio::test]
async fn sliding_window_keeps_the_latest_complete_turn_under_either_limit() {
    for (retain_recent, max_input_tokens) in [(1, 100), (2, 60)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let agent = agent_builder(Arc::clone(&calls))
            .compaction(Compaction::SlidingWindow {
                retain_recent,
                max_input_tokens,
            })
            .build()
            .unwrap();
        let reply = AgentRuntime::new().run(&agent, "Start").await.unwrap();
        assert_eq!(reply.text(), "Finished");
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }
}

#[test]
fn a_sliding_window_cannot_drop_the_latest_tool_results() {
    assert!(matches!(
        agent_builder(Arc::default())
            .compaction(Compaction::SlidingWindow {
                retain_recent: 0,
                max_input_tokens: 100,
            })
            .build(),
        Err(crate::error::AgentBuildError::InvalidSlidingWindow)
    ));
    assert!(matches!(
        agent_builder(Arc::default())
            .compaction(Compaction::SlidingWindow {
                retain_recent: 1,
                max_input_tokens: 0,
            })
            .build(),
        Err(crate::error::AgentBuildError::InvalidContextBudget)
    ));
}

#[tokio::test]
async fn sliding_window_rejects_only_when_required_context_still_exceeds_budget() {
    for (budget, estimated, sent) in [(9, 10, 0), (59, 60, 2)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let agent = agent_builder(Arc::clone(&calls))
            .compaction(Compaction::SlidingWindow {
                retain_recent: 2,
                max_input_tokens: budget,
            })
            .build()
            .unwrap();
        assert!(matches!(
            AgentRuntime::new().run(&agent, "Start").await,
            Err(ProviderError::ContextBudgetExceeded {
                estimated_input_tokens,
                max_input_tokens,
            }) if estimated_input_tokens == estimated && max_input_tokens == budget
        ));
        assert_eq!(calls.load(Ordering::Relaxed), sent);
    }
}

#[tokio::test]
async fn token_budget_evicts_a_complete_older_turn() {
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = agent(Arc::clone(&calls), 60);
    let reply = AgentRuntime::new().run(&agent, "Start").await.unwrap();
    assert_eq!(reply.text(), "Finished");
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(reply.turn_usage(), &[None, None, None]);
}

#[tokio::test]
async fn budget_exhaustion_stops_before_sending_required_context() {
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = AgentRuntime::new();
    let too_small = agent(Arc::clone(&calls), 9);
    assert!(matches!(
        runtime.run(&too_small, "Start").await,
        Err(ProviderError::ContextBudgetExceeded {
            estimated_input_tokens: 10,
            max_input_tokens: 9
        })
    ));
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let latest_turn_does_not_fit = agent(Arc::clone(&calls), 59);
    assert!(matches!(
        runtime.run(&latest_turn_does_not_fit, "Start").await,
        Err(ProviderError::ContextBudgetExceeded {
            estimated_input_tokens: 60,
            max_input_tokens: 59
        })
    ));
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

struct MainProvider(Arc<AtomicUsize>);

impl Provider for MainProvider {
    fn estimate_input_tokens(&self, request: &ModelRequest) -> usize {
        10 * request.messages.len()
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        assert_eq!(request.model, "main-model");
        let call = self.0.fetch_add(1, Ordering::Relaxed);
        let event = if call < 2 {
            ModelEvent::ToolCall(ModelToolCall {
                call_id: format!("call_{call}"),
                name: "echo".into(),
                arguments: json!({"value": call}),
            })
        } else {
            assert_eq!(request.messages.len(), 4);
            assert!(matches!(&request.messages[0],
                ConversationItem::Message(message) if message.content == "Original request"));
            assert!(matches!(&request.messages[1],
                ConversationItem::Message(message) if message.content.ends_with("Earlier result: 0")));
            assert!(matches!(&request.messages[2],
                ConversationItem::ToolCall { call_id, .. } if call_id == "call_1"));
            assert!(matches!(&request.messages[3],
                ConversationItem::ToolResult { call_id, output } if call_id == "call_1" && *output == json!(1)));
            ModelEvent::TextDelta("Finished".into())
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

struct SummaryProvider(Arc<AtomicUsize>);

impl Provider for SummaryProvider {
    fn estimate_input_tokens(&self, _: &ModelRequest) -> usize {
        20
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        assert_eq!(request.model, "different-provider-model");
        assert!(request.tools.is_empty());
        let [ConversationItem::Message(message)] = request.messages.as_slice() else {
            panic!("expected one text-only summary input");
        };
        let data: serde_json::Value = serde_json::from_str(&message.content).unwrap();
        let items = data["turn_items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], "call_0");
        assert_eq!(items[1]["output"], 0);
        assert!(!message.content.contains("Original request"));
        Ok(Box::pin(stream::iter([
            Ok(ModelEvent::TextDelta("Earlier result: 0".into())),
            Ok(ModelEvent::CompletedWithUsage(ModelUsage {
                input_tokens: Some(20),
                ..ModelUsage::default()
            })),
        ])))
    }
}

#[tokio::test]
async fn independent_summarizer_has_its_own_budget_and_usage() {
    for (summary_budget, main_budget, main_calls, summary_calls) in [
        (20, 45, 3, 1),
        (19, 45, 2, 0),
        (20, 39, 2, 1),
        (20, 29, 1, 0),
    ] {
        let main = Arc::new(AtomicUsize::new(0));
        let summary = Arc::new(AtomicUsize::new(0));
        let agent = Agent::builder()
            .provider(MainProvider(Arc::clone(&main)))
            .model("main-model")
            .tool(echo::tool(), ToolDiscovery::Eager)
            .compaction(Compaction::Summarize {
                trigger_tokens: 25,
                max_input_tokens: main_budget,
                retain_recent: 1,
                summarizer: Summarizer::new(
                    SummaryProvider(Arc::clone(&summary)),
                    "different-provider-model",
                    summary_budget,
                ),
            })
            .build()
            .unwrap();
        let result = AgentRuntime::new().run(&agent, "Original request").await;
        match (summary_budget, main_budget) {
            (19, _) => assert!(matches!(
                result,
                Err(ProviderError::SummaryBudgetExceeded { .. })
            )),
            (_, 39 | 29) => assert!(matches!(
                result,
                Err(ProviderError::ContextBudgetExceeded { .. })
            )),
            _ => {
                let reply = result.unwrap();
                assert_eq!(reply.text(), "Finished");
                assert_eq!(reply.turn_usage(), &[None, None, None]);
                assert_eq!(reply.summary_usage()[0].unwrap().input_tokens, Some(20));
                assert_eq!(reply.summary_usage().len(), 1);
            }
        }
        assert_eq!(main.load(Ordering::Relaxed), main_calls);
        assert_eq!(summary.load(Ordering::Relaxed), summary_calls);
    }
}
