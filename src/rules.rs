use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

/// Reusable developer instructions appended to an agent's system prompt.
///
/// Rules guide model behavior and do not grant permissions.
#[derive(Debug, Default, Clone)]
pub struct Ruleset {
    immutable: Arc<[String]>,
}

impl Ruleset {
    pub fn builder() -> RulesetBuilder {
        RulesetBuilder::default()
    }

    pub(crate) fn append_to(&self, mut prompt: Option<String>) -> Option<String> {
        for rule in self.immutable.iter().filter(|rule| !rule.trim().is_empty()) {
            let instructions = prompt.get_or_insert_with(String::new);
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(rule);
        }
        prompt
    }
}

/// Builds an ordered set of immutable rules.
#[derive(Debug, Default)]
pub struct RulesetBuilder {
    immutable: Vec<String>,
}

impl RulesetBuilder {
    /// Adds a developer instruction that the agent cannot edit.
    pub fn immutable(mut self, rule: impl Into<String>) -> Self {
        self.immutable.push(rule.into());
        self
    }

    /// Loads a UTF-8 Markdown file as one immutable rule, preserving its text.
    pub fn immutable_md(self, path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(self.immutable(fs::read_to_string(path)?))
    }

    pub fn build(self) -> Ruleset {
        Ruleset {
            immutable: self.immutable.into(),
        }
    }
}
