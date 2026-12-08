use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use uuid::Uuid;

use crate::error::AgentBuildError;
use crate::executor::ExecutionRequirement;
use crate::provider::{ErasedProvider, Provider, ResponseMode};
use crate::skill::{SkillError, activation_tool, load_skill_directory};
use crate::tool::registry::{ToolRegistration, ToolRegistry};
use crate::{
    Compaction, LearnedContext, Memory, PreferenceDefinitions, Preferences, Ruleset, Skill, Tool,
    ToolCatalog, ToolDiscovery, ToolRegistrationOptions, ToolSet,
};

/// Reusable configuration for an agent.
pub struct Agent {
    pub(crate) config: Arc<AgentConfig>,
}

pub(crate) struct AgentConfig {
    pub(crate) approval_identity: Uuid,
    pub(crate) provider: Box<dyn ErasedProvider>,
    pub(crate) model: String,
    pub(crate) system_prompt: Option<String>,
    pub(crate) preferences: Preferences,
    pub(crate) preference_definitions: Option<Arc<PreferenceDefinitions>>,
    pub(crate) learned_context: Option<LearnedContext>,
    pub(crate) shell_profile: Option<String>,
    pub(crate) shell_requirements: Vec<ExecutionRequirement>,
    pub(crate) recall_tools: Vec<String>,
    pub(crate) response_mode: ResponseMode,
    pub(crate) compaction: Compaction,
    pub(crate) tools: ToolRegistry,
}

impl Agent {
    pub fn builder() -> AgentBuilder {
        AgentBuilder::default()
    }
}

/// Builds an agent with a provider, a model name, and optional instructions.
#[derive(Default)]
pub struct AgentBuilder {
    provider: Option<Box<dyn ErasedProvider>>,
    model: Option<String>,
    system_prompt: Option<String>,
    rules: Ruleset,
    preferences: Preferences,
    preference_definitions: Option<PreferenceDefinitions>,
    learned_context: Option<LearnedContext>,
    memories: Vec<Memory>,
    skills: Vec<Skill>,
    shell_profile: Option<String>,
    shell_requirements: Vec<ExecutionRequirement>,
    response_mode: ResponseMode,
    compaction: Compaction,
    tools: Vec<(ToolRegistration, ToolRegistrationOptions)>,
}

