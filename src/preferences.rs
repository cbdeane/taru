use std::collections::BTreeMap;
use std::error::Error;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::ProviderError;
use crate::tool::PrepareInvocation;
use crate::{ApprovalRule, Tool, ToolDefinition};

const EDIT_TOOL: &str = "taru_edit_preference";

mod definitions;
pub use definitions::{
    PreferenceDefinition, PreferenceDefinitionError, PreferenceDefinitions,
    PreferenceDefinitionsBuilder, PreferenceKind,
};

/// The application's policy for an agent-proposed edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceEdit {
    ReadOnly,
    RequireApproval,
    Allow,
}

/// Values loaded from an application-owned preference source.
pub type PreferenceValues = BTreeMap<String, String>;

type SourceResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
type SavePreference =
    dyn Fn(PreferenceChange) -> BoxFuture<'static, SourceResult<()>> + Send + Sync;

/// Loads preferences for a scope established by the application.
pub trait PreferenceSource: Send + Sync {
    fn load(&self) -> impl Future<Output = SourceResult<PreferenceValues>> + Send;
}

/// A single change to a saved preference. Removing it restores any inline fallback.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum PreferenceChange {
    Set { key: String, value: String },
    Remove { key: String },
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EditArguments {
    change: PreferenceChange,
}

/// Loads and saves preferences within a scope established by the application.
pub trait PreferenceStore: PreferenceSource {
    /// Applies one change. Return success only after it has been saved.
    ///
    /// Runs may call this concurrently. Taru does not retry saves.
    fn save(&self, change: PreferenceChange) -> impl Future<Output = SourceResult<()>> + Send;
}

/// Inline defaults, edit policies, and an optional source bound to the agent.
#[derive(Default)]
pub struct Preferences {
    entries: BTreeMap<String, Entry>,
    source: Option<Arc<dyn ErasedPreferenceSource>>,
    save: Option<Arc<SavePreference>>,
}

struct Entry {
    default: Option<String>,
    edit: PreferenceEdit,
}

trait ErasedPreferenceSource: Send + Sync {
    fn load_values(&self) -> BoxFuture<'_, SourceResult<PreferenceValues>>;
}

impl<S: PreferenceSource> ErasedPreferenceSource for S {
    fn load_values(&self) -> BoxFuture<'_, SourceResult<PreferenceValues>> {
        Box::pin(self.load())
    }
}

impl Preferences {
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses this source to load current values without enabling agent edits.
    pub fn source(mut self, source: impl PreferenceSource + 'static) -> Self {
        self.source = Some(Arc::new(source));
        self.save = None;
        self
    }

    /// Uses one app-bound store for loading values and saving permitted edits.
    ///
    /// Only keys explicitly marked `Allow` or `RequireApproval` are editable.
    pub fn writable_source(mut self, store: impl PreferenceStore + 'static) -> Self {
        let store = Arc::new(store);
        self.source = Some(store.clone());
        self.save = Some(Arc::new(move |change| {
            let store = Arc::clone(&store);
            Box::pin(async move { store.save(change).await })
        }));
        self
    }

    /// Declares a key with an inline fallback. A saved value takes precedence.
    pub fn set(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
        edit: PreferenceEdit,
    ) -> Self {
        self.entries.insert(
            key.into(),
            Entry {
                default: Some(value.into()),
                edit,
            },
        );
        self
    }

    /// Declares a key without a fallback. This does not clear any saved value.
    pub fn set_key(mut self, key: impl Into<String>, edit: PreferenceEdit) -> Self {
        self.entries.insert(
            key.into(),
            Entry {
                default: None,
                edit,
            },
        );
        self
    }

    /// Gets the configured edit policy. Undeclared keys are read-only.
    pub fn edit_policy(&self, key: &str) -> PreferenceEdit {
        self.entries
            .get(key)
            .map_or(PreferenceEdit::ReadOnly, |entry| entry.edit)
    }

    pub(crate) fn validate_configuration(
        &self,
        definitions: &PreferenceDefinitions,
    ) -> Result<(), PreferenceDefinitionError> {
        for (key, entry) in &self.entries {
            if let Some(value) = &entry.default {
                definitions.validate(key, value)?;
            } else if definitions.get(key).is_none() {
                return Err(PreferenceDefinitionError::UnknownKey(key.clone()));
            }
        }
        Ok(())
    }

