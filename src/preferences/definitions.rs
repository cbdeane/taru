use std::collections::HashSet;

use serde::Serialize;

/// The values accepted for a declared preference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PreferenceKind {
    Choice { values: Vec<String> },
    Text { max_chars: usize },
}

/// One developer-defined preference field.
#[derive(Debug, Clone, Serialize)]
pub struct PreferenceDefinition {
    key: String,
    kind: PreferenceKind,
}

impl PreferenceDefinition {
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn kind(&self) -> &PreferenceKind {
        &self.kind
    }
}

/// An ordered set of preference definitions with exact-key validation.
#[derive(Debug, Clone)]
pub struct PreferenceDefinitions(Vec<PreferenceDefinition>);

#[derive(Debug, Default)]
pub struct PreferenceDefinitionsBuilder(Vec<PreferenceDefinition>);

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PreferenceDefinitionError {
    #[error("Preference keys must not be blank")]
    BlankKey,
    #[error("Duplicate preference definition for `{0}`")]
    DuplicateKey(String),
    #[error("Preference `{0}` requires at least one distinct choice")]
    InvalidChoices(String),
    #[error("Preference `{0}` requires a positive text length limit")]
    InvalidTextLimit(String),
    #[error("Preference `{0}` is not defined")]
    UnknownKey(String),
    #[error("Preference `{0}` must be one of its declared choices")]
    InvalidChoice(String),
    #[error("Preference `{key}` exceeds its limit of {max_chars} characters")]
    TextTooLong { key: String, max_chars: usize },
}

impl PreferenceDefinitions {
    pub fn builder() -> PreferenceDefinitionsBuilder {
        PreferenceDefinitionsBuilder::default()
    }

    pub fn iter(&self) -> impl Iterator<Item = &PreferenceDefinition> {
        self.0.iter()
    }

    pub fn get(&self, key: &str) -> Option<&PreferenceDefinition> {
        self.iter().find(|field| field.key == key)
    }

    /// Validates an exact key and value. Values are never coerced or truncated.
    pub fn validate(&self, key: &str, value: &str) -> Result<(), PreferenceDefinitionError> {
        let field = self
            .get(key)
            .ok_or_else(|| PreferenceDefinitionError::UnknownKey(key.into()))?;
        match field.kind() {
            PreferenceKind::Choice { values } if !values.iter().any(|choice| choice == value) => {
                Err(PreferenceDefinitionError::InvalidChoice(key.into()))
            }
            PreferenceKind::Text { max_chars } if value.chars().count() > *max_chars => {
                Err(PreferenceDefinitionError::TextTooLong {
                    key: key.into(),
                    max_chars: *max_chars,
                })
            }
            _ => Ok(()),
        }
    }
}

impl PreferenceDefinitionsBuilder {
    pub fn choice(
        mut self,
        key: impl Into<String>,
        values: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.0.push(PreferenceDefinition {
            key: key.into(),
            kind: PreferenceKind::Choice {
                values: values.into_iter().map(Into::into).collect(),
            },
        });
        self
    }

    pub fn text(mut self, key: impl Into<String>, max_chars: usize) -> Self {
        self.0.push(PreferenceDefinition {
            key: key.into(),
            kind: PreferenceKind::Text { max_chars },
        });
        self
    }

    pub fn build(self) -> Result<PreferenceDefinitions, PreferenceDefinitionError> {
        let mut keys = HashSet::new();
        for field in &self.0 {
            let key = field.key();
            if key.trim().is_empty() {
                return Err(PreferenceDefinitionError::BlankKey);
            }
            if !keys.insert(key) {
                return Err(PreferenceDefinitionError::DuplicateKey(key.into()));
            }
            match field.kind() {
                PreferenceKind::Choice { values }
                    if values.is_empty()
                        || values.iter().collect::<HashSet<_>>().len() != values.len() =>
                {
                    return Err(PreferenceDefinitionError::InvalidChoices(key.into()));
                }
                PreferenceKind::Text { max_chars: 0 } => {
                    return Err(PreferenceDefinitionError::InvalidTextLimit(key.into()));
                }
                _ => {}
            }
        }
        Ok(PreferenceDefinitions(self.0))
    }
}