impl AgentBuilder {
    pub fn provider(mut self, provider: impl Provider + 'static) -> Self {
        self.provider = Some(Box::new(provider));
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// Loads the system prompt from a UTF-8 Markdown file, preserving its text.
    pub fn system_prompt_md(self, path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(self.system_prompt(fs::read_to_string(path)?))
    }

    /// Sets the reusable instructions appended after the system prompt.
    pub fn rules(mut self, rules: Ruleset) -> Self {
        self.rules = rules;
        self
    }

    /// Configures preferences to load and include on each run of this agent.
    pub fn preferences(mut self, preferences: Preferences) -> Self {
        self.preferences = preferences;
        self
    }

    /// Validates all configured and loaded preferences against these definitions.
    pub fn preference_definitions(mut self, definitions: PreferenceDefinitions) -> Self {
        self.preference_definitions = Some(definitions);
        self
    }

    /// Includes a bounded snapshot of app-persisted learned context on each run.
    pub fn learned_context(mut self, context: LearnedContext) -> Self {
        self.learned_context = Some(context);
        self
    }

    /// Adds one read-only memory attachment.
    pub fn memory(mut self, memory: Memory) -> Self {
        self.memories.push(memory);
        self
    }

    /// Registers an Agent Skills package for on-demand activation.
    pub fn skill(mut self, skill: Skill) -> Self {
        self.skills.push(skill);
        self
    }

    /// Registers one package from a directory containing `SKILL.md`.
    pub fn skill_dir(self, path: impl AsRef<Path>) -> Result<Self, SkillError> {
        Ok(self.skill(Skill::directory(path)?))
    }

    /// Registers packages found in the immediate subdirectories of `root`.
    pub fn skills_from(mut self, root: impl AsRef<Path>) -> Result<Self, SkillError> {
        self.skills.extend(load_skill_directory(root.as_ref())?);
        Ok(self)
    }

    /// Enables the shell tool using a profile authorized by the runtime's executor.
    pub fn shell(self, profile: impl Into<String>) -> Self {
        self.shell_with_requirements(profile, [])
    }

    /// Enables the shell and requires the selected profile to enforce these properties.
    pub fn shell_with_requirements(
        mut self,
        profile: impl Into<String>,
        requirements: impl IntoIterator<Item = ExecutionRequirement>,
    ) -> Self {
        self.shell_profile = Some(profile.into());
        self.shell_requirements = requirements.into_iter().collect();
        self
    }

    /// Selects how the provider delivers responses. Defaults to streaming.
    pub fn response_mode(mut self, mode: ResponseMode) -> Self {
        self.response_mode = mode;
        self
    }

    /// Opts this agent into a context compaction strategy.
    pub fn compaction(mut self, compaction: Compaction) -> Self {
        self.compaction = compaction;
        self
    }

    /// Registers one tool with the chosen exposure mode.
    pub fn tool(mut self, tool: Tool, options: impl Into<ToolRegistrationOptions>) -> Self {
        self.tools
            .push((ToolRegistration::Tool(tool), options.into()));
        self
    }

    /// Registers a group of tools with one exposure mode.
    pub fn tool_set(mut self, set: ToolSet, options: impl Into<ToolRegistrationOptions>) -> Self {
        self.tools
            .push((ToolRegistration::Set(set), options.into()));
        self
    }

    /// Registers a catalog of tool sets with one exposure mode.
    pub fn tool_catalog(
        mut self,
        catalog: ToolCatalog,
        options: impl Into<ToolRegistrationOptions>,
    ) -> Self {
        self.tools
            .push((ToolRegistration::Catalog(catalog), options.into()));
        self
    }

    pub fn build(self) -> Result<Agent, AgentBuildError> {
        let provider = self.provider.ok_or(AgentBuildError::MissingProvider)?;
        let model = self
            .model
            .filter(|name| !name.trim().is_empty())
            .ok_or(AgentBuildError::MissingModel)?;
        self.compaction.validate()?;
        if let Some(definitions) = &self.preference_definitions {
            self.preferences.validate_configuration(definitions)?;
        }
        let preference_definitions = self.preference_definitions.map(Arc::new);
        let mut tools = self.tools;
        if let Some(profile) = &self.shell_profile {
            if !crate::tool::valid_name(profile) {
                return Err(AgentBuildError::InvalidShellProfile);
            }
            for name in [
                crate::executor::SHELL_TOOL,
                crate::executor::PUBLISH_TOOL,
                crate::executor::DOWNLOAD_TOOL,
                crate::executor::APPLY_TOOL,
            ] {
                if tools.iter().any(|(tool, _)| tool.name() == name) {
                    return Err(AgentBuildError::ReservedToolName(name.into()));
                }
            }
        }
        if let Some(tool) = activation_tool(self.skills)? {
            tools.push((ToolRegistration::Tool(tool), ToolDiscovery::Eager.into()));
        }
        if let Some(tool) = self.preferences.edit_tool(preference_definitions.clone()) {
            tools.push((ToolRegistration::Tool(tool), ToolDiscovery::Eager.into()));
        }
        if let Some(context) = &self.learned_context {
            context.validate()?;
            if let Some(tool) = context.learning_tool() {
                tools.push((ToolRegistration::Tool(tool), ToolDiscovery::Eager.into()));
            }
        }
        let mut recall_tools = Vec::new();
        for (index, memory) in self.memories.into_iter().enumerate() {
            let (reads, recording) = memory.into_tools(index)?;
            for read in reads {
                recall_tools.push(read.definition.name.clone());
                tools.push((ToolRegistration::Tool(read), ToolDiscovery::Eager.into()));
            }
            if let Some(tool) = recording {
                tools.push((ToolRegistration::Tool(tool), ToolDiscovery::Eager.into()));
            }
        }
        Ok(Agent {
            config: Arc::new(AgentConfig {
                approval_identity: Uuid::new_v4(),
                provider,
                model,
                system_prompt: self.rules.append_to(self.system_prompt),
                preferences: self.preferences,
                preference_definitions,
                learned_context: self.learned_context,
                shell_profile: self.shell_profile,
                shell_requirements: self.shell_requirements,
                recall_tools,
                response_mode: self.response_mode,
                compaction: self.compaction,
                tools: ToolRegistry::bind(tools)?,
            }),
        })
    }
}
