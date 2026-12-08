use std::error::Error;
use std::sync::{Arc, Mutex};

use futures_util::stream;
use serde_json::json;
use taru::error::ProviderError;
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::{
    Agent, AgentRuntime, ApprovalWait, LearnedContext, LearnedContextStore, Learning,
    PreferenceEdit, Preferences,
};

type StoreResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Default)]
struct Store(Arc<Mutex<Vec<String>>>);

impl LearnedContextStore for Store {
    async fn load(&self, limit: usize) -> StoreResult<Vec<String>> {
        assert_eq!(limit, 2);
        // Deliberately returns extra entries to exercise the runtime cap as well.
        Ok(self.0.lock().unwrap().clone())
    }

    async fn save(&self, entry: String) -> StoreResult<()> {
        self.0.lock().unwrap().insert(0, entry);
        Ok(())
    }
}

struct TestProvider {
    can_learn: bool,
}

impl Provider for TestProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        assert_eq!(
            request
                .tools
                .iter()
                .any(|tool| tool.name == "taru_learn_context"),
            self.can_learn
        );
        let [ConversationItem::Message(input), ..] = request.messages.as_slice() else {
            panic!("expected user input");
        };
        let instructions = request.instructions.as_deref().unwrap();
        assert!(instructions.starts_with("Help the user.\n\n# Preferences\n"));
        let event = if let Some(entry) = input.content.strip_prefix("remember:") {
            if request.messages.len() == 1 {
                assert!(!instructions.contains(entry));
                ModelEvent::ToolCall(ModelToolCall {
                    call_id: "learn_1".into(),
                    name: "taru_learn_context".into(),
                    arguments: json!({ "entry": entry }),
                })
            } else {
                assert!(
                    !instructions.contains(entry),
                    "the run keeps its initial snapshot"
                );
                assert!(
                    matches!(request.messages.last(), Some(ConversationItem::ToolResult { output, .. })
                    if output["saved"] == true)
                );
                ModelEvent::TextDelta("Saved.".into())
            }
        } else {
            let expected = input.content.strip_prefix("snapshot:").unwrap();
            assert!(instructions.contains("\n\n# Learned Context\n"));
            assert_eq!(instructions.lines().last(), Some(expected));
            ModelEvent::TextDelta("Read.".into())
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

fn agent(store: Store, learning: Learning) -> Agent {
    Agent::builder()
        .provider(TestProvider {
            can_learn: learning != Learning::Disabled,
        })
        .model("fake-model")
        .system_prompt("Help the user.")
        .preferences(Preferences::new().set("language", "Spanish", PreferenceEdit::ReadOnly))
        .learned_context(
            LearnedContext::new(store)
                .max_entries(2)
                .max_entry_chars(24)
                .learning(learning),
        )
        .build()
        .unwrap()
}

#[tokio::test]
async fn learned_context_is_bounded_and_loading_does_not_enable_learning() {
    let store = Store::default();
    store.0.lock().unwrap().extend([
        "x".repeat(25),
        "Likes concise replies".into(),
        "Outside the snapshot".into(),
    ]);
    let agent = agent(store.clone(), Learning::Disabled);
    let runtime = AgentRuntime::new();
    runtime
        .run(&agent, r#"snapshot:["Likes concise replies"]"#)
        .await
        .unwrap();
    assert!(matches!(
        runtime.run(&agent, "remember:New context").await,
        Err(ProviderError::UnregisteredTool(_))
    ));
    assert_eq!(store.0.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn learning_requires_fresh_approval_and_applies_on_the_next_run() {
    let store = Store::default();
    let agent = agent(store.clone(), Learning::ExplicitRequestOnly);
    let input = "remember:Call me Charles";
    assert!(matches!(
        AgentRuntime::new().run(&agent, input).await,
        Err(ProviderError::ApprovalUnavailable(_))
    ));
    let runtime = AgentRuntime::new().with_approval_responder(
        ApprovalWait::UntilResolved,
        |request| async move {
            assert_eq!(request.preview.as_deref(), Some(r#""Call me Charles""#));
            assert_eq!(request.remember, None);
            taru::ApprovalResponse::ApproveOnce
        },
    );
    assert!(matches!(
        runtime
            .run(&agent, "remember:This entry is longer than 24 characters")
            .await,
        Err(ProviderError::InvalidLearnedContextEntry { max_chars: 24 })
    ));
    assert!(store.0.lock().unwrap().is_empty());
    assert_eq!(runtime.run(&agent, input).await.unwrap().text(), "Saved.");
    assert_eq!(*store.0.lock().unwrap(), ["Call me Charles"]);
    runtime
        .run(&agent, r#"snapshot:["Call me Charles"]"#)
        .await
        .unwrap();
}
