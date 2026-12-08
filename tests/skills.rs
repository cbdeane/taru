use std::path::PathBuf;

use futures_util::stream;
use serde_json::json;
use taru::error::{AgentBuildError, ProviderError};
use taru::provider::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, Provider,
};
use taru::{Agent, AgentRuntime, Skill, SkillError};

const INSTRUCTIONS: &str = "# Viewing conditions\r\nRecord the time and sky conditions.\r\n";

struct Package(PathBuf);

impl Package {
    fn new(document: &str) -> Self {
        let package =
            Self(std::env::temp_dir().join(format!("taru-skills-{}", uuid::Uuid::new_v4())));
        std::fs::create_dir(&package.0).unwrap();
        std::fs::create_dir(package.directory()).unwrap();
        std::fs::write(package.directory().join("SKILL.md"), document).unwrap();
        package
    }

    fn directory(&self) -> PathBuf {
        self.0.join("sky-journal")
    }
}

impl Drop for Package {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Model(&'static str);

impl Provider for Model {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let [tool] = request.tools.as_slice() else {
            panic!("only the activation tool should be available");
        };
        assert_eq!(tool.name, "taru_activate_skill");
        assert!(tool.description.contains("sky-journal"));
        assert!(tool.description.contains("Keep an astronomy journal."));
        assert!(!tool.description.contains("Record the time"));
        assert!(request.instructions.is_none());
        let event = match request.messages.last().unwrap() {
            ConversationItem::Message(_) => ModelEvent::ToolCall(ModelToolCall {
                name: tool.name.clone(),
                call_id: "activate".into(),
                arguments: json!({ "name": self.0 }),
            }),
            ConversationItem::ToolResult { output, .. } => {
                assert_eq!(
                    *output,
                    json!({"name": "sky-journal", "instructions": INSTRUCTIONS})
                );
                ModelEvent::TextDelta("Record the time and sky conditions.".into())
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
async fn agent_activates_only_a_registered_skill_by_name() {
    let package = Package::new(&format!(
        "---\r\nname: sky-journal\r\ndescription: >-\r\n  Keep an astronomy journal.\r\n\
         allowed-tools: Shell\r\n---\r\n{INSTRUCTIONS}"
    ));
    let skill = Skill::directory(package.directory()).unwrap();
    let agent = Agent::builder()
        .provider(Model("sky-journal"))
        .model("fake")
        .skill_dir(package.directory())
        .unwrap()
        .build()
        .unwrap();

    // Activation uses the validated snapshot, even if the package changes.
    std::fs::write(package.directory().join("SKILL.md"), "replacement").unwrap();
    let runtime = AgentRuntime::new();
    assert_eq!(
        runtime
            .run(&agent, "What should I write down?")
            .await
            .unwrap()
            .text(),
        "Record the time and sky conditions."
    );

    let agent = Agent::builder()
        .provider(Model("../outside"))
        .model("fake")
        .skill(skill.clone())
        .build()
        .unwrap();
    assert!(matches!(runtime.run(&agent, "Load a skill").await,
        Err(ProviderError::UnknownSkill(name)) if name == "../outside"));

    assert!(matches!(
        Agent::builder().provider(Model("sky-journal")).model("fake")
            .skill(skill.clone()).skill(skill).build(),
        Err(AgentBuildError::DuplicateSkill(name)) if name == "sky-journal"
    ));
}

#[tokio::test]
async fn loads_only_immediate_packages_from_a_skills_directory() {
    let package = Package::new(&format!(
        "---\r\nname: sky-journal\r\ndescription: Keep an astronomy journal.\r\n---\r\n{INSTRUCTIONS}"
    ));
    let nested = package.0.join("notes/nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("SKILL.md"), "invalid").unwrap();
    std::fs::write(package.0.join("README.md"), "Package collection").unwrap();

    let builder = || {
        Agent::builder()
            .provider(Model("sky-journal"))
            .model("fake")
    };
    let agent = builder().skills_from(&package.0).unwrap().build().unwrap();
    assert_eq!(
        AgentRuntime::new()
            .run(&agent, "What should I write down?")
            .await
            .unwrap()
            .text(),
        "Record the time and sky conditions."
    );

    assert!(matches!(
        builder().skill_dir(package.directory()).unwrap().skills_from(&package.0).unwrap().build(),
        Err(AgentBuildError::DuplicateSkill(name)) if name == "sky-journal"
    ));

    let invalid = package.0.join("broken");
    std::fs::create_dir(&invalid).unwrap();
    std::fs::write(invalid.join("SKILL.md"), "invalid").unwrap();
    assert!(matches!(
        builder().skills_from(&package.0),
        Err(SkillError::Package { path, source })
            if path == invalid && matches!(*source, SkillError::MissingFrontmatter)
    ));
}

#[test]
fn validates_skill_metadata_and_size_before_registration() {
    let package = Package::new("No frontmatter");
    let directory = package.directory();
    let path = directory.join("SKILL.md");
    assert!(matches!(
        Skill::directory(&directory),
        Err(SkillError::MissingFrontmatter)
    ));

    std::fs::write(
        &path,
        "---\nname: other\ndescription: A valid description\n---\n",
    )
    .unwrap();
    assert!(matches!(
        Skill::directory(&directory),
        Err(SkillError::InvalidName)
    ));

    std::fs::write(&path, "---\nname: sky-journal\ndescription: '  '\n---\n").unwrap();
    assert!(matches!(
        Skill::directory(&directory),
        Err(SkillError::InvalidDescription)
    ));

    std::fs::write(path, "x".repeat(64 * 1024 + 1)).unwrap();
    assert!(matches!(
        Skill::directory(directory),
        Err(SkillError::TooLarge)
    ));
}
