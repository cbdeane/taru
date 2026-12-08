extern crate self as taru;

mod agent;
mod approval;
mod blocking;
mod collection;
mod compaction;
pub mod error;
pub mod executor;
mod learned_context;
mod memory;
mod preferences;
pub mod provider;
mod rules;
mod runtime;
mod skill;
mod tool;

pub use agent::{Agent, AgentBuilder};
pub use approval::{
    ApprovalDecision, ApprovalInbox, ApprovalRequest, ApprovalRequestId, ApprovalResponse,
    ApprovalRule, ApprovalSession, ApprovalSessionId, ApprovalSubmitError, ApprovalWait, Remember,
};
pub use compaction::{Compaction, Summarizer};
pub use executor::{
    BoundInput, BundledExecutor, ExecutableTool, ExecutionLimits, ExecutionRequirement, Executor,
    LinuxExecutor, Permission, SandboxProfile,
};
pub use learned_context::{LearnedContext, LearnedContextStore, Learning};
pub use memory::{
    CuratedLookup, CuratedRecord, CuratedStore, Episode, EpisodeSource, EpisodeWriter,
    EpisodicStore, MarkdownMemory, MarkdownMemoryError, Memory, SqliteMemory, SqliteMemoryError,
};
pub use preferences::{
    PreferenceChange, PreferenceDefinition, PreferenceDefinitionError, PreferenceDefinitions,
    PreferenceDefinitionsBuilder, PreferenceEdit, PreferenceKind, PreferenceSource,
    PreferenceStore, PreferenceValues, Preferences,
};
pub use provider::ResponseMode;
pub use rules::{Ruleset, RulesetBuilder};
pub use runtime::{
    AgentEvent, AgentRuntime, RunEventSubscription, RunEventsLagged, RunHandle, RunId, RunLimits,
    RunStatus, RunStatusSubscription,
};
pub use skill::{Skill, SkillError};
pub use taru_macros::tool;
pub use tool::{
    Tool, ToolCatalog, ToolCatalogBuilder, ToolDefinition, ToolDiscovery, ToolRegistrationOptions,
    ToolSet, ToolSetBuilder,
};

/// Helpers for registering native tools.
pub mod tools {
    pub use taru_macros::register_tool as tool;
}

#[doc(hidden)]
pub mod __private {
    pub use crate::tool::PrepareInvocation;
    pub use schemars;
    pub use serde;
    pub use serde_json;
}
