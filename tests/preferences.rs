use std::collections::VecDeque;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream;
use serde_json::json;
use taru::PreferenceEdit::{Allow, ReadOnly, RequireApproval};
use taru::error::ProviderError;
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::tools::tool;
use taru::{
    Agent, AgentRuntime, ApprovalResponse, ApprovalWait, PreferenceChange, PreferenceSource,
    PreferenceStore, PreferenceValues, Preferences, Ruleset,
};

struct Source(Arc<Mutex<VecDeque<PreferenceValues>>>);

impl PreferenceSource for Source {
    async fn load(&self) -> Result<PreferenceValues, Box<dyn Error + Send + Sync>> {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "no snapshot available".into())
    }
}

struct CheckingProvider(Arc<Mutex<VecDeque<Option<String>>>>);

impl Provider for CheckingProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let expected = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model request");
        let instructions = request.instructions.as_deref();
        if let Some(expected) = expected {
            let (prefix, block) = instructions.unwrap().split_once("# Preferences\n").unwrap();
            assert!(prefix.is_empty() || prefix == "Help the user.\n\nKeep answers short.\n\n");
            assert_eq!(block.lines().last(), Some(expected.as_str()));
        } else {
            assert_eq!(instructions, None);
        }
        assert!(request.tools.iter().all(|tool| tool.name == "add"));
        let event = if !request.tools.is_empty() && request.messages.len() == 1 {
            ModelEvent::ToolCall(ModelToolCall {
                call_id: "call_1".into(),
                name: "add".into(),
                arguments: json!({ "a": 19, "b": 23 }),
            })
        } else {
            ModelEvent::TextDelta("42".into())
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

#[taru::tool(description = "Add two integers")]
async fn add(a: i64, b: i64) -> Result<i64, &'static str> {
    a.checked_add(b).ok_or("integer overflow")
}

#[tokio::test]
async fn loads_once_per_run_and_saved_values_override_defaults() {
    let snapshots = Arc::new(Mutex::new(VecDeque::from([
        PreferenceValues::from([("language".into(), "Spanish".into())]),
        PreferenceValues::from([
            ("language".into(), "French".into()),
            ("tone".into(), "Casual\n# Not a prompt heading".into()),
        ]),
    ])));
    let spanish = r#"{"date_format":"YYYY-MM-DD","language":"Spanish"}"#;
    let french = r#"{"date_format":"YYYY-MM-DD","language":"French","tone":"Casual\n# Not a prompt heading"}"#;
    let expected = Arc::new(Mutex::new(VecDeque::from(
        [spanish, spanish, french, french].map(|value| Some(value.to_owned())),
    )));
    let preferences = Preferences::new()
        .source(Source(Arc::clone(&snapshots)))
        .set("language", "English", Allow)
        .set_key("tone", RequireApproval)
        .set("date_format", "YYYY-MM-DD", ReadOnly);
    assert_eq!(preferences.edit_policy("tone"), RequireApproval);
    assert_eq!(preferences.edit_policy("undeclared"), ReadOnly);

    let agent = Agent::builder()
        .provider(CheckingProvider(Arc::clone(&expected)))
        .model("fake-model")
        .system_prompt("Help the user.")
        .rules(Ruleset::builder().immutable("Keep answers short.").build())
        .preferences(preferences)
        .tool(tool!(add), taru::ToolDiscovery::Eager)
        .build()
        .unwrap();

    let runtime = AgentRuntime::new();
    for _ in 0..2 {
        assert_eq!(
            runtime.run(&agent, "Add 19 and 23.").await.unwrap().text(),
            "42"
        );
    }
    assert!(snapshots.lock().unwrap().is_empty());
    assert!(expected.lock().unwrap().is_empty());

    assert!(matches!(
        runtime.run(&agent, "Add 19 and 23.").await,
        Err(ProviderError::PreferenceLoad(_))
    ));
}

