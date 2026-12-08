use std::path::{Path, PathBuf};

use futures_util::stream;
use taru::provider::{ModelEvent, ModelRequest, ModelStream, Provider};
use taru::{Agent, AgentRuntime, Ruleset, error::ProviderError};

const MARKDOWN: &str = include_str!("fixtures/instructions.md");

fn markdown_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/instructions.md")
}

struct InstructionProvider(Option<String>);

impl Provider for InstructionProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        assert_eq!(request.instructions, self.0);
        Ok(Box::pin(stream::iter([Ok(ModelEvent::Completed)])))
    }
}

#[tokio::test]
async fn reusable_rules_append_to_inline_and_markdown_prompts_in_order() {
    let rules = Ruleset::builder()
        .immutable_md(markdown_path())
        .unwrap()
        .immutable("State which checks you ran.")
        .build();

    let reviewer = Agent::builder()
        .provider(InstructionProvider(Some(format!(
            "{MARKDOWN}\n\n{MARKDOWN}\n\nState which checks you ran."
        ))))
        .model("fake-model")
        .rules(rules.clone())
        .system_prompt_md(markdown_path())
        .unwrap()
        .build()
        .unwrap();

    let release_assistant = Agent::builder()
        .provider(InstructionProvider(Some(format!(
            "Prepare release notes.\n\n{MARKDOWN}\n\nState which checks you ran."
        ))))
        .model("fake-model")
        .system_prompt("Prepare release notes.")
        .rules(rules.clone())
        .build()
        .unwrap();

    let rules_only = Agent::builder()
        .provider(InstructionProvider(Some(format!(
            "{MARKDOWN}\n\nState which checks you ran."
        ))))
        .model("fake-model")
        .rules(rules)
        .build()
        .unwrap();

    let runtime = AgentRuntime::new();
    for agent in [reviewer, release_assistant, rules_only] {
        runtime.run(&agent, "Start").await.unwrap();
    }
}

#[test]
fn markdown_read_errors_are_reported_during_configuration() {
    let unreadable_path = markdown_path().join("not-a-file.md");
    assert!(Agent::builder().system_prompt_md(&unreadable_path).is_err());
    assert!(Ruleset::builder().immutable_md(&unreadable_path).is_err());
}
