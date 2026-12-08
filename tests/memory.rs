use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures_util::stream;
use serde_json::json;
use taru::error::ProviderError;
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::{
    Agent, AgentRuntime, ApprovalDecision, Compaction, Episode, EpisodeSource, EpisodicStore,
    Memory, SqliteMemory, Summarizer,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

fn episode() -> Episode {
    Episode {
        id: "release-184".into(),
        occurred_at: Some(OffsetDateTime::parse("2026-11-21T14:30:00Z", &Rfc3339).unwrap()),
        recorded_at: OffsetDateTime::parse("2026-11-22T09:00:00Z", &Rfc3339).unwrap(),
        content: "A release failed. The team added the missing migration and the retry succeeded."
            .into(),
        source: Some(EpisodeSource {
            system: "incident-tracker".into(),
            reference: "INC-184".into(),
        }),
    }
}

struct ReadingProvider(Arc<AtomicUsize>);

impl Provider for ReadingProvider {
    fn estimate_input_tokens(&self, request: &ModelRequest) -> usize {
        request.messages.len()
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        assert_eq!(request.tools.len(), 1);
        let turn = self.0.fetch_add(1, Ordering::Relaxed);
        let event = match turn {
            0 | 1 => {
                if turn == 1 {
                    let Some(ConversationItem::ToolResult { output, .. }) = request.messages.last()
                    else {
                        panic!("missing episodic search results")
                    };
                    assert_eq!(output["episodes"].as_array().unwrap().len(), 1);
                    assert_eq!(
                        output["episodes"][0],
                        serde_json::to_value(episode()).unwrap()
                    );
                }
                ModelEvent::ToolCall(ModelToolCall {
                    call_id: format!("recall_{turn}"),
                    name: request.tools[0].name.clone(),
                    arguments: json!({ "query": "release migration" }),
                })
            }
            _ => {
                assert_eq!(request.messages.len(), 3);
                assert!(
                    matches!(request.messages.last(), Some(ConversationItem::ToolResult { call_id, .. }) if call_id == "recall_1")
                );
                ModelEvent::TextDelta(
                    "Include the migration; that fixed the retry in INC-184.".into(),
                )
            }
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

struct NoSummary;

impl Provider for NoSummary {
    async fn stream(&self, _: ModelRequest) -> Result<ModelStream, ProviderError> {
        panic!("recalled content must not be sent to the summarizer")
    }
}

struct LocalStore;

impl EpisodicStore for LocalStore {
    async fn search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Episode>, Box<dyn Error + Send + Sync>> {
        assert_eq!(query, "release migration");
        assert_eq!(limit, 1);
        Ok(vec![episode(), episode()])
    }
}

async fn recall(store: impl EpisodicStore + 'static) {
    let agent = Agent::builder()
        .provider(ReadingProvider(Arc::default()))
        .model("fake-model")
        .memory(Memory::episodic_with_limit(store, 1))
        .compaction(Compaction::Summarize {
            trigger_tokens: 2,
            retain_recent: 1,
            max_input_tokens: 3,
            summarizer: Summarizer::new(NoSummary, "no-summary", 4096),
        })
        .build()
        .unwrap();
    let reply = AgentRuntime::new()
        .run(&agent, "What should we check before release?")
        .await
        .unwrap();
    assert_eq!(
        reply.text(),
        "Include the migration; that fixed the retry in INC-184."
    );
    assert!(reply.summary_usage().is_empty());
}

#[tokio::test]
async fn recalls_an_episode_without_sharing_it_with_the_summarizer() {
    recall(LocalStore).await;
}

#[tokio::test]
async fn sqlite_preserves_portable_episodes_across_reopen() {
    struct TestFile(std::path::PathBuf);
    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let path = TestFile(
        std::env::temp_dir().join(format!("taru-episodes-{}.sqlite", uuid::Uuid::new_v4())),
    );
    let expected = episode();
    let wire = serde_json::to_string(&expected).unwrap();
    assert_eq!(serde_json::from_str::<Episode>(&wire).unwrap(), expected);
    let store = SqliteMemory::open(&path.0).await.unwrap();
    store.record(expected.clone()).await.unwrap();
    assert!(store.record(expected).await.is_err());
    drop(store);

    let store = SqliteMemory::open(&path.0).await.unwrap();
    assert!(store.search("unrelated", 1).await.unwrap().is_empty());
    recall(store).await;
}

#[tokio::test]
async fn sqlite_search_preserves_ascii_substrings_and_second_resolution_order() {
    let store = SqliteMemory::open(":memory:").await.unwrap();
    for (id, millis) in [("z", 900), ("b", 1), ("a", 999), ("new", 1000)] {
        store
            .record(Episode {
                id: id.into(),
                recorded_at: OffsetDateTime::UNIX_EPOCH + time::Duration::milliseconds(millis),
                content: "MiGration CAFÉ 100%_done".into(),
                ..episode()
            })
            .await
            .unwrap();
    }
    let results = store.search("GRAT CAFÉ %_", 3).await.unwrap();
    assert_eq!(
        results
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["new", "a", "b"]
    );
    assert!(store.search("café", 5).await.unwrap().is_empty());
    assert!(store.search("grat absent", 5).await.unwrap().is_empty());
    assert!(store.search(" \n", 5).await.unwrap().is_empty());
    assert!(store.search("grat", 0).await.unwrap().is_empty());
}

struct RecordingProvider;

impl Provider for RecordingProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        assert!(
            request
                .tools
                .iter()
                .any(|tool| tool.name == "taru_record_episode")
        );
        let event = match request.messages.last().unwrap() {
            ConversationItem::Message(input) => ModelEvent::ToolCall(ModelToolCall {
                call_id: "propose".into(),
                name: "taru_record_episode".into(),
                arguments: json!({"content": input.content}),
            }),
            ConversationItem::ToolResult { output, .. } => {
                assert_eq!(output["saved"], true);
                assert!(uuid::Uuid::parse_str(output["id"].as_str().unwrap()).is_ok());
                ModelEvent::TextDelta("Saved.".into())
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
async fn episode_recording_saves_only_after_fresh_approval() {
    let store = SqliteMemory::open(":memory:").await.unwrap();
    let agent = Agent::builder()
        .provider(RecordingProvider)
        .model("fake-model")
        .memory(Memory::episodic_writable(store.clone()))
        .build()
        .unwrap();
    let text = "The release retry succeeded after adding the migration.";
    assert!(matches!(
        AgentRuntime::new().run(&agent, text).await,
        Err(ProviderError::ApprovalUnavailable(_))
    ));

    let timeout = std::time::Duration::from_secs(5);
    let denying =
        AgentRuntime::new().with_approval_handler(timeout, |_| async { ApprovalDecision::Deny });
    assert!(matches!(
        denying.run(&agent, text).await,
        Err(ProviderError::ApprovalDenied(_))
    ));
    assert!(store.search("release", 5).await.unwrap().is_empty());

    let review_store = store.clone();
    let approving = AgentRuntime::new().with_approval_handler(timeout, move |request| {
        let store = review_store.clone();
        async move {
            assert_eq!(
                request
                    .preview
                    .as_deref()
                    .map(serde_json::from_str::<String>)
                    .unwrap()
                    .unwrap(),
                text
            );
            assert_eq!(request.remember, None);
            assert!(store.search("release", 5).await.unwrap().is_empty());
            ApprovalDecision::Approve
        }
    });
    assert!(matches!(
        approving.run(&agent, &"x".repeat(1025)).await,
        Err(ProviderError::InvalidEpisodeProposal)
    ));
    assert_eq!(approving.run(&agent, text).await.unwrap().text(), "Saved.");
    let saved = store.search("release", 5).await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].content, text);
    assert_eq!(saved[0].occurred_at, None);
    assert_eq!(
        saved[0].source.as_ref().unwrap().system,
        "taru.agent_proposal"
    );
}