#[tokio::test]
async fn inline_preferences_need_no_source_prompt_or_rules() {
    for (preferences, expected) in [
        (
            Preferences::new().set("language", "Spanish", ReadOnly),
            Some(r#"{"language":"Spanish"}"#.into()),
        ),
        (Preferences::new().set_key("language", ReadOnly), None),
    ] {
        let agent = Agent::builder()
            .provider(CheckingProvider(Arc::new(Mutex::new(VecDeque::from([
                expected,
            ])))))
            .model("fake-model")
            .preferences(preferences)
            .build()
            .unwrap();
        AgentRuntime::new().run(&agent, "Start").await.unwrap();
    }
}

#[derive(Clone, Default)]
struct Settings(Arc<Mutex<PreferenceValues>>);

impl PreferenceSource for Settings {
    async fn load(&self) -> Result<PreferenceValues, Box<dyn Error + Send + Sync>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

impl PreferenceStore for Settings {
    async fn save(&self, change: PreferenceChange) -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut values = self.0.lock().unwrap();
        match change {
            PreferenceChange::Set { key, value } => {
                if value == "rejected-by-app" {
                    return Err("save rejected".into());
                }
                values.insert(key, value);
            }
            PreferenceChange::Remove { key } => {
                values.remove(&key);
            }
        }
        Ok(())
    }
}

struct EditingProvider;

impl Provider for EditingProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let Some(ConversationItem::Message(input)) = request.messages.first() else {
            panic!("expected user input");
        };
        assert_eq!(request.tools.len(), 1);
        assert_eq!(request.tools[0].name, "taru_edit_preference");
        assert_eq!(request.tools[0].parameters["type"], "object");
        assert!(!request.tools[0].description.contains("date_format"));

        let instructions = request.instructions.unwrap_or_default();
        let event = if let Some(expected) = input.content.strip_prefix("read:") {
            assert_eq!(instructions.lines().last(), Some(expected));
            ModelEvent::TextDelta("Read.".into())
        } else if request.messages.len() == 1 {
            ModelEvent::ToolCall(ModelToolCall {
                call_id: "edit".into(),
                name: "taru_edit_preference".into(),
                arguments: json!({ "change": serde_json::from_str::<serde_json::Value>(&input.content).unwrap() }),
            })
        } else {
            assert!(matches!(
                request.messages.last(),
                Some(ConversationItem::ToolResult { output, .. })
                    if *output == json!({"saved": true, "applies": "next_run"})
            ));
            let change: serde_json::Value = serde_json::from_str(&input.content).unwrap();
            if change["key"] == "language" {
                let expected = if change["action"] == "set" {
                    "English"
                } else {
                    "Spanish"
                };
                assert!(
                    instructions.contains(&format!("\"language\":\"{expected}\"")),
                    "the run must keep its original snapshot",
                );
            }
            ModelEvent::TextDelta("Saved.".into())
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

fn editing_agent(store: Settings) -> Agent {
    Agent::builder()
        .provider(EditingProvider)
        .model("fake-model")
        .preference_definitions(
            taru::PreferenceDefinitions::builder()
                .choice("language", ["English", "Spanish", "rejected-by-app"])
                .text("tone", 12)
                .text("date_format", 10)
                .build()
                .unwrap(),
        )
        .preferences(
            Preferences::new()
                .writable_source(store)
                .set("language", "English", Allow)
                .set_key("tone", RequireApproval)
                .set("date_format", "YYYY-MM-DD", ReadOnly),
        )
        .build()
        .unwrap()
}

#[tokio::test]
async fn saves_and_clears_values_for_future_runs() {
    let store = Settings::default();
    let agent = editing_agent(store.clone());
    let runtime = AgentRuntime::new();
    let set = r#"{"action":"set","key":"language","value":"Spanish"}"#;
    assert_eq!(runtime.run(&agent, set).await.unwrap().text(), "Saved.");
    assert_eq!(store.0.lock().unwrap().get("language").unwrap(), "Spanish");
    runtime
        .run(
            &agent,
            r#"read:{"date_format":"YYYY-MM-DD","language":"Spanish"}"#,
        )
        .await
        .unwrap();
    // Clearing the saved value restores the inline fallback on the next run.
    runtime
        .run(&agent, r#"{"action":"remove","key":"language"}"#)
        .await
        .unwrap();
    assert!(!store.0.lock().unwrap().contains_key("language"));
    runtime
        .run(
            &agent,
            r#"read:{"date_format":"YYYY-MM-DD","language":"English"}"#,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn gated_edit_waits_for_fresh_approval_of_the_exact_change() {
    let store = Settings::default();
    let agent = editing_agent(store.clone());
    let (runtime, inbox) = AgentRuntime::new().with_approval_inbox(ApprovalWait::UntilResolved);
    let mut changes = inbox.subscribe();
    let set = r#"{"action":"set","key":"tone","value":"Casual"}"#;
    let run = runtime.start(&agent, set).await.unwrap();
    let request = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(request) = inbox.pending().into_iter().next() {
                break request;
            }
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(request.preview.as_deref(), Some(set));
    assert_eq!(request.remember, None);
    assert!(store.0.lock().unwrap().is_empty());
    inbox
        .respond(request.id, ApprovalResponse::ApproveOnce)
        .unwrap();
    assert_eq!(run.result().await.unwrap().text(), "Saved.");
    assert_eq!(store.0.lock().unwrap().get("tone").unwrap(), "Casual");
}

#[tokio::test]
async fn edits_single_explicitly_writable_keys_and_reports_save_failures() {
    let store = Settings::default();
    let agent = editing_agent(store.clone());
    let runtime = AgentRuntime::new();
    assert!(matches!(
        runtime
            .run(
                &agent,
                r#"{"action":"set","key":"tone","value":"more than twelve characters"}"#
            )
            .await,
        Err(ProviderError::InvalidPreference(
            taru::PreferenceDefinitionError::TextTooLong { .. }
        ))
    ));
    assert!(matches!(
        runtime
            .run(
                &agent,
                r#"{"action":"set","key":"language","value":"French"}"#
            )
            .await,
        Err(ProviderError::InvalidPreference(
            taru::PreferenceDefinitionError::InvalidChoice(_)
        ))
    ));
    for key in ["date_format", "undeclared"] {
        assert!(matches!(
            runtime
                .run(&agent, &json!({"action":"remove","key":key}).to_string())
                .await,
            Err(ProviderError::PreferenceNotEditable)
        ));
    }
    assert!(matches!(
        runtime
            .run(&agent, r#"{"action":"set","key":"tone","value":"Casual"}"#)
            .await,
        Err(ProviderError::ApprovalUnavailable(_))
    ));
    assert!(matches!(
        runtime
            .run(
                &agent,
                r#"{"action":"set","key":"language","value":"rejected-by-app"}"#
            )
            .await,
        Err(ProviderError::PreferenceSave(_))
    ));
    assert!(store.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn definitions_validate_defaults_and_saved_values_before_inference() {
    use taru::{PreferenceDefinitionError, PreferenceDefinitions};

    let definitions = PreferenceDefinitions::builder()
        .choice("language", ["English", "Spanish"])
        .text("display_name", 2)
        .build()
        .unwrap();
    assert_eq!(
        definitions
            .iter()
            .map(|field| field.key())
            .collect::<Vec<_>>(),
        ["language", "display_name"]
    );
    assert!(definitions.validate("display_name", "é猫").is_ok());
    assert!(matches!(
        definitions.validate("display_name", "é猫!"),
        Err(PreferenceDefinitionError::TextTooLong { .. })
    ));
    let builder = || {
        Agent::builder()
            .provider(CheckingProvider(Arc::default()))
            .model("fake-model")
            .preference_definitions(definitions.clone())
    };
    assert!(matches!(
        builder()
            .preferences(Preferences::new().set_key("undeclared", Allow))
            .build(),
        Err(taru::error::AgentBuildError::InvalidPreference(
            PreferenceDefinitionError::UnknownKey(_)
        ))
    ));
    assert!(matches!(
        builder()
            .preferences(Preferences::new().set("language", "French", ReadOnly))
            .build(),
        Err(taru::error::AgentBuildError::InvalidPreference(
            PreferenceDefinitionError::InvalidChoice(_)
        ))
    ));
    for (key, value) in [("language", "French"), ("undeclared", "value")] {
        let source = Source(Arc::new(Mutex::new(VecDeque::from([
            PreferenceValues::from([(key.into(), value.into())]),
        ]))));
        let agent = builder()
            .preferences(Preferences::new().source(source))
            .build()
            .unwrap();
        assert!(matches!(
            AgentRuntime::new().run(&agent, "Start").await,
            Err(ProviderError::InvalidPreference(_))
        ));
    }
}
