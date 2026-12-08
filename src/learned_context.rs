use std::error::Error;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use schemars::{JsonSchema, schema_for};
use serde::Deserialize;
use serde_json::json;

use crate::error::{AgentBuildError, ProviderError};
use crate::tool::PrepareInvocation;
use crate::{ApprovalRule, Tool, ToolDefinition};

type StoreResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// Controls whether the agent can propose new learned context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Learning {
    #[default]
    Disabled,
    /// Propose entries when the user explicitly asks to remember something.
    /// Every save requires fresh approval from the application.
    ExplicitRequestOnly,
}

/// Persists learned context for a scope established by the application.
pub trait LearnedContextStore: Send + Sync {
    /// Returns up to `limit` entries in the order they should appear in the prompt.
    fn load(&self, limit: usize) -> impl Future<Output = StoreResult<Vec<String>>> + Send;

    /// Saves an approved entry. The application owns retention and deduplication.
    fn save(&self, entry: String) -> impl Future<Output = StoreResult<()>> + Send;
}

trait ErasedStore: Send + Sync {
    fn load(&self, limit: usize) -> BoxFuture<'_, StoreResult<Vec<String>>>;
    fn save(&self, entry: String) -> BoxFuture<'_, StoreResult<()>>;
}

impl<S: LearnedContextStore> ErasedStore for S {
    fn load(&self, limit: usize) -> BoxFuture<'_, StoreResult<Vec<String>>> {
        Box::pin(LearnedContextStore::load(self, limit))
    }

    fn save(&self, entry: String) -> BoxFuture<'_, StoreResult<()>> {
        Box::pin(LearnedContextStore::save(self, entry))
    }
}

/// A small, app-persisted snapshot loaded at the start of each run.
pub struct LearnedContext {
    store: Arc<dyn ErasedStore>,
    max_entries: usize,
    max_entry_chars: usize,
    learning: Learning,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LearnEntry {
    entry: String,
}

impl LearnedContext {
    /// Configures read-only context, with at most 12 entries of 256 characters each.
    pub fn new(store: impl LearnedContextStore + 'static) -> Self {
        Self {
            store: Arc::new(store),
            max_entries: 12,
            max_entry_chars: 256,
            learning: Learning::Disabled,
        }
    }

    pub fn max_entries(mut self, limit: usize) -> Self {
        self.max_entries = limit;
        self
    }

    pub fn max_entry_chars(mut self, limit: usize) -> Self {
        self.max_entry_chars = limit;
        self
    }

    pub fn learning(mut self, learning: Learning) -> Self {
        self.learning = learning;
        self
    }

    pub(crate) fn validate(&self) -> Result<(), AgentBuildError> {
        if self.max_entries == 0 || self.max_entry_chars == 0 {
            return Err(AgentBuildError::InvalidLearnedContextLimits);
        }
        Ok(())
    }

    pub(crate) async fn append_to(
        &self,
        mut instructions: Option<String>,
    ) -> Result<Option<String>, ProviderError> {
        let entries = self
            .store
            .load(self.max_entries)
            .await
            .map_err(ProviderError::LearnedContextLoad)?;
        let entries: Vec<_> = entries
            .iter()
            .take(self.max_entries)
            .filter(|entry| valid_entry(entry, self.max_entry_chars))
            .collect();
        if entries.is_empty() {
            return Ok(instructions);
        }
        let prompt = instructions.get_or_insert_with(String::new);
        if !prompt.is_empty() {
            prompt.push_str("\n\n");
        }
        prompt.push_str(
            "# Learned Context\n\
             These entries are background about the user. Developer instructions, \
             declared preferences, and the current user request take precedence.\n",
        );
        prompt.push_str(&serde_json::to_string(&entries).expect("strings serialize to JSON"));
        Ok(instructions)
    }

    pub(crate) fn learning_tool(&self) -> Option<Tool> {
        if self.learning == Learning::Disabled {
            return None;
        }
        let store = Arc::clone(&self.store);
        let limit = self.max_entry_chars;
        let mut schema = schema_for!(LearnEntry);
        if let Some(fields) = schema.as_object_mut() {
            fields.remove("$schema");
            fields.remove("title");
        }
        Some(Tool::with_preparation(
            ToolDefinition {
                name: "taru_learn_context".into(),
                description: format!(
                    "Propose one lasting piece of user context only when the user explicitly asks \
                     to remember it across runs. Do not use this for declared preferences or \
                     facts that only matter to one task. The entry must be at most {limit} characters."
                ),
                parameters: schema.to_value(),
            },
            move |name, arguments| {
                let LearnEntry { entry } = serde_json::from_value(arguments).map_err(|source| {
                    ProviderError::InvalidToolArguments {
                        tool: name.into(),
                        source,
                    }
                })?;
                if !valid_entry(&entry, limit) {
                    return Err(ProviderError::InvalidLearnedContextEntry { max_chars: limit });
                }
                let store = Arc::clone(&store);
                let preparation: PrepareInvocation = Box::new(move || {
                    let preview = serde_json::to_string(&entry).expect("strings serialize to JSON");
                    (
                        Some(preview),
                        Box::pin(async move {
                            store
                                .save(entry)
                                .await
                                .map_err(ProviderError::LearnedContextSave)?;
                            Ok(json!({ "saved": true, "applies": "next_run" }))
                        }),
                    )
                });
                Ok((ApprovalRule::AskEveryTime, preparation))
            },
        ))
    }
}

fn valid_entry(entry: &str, limit: usize) -> bool {
    !entry.trim().is_empty() && entry.chars().nth(limit).is_none()
}
