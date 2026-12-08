use std::path::PathBuf;

use futures_util::stream;
use serde_json::json;
use taru::error::ProviderError;
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::{
    Agent, AgentRuntime, Compaction, CuratedLookup, CuratedStore, MarkdownMemory,
    MarkdownMemoryError, Memory, Summarizer,
};

#[tokio::test]
async fn revisions_and_tombstones_survive_partial_imports_and_reopen() {
    struct TestIndex(PathBuf);
    impl Drop for TestIndex {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let index = TestIndex(
        std::env::temp_dir().join(format!("taru-curated-{}.sqlite", uuid::Uuid::new_v4())),
    );
    let store = MarkdownMemory::open(&index.0).await.unwrap();
    let original = "## Release notes {#release revision=1}\n\nUse the legacy checklist.";
    store
        .import_markdown("handbook.md", original)
        .await
        .unwrap();
    store
        .import_markdown("handbook.md", original)
        .await
        .unwrap();
    store
        .import_markdown(
            "handbook.md",
            "## Release procedure {#release revision=2}\n\nUse the migration checklist.\n\
             \n```md\n## Example {#fake revision=1}\n```\n\n## Unmanaged\n\nUnrelated text.",
        )
        .await
        .unwrap();
    assert!(store.search("legacy", 5).await.unwrap().is_empty());
    let hits = store.search("RELEASE migration", 5).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "release");
    assert_eq!(hits[0].revision, 2);
    assert_eq!(hits[0].heading, "Release procedure");
    assert!(hits[0].content.contains("## Example"));
    assert!(!hits[0].content.contains("Unrelated"));
    assert_eq!(store.lookup("fake").await.unwrap(), CuratedLookup::NotFound);

    let conflict = store.import_markdown(
        "handbook.md",
        "# New {#new revision=1}\n\nNew record.\n\n# Release {#release revision=2}\n\nConflict.",
    ).await;
    assert!(matches!(
        conflict,
        Err(MarkdownMemoryError::Conflict { .. })
    ));
    assert_eq!(store.lookup("new").await.unwrap(), CuratedLookup::NotFound);

    store
        .import_markdown("handbook.md", "# Partial export")
        .await
        .unwrap();
    assert_eq!(
        store.lookup("release").await.unwrap(),
        CuratedLookup::Current {
            record: hits[0].clone()
        }
    );
    store.withdraw("release", 3).await.unwrap();
    store.withdraw("release", 3).await.unwrap();
    drop(store);

    let store = MarkdownMemory::open(&index.0).await.unwrap();
    store
        .import_markdown("handbook.md", original)
        .await
        .unwrap();
    assert!(store.search("release", 5).await.unwrap().is_empty());
    assert_eq!(
        store.lookup("release").await.unwrap(),
        CuratedLookup::Withdrawn { revision: 3 }
    );
    assert!(matches!(
        store
            .import_markdown(
                "handbook.md",
                "## Release {#release revision=3}\n\nCollision"
            )
            .await,
        Err(MarkdownMemoryError::Conflict { .. })
    ));
    store
        .import_markdown(
            "handbook.md",
            "## Release {#release revision=4}\n\nRestored.",
        )
        .await
        .unwrap();
    assert_eq!(store.search("release", 5).await.unwrap()[0].revision, 4);
}

#[tokio::test]
async fn curated_search_preserves_unicode_substrings_and_id_order() {
    let store = MarkdownMemory::open(":memory:").await.unwrap();
    store
        .import_markdown(
            "source-only",
            "\
## Migration CAFÉ {#z revision=1}
Greek ΟΣ and 100%_done.

## Migration CAFÉ {#a revision=1}
Greek ΟΣ and 100%_done.

## Migration {#b revision=1}
ASCII only 100%_done.
",
        )
        .await
        .unwrap();
    let hits = store.search("GRAT café ος %_", 2).await.unwrap();
    assert_eq!(
        hits.iter()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "z"]
    );
    assert_eq!(store.search("GRAT", 1).await.unwrap()[0].id, "a");
    assert_eq!(store.search("ASCII %_", 5).await.unwrap()[0].id, "b");
    assert!(store.search("source-only", 5).await.unwrap().is_empty());
    assert!(store.search(" \n", 5).await.unwrap().is_empty());
    assert!(store.search("grat", 0).await.unwrap().is_empty());
    store.withdraw("a", 2).await.unwrap();
    assert_eq!(store.search("café", 5).await.unwrap()[0].id, "z");
}

struct ReadCurated;

impl Provider for ReadCurated {
    fn estimate_input_tokens(&self, request: &ModelRequest) -> usize {
        request.messages.len()
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        assert_eq!(request.tools.len(), 2);
        assert!(request.instructions.is_none());
        let last = request.messages.last().unwrap();
        let event = match last {
            ConversationItem::Message(_) => ModelEvent::ToolCall(ModelToolCall {
                call_id: "search".into(),
                name: "taru_search_curated".into(),
                arguments: json!({"query": "release"}),
            }),
            ConversationItem::ToolResult { call_id, output } if call_id == "search" => {
                assert_eq!(output["records"].as_array().unwrap().len(), 1);
                assert_eq!(output["records"][0]["source"], "handbook.md");
                assert_eq!(
                    output["records"][0]["content"],
                    "Run the current checklist."
                );
                assert_eq!(output["omitted"], true);
                ModelEvent::ToolCall(ModelToolCall {
                    call_id: "lookup".into(),
                    name: "taru_lookup_curated".into(),
                    arguments: json!({"id": "withdrawn-release"}),
                })
            }
            ConversationItem::ToolResult { output, .. } => {
                assert_eq!(*output, json!({"status": "withdrawn", "revision": 3}));
                assert_eq!(request.messages.len(), 3);
                ModelEvent::TextDelta("Use the current checklist in handbook.md.".into())
            }
            _ => panic!("unexpected conversation"),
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
        panic!("curated memory must not be sent to the summarizer")
    }
}

#[tokio::test]
async fn agent_can_search_and_lookup_without_sharing_curated_memory_with_the_summarizer() {
    let store = MarkdownMemory::open(":memory:").await.unwrap();
    store
        .import_markdown(
            "handbook.md",
            format!(
                "## Release appendix {{#appendix revision=1}}\n\n{}\n\
             \n## Release {{#release revision=1}}\n\nRun the current checklist.",
                "x".repeat(17 * 1024)
            ),
        )
        .await
        .unwrap();
    store.withdraw("withdrawn-release", 3).await.unwrap();
    let agent = Agent::builder()
        .provider(ReadCurated)
        .model("fake-model")
        .memory(Memory::curated(store))
        .compaction(Compaction::Summarize {
            trigger_tokens: 2,
            retain_recent: 1,
            max_input_tokens: 3,
            summarizer: Summarizer::new(NoSummary, "no-summary", 4096),
        })
        .build()
        .unwrap();
    let reply = AgentRuntime::new()
        .run(&agent, "How do I release?")
        .await
        .unwrap();
    assert_eq!(reply.text(), "Use the current checklist in handbook.md.");
}