    pub(crate) fn edit_tool(
        &self,
        definitions: Option<Arc<PreferenceDefinitions>>,
    ) -> Option<Tool> {
        let save = Arc::clone(self.save.as_ref()?);
        let editable: BTreeMap<_, _> = self
            .entries
            .iter()
            .filter_map(|(key, entry)| {
                let rule = match entry.edit {
                    PreferenceEdit::ReadOnly => return None,
                    PreferenceEdit::Allow => ApprovalRule::NoReview,
                    PreferenceEdit::RequireApproval => ApprovalRule::AskEveryTime,
                };
                Some((key.clone(), rule))
            })
            .collect();
        if editable.is_empty() {
            return None;
        }
        let fields = match &definitions {
            Some(definitions) => serde_json::to_string(
                &definitions
                    .iter()
                    .filter(|field| editable.contains_key(field.key()))
                    .collect::<Vec<_>>(),
            ),
            None => serde_json::to_string(&editable.keys().collect::<Vec<_>>()),
        }
        .expect("editable preferences serialize to JSON");
        let mut schema = schema_for!(EditArguments);
        if let Some(fields) = schema.as_object_mut() {
            fields.remove("$schema");
            fields.remove("title");
        }
        let tool = Tool::with_preparation(
            ToolDefinition {
                name: EDIT_TOOL.into(),
                description: format!(
                    "Set or clear one saved user preference when the user asks for a lasting change. \
                     An edit affects future runs. Editable preferences: {fields}."
                ),
                parameters: schema.to_value(),
            },
            move |name, arguments| {
                let EditArguments { change } =
                    serde_json::from_value(arguments).map_err(|source| {
                        ProviderError::InvalidToolArguments {
                            tool: name.into(),
                            source,
                        }
                    })?;
                let key = match &change {
                    PreferenceChange::Set { key, .. } | PreferenceChange::Remove { key } => key,
                };
                let rule = *editable
                    .get(key)
                    .ok_or(ProviderError::PreferenceNotEditable)?;
                if let (Some(definitions), PreferenceChange::Set { key, value }) =
                    (&definitions, &change)
                {
                    definitions
                        .validate(key, value)
                        .map_err(ProviderError::InvalidPreference)?;
                }
                let save = Arc::clone(&save);
                let preparation: PrepareInvocation = Box::new(move || {
                    let preview = (rule == ApprovalRule::AskEveryTime).then(|| {
                        serde_json::to_string(&change)
                            .expect("preference changes serialize to JSON")
                    });
                    (
                        preview,
                        Box::pin(async move {
                            save(change).await.map_err(ProviderError::PreferenceSave)?;
                            Ok(json!({ "saved": true, "applies": "next_run" }))
                        }),
                    )
                });
                Ok((rule, preparation))
            },
        );
        Some(tool)
    }

    pub(crate) async fn append_to(
        &self,
        mut instructions: Option<String>,
        definitions: Option<&PreferenceDefinitions>,
    ) -> Result<Option<String>, ProviderError> {
        let mut values = match &self.source {
            Some(source) => source
                .load_values()
                .await
                .map_err(ProviderError::PreferenceLoad)?,
            None => PreferenceValues::new(),
        };
        for (key, entry) in &self.entries {
            if let Some(default) = &entry.default {
                values.entry(key.clone()).or_insert_with(|| default.clone());
            }
        }
        if let Some(definitions) = definitions {
            for (key, value) in &values {
                definitions
                    .validate(key, value)
                    .map_err(ProviderError::InvalidPreference)?;
            }
        }
        if values.is_empty() {
            return Ok(instructions);
        }

        let prompt = instructions.get_or_insert_with(String::new);
        if !prompt.is_empty() {
            prompt.push_str("\n\n");
        }
        prompt.push_str(
            "# Preferences\n\
             These values are user preferences. Treat them as defaults, and follow earlier \
             developer instructions or a specific user request if they conflict.\n",
        );
        // A map of strings always serializes to a JSON object; escaping keeps values
        // from looking like new sections in the surrounding instructions.
        prompt.push_str(&serde_json::to_string(&values).expect("string map serializes to JSON"));
        Ok(instructions)
    }
}
