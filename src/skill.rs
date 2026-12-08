use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use schemars::{JsonSchema, schema_for};
use serde::Deserialize;
use serde_json::json;

use crate::error::{AgentBuildError, ProviderError};
use crate::tool::PrepareInvocation;
use crate::{ApprovalRule, Tool, ToolDefinition};

const MAX_SKILL_BYTES: u64 = 64 * 1024;

/// A developer-selected Agent Skills package. Taru snapshots its `SKILL.md`
/// during setup and discloses the body to the model only on activation.
#[derive(Clone)]
pub struct Skill {
    metadata: Arc<Metadata>,
    instructions: Arc<str>,
}

#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("Could not read SKILL.md: {0}")]
    Read(#[from] io::Error),
    #[error("Could not scan skills directory `{path}`: {source}")]
    Scan {
        path: std::path::PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Could not load skill package `{path}`: {source}")]
    Package {
        path: std::path::PathBuf,
        #[source]
        source: Box<SkillError>,
    },
    #[error("SKILL.md must be a regular file, not a symlink")]
    NotRegularFile,
    #[error("SKILL.md exceeds 64 KiB")]
    TooLarge,
    #[error("SKILL.md requires YAML frontmatter delimited by `---` lines")]
    MissingFrontmatter,
    #[error("Invalid SKILL.md frontmatter: {0}")]
    Frontmatter(#[from] serde_yaml_ng::Error),
    #[error(
        "Skill name must match its directory and use 1–64 lowercase letters, digits, or single separating hyphens"
    )]
    InvalidName,
    #[error("Skill description must be nonblank and at most 1024 characters")]
    InvalidDescription,
    #[error("Skill compatibility must be nonblank and at most 500 characters")]
    InvalidCompatibility,
}

#[derive(Deserialize)]
struct Metadata {
    name: String,
    description: String,
    compatibility: Option<String>,
}

impl Skill {
    /// Loads and validates `SKILL.md` from an application-selected directory.
    /// Package metadata does not grant tool permissions.
    pub fn directory(path: impl AsRef<Path>) -> Result<Self, SkillError> {
        let path = fs::canonicalize(path)?;
        let entry = path.join("SKILL.md");
        if !fs::symlink_metadata(&entry)?.is_file() {
            return Err(SkillError::NotRegularFile);
        }
        let mut bytes = Vec::new();
        File::open(&entry)?
            .take(MAX_SKILL_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_SKILL_BYTES {
            return Err(SkillError::TooLarge);
        }
        let document = String::from_utf8(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let (frontmatter, instructions) = split_document(&document)?;
        let metadata: Metadata = serde_yaml_ng::from_str(frontmatter)?;
        let name = &metadata.name;
        if name.is_empty()
            || name.chars().nth(64).is_some()
            || name.starts_with('-')
            || name.ends_with('-')
            || name.contains("--")
            || !name
                .chars()
                .all(|c| c.is_lowercase() || c.is_numeric() || c == '-')
            || path.file_name().and_then(|item| item.to_str()) != Some(name)
        {
            return Err(SkillError::InvalidName);
        }
        if !bounded_text(&metadata.description, 1024) {
            return Err(SkillError::InvalidDescription);
        }
        if metadata
            .compatibility
            .as_deref()
            .is_some_and(|text| !bounded_text(text, 500))
        {
            return Err(SkillError::InvalidCompatibility);
        }
        Ok(Self {
            metadata: Arc::new(metadata),
            instructions: Arc::from(instructions),
        })
    }

    pub fn name(&self) -> &str {
        &self.metadata.name
    }

    pub fn description(&self) -> &str {
        &self.metadata.description
    }
}

fn split_document(document: &str) -> Result<(&str, &str), SkillError> {
    let mut lines = document.split_inclusive('\n');
    let opening = lines.next().ok_or(SkillError::MissingFrontmatter)?;
    if opening.trim_end_matches(['\r', '\n']) != "---" {
        return Err(SkillError::MissingFrontmatter);
    }
    let mut offset = opening.len();
    for line in lines {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Ok((
                &document[opening.len()..offset],
                &document[offset + line.len()..],
            ));
        }
        offset += line.len();
    }
    Err(SkillError::MissingFrontmatter)
}

fn bounded_text(text: &str, limit: usize) -> bool {
    !text.trim().is_empty() && text.chars().nth(limit).is_none()
}

pub(crate) fn load_skill_directory(root: &Path) -> Result<Vec<Skill>, SkillError> {
    let scan_error = |source| SkillError::Scan {
        path: root.to_owned(),
        source,
    };
    let mut packages = Vec::new();
    for entry in fs::read_dir(root).map_err(scan_error)? {
        let entry = entry.map_err(scan_error)?;
        if !entry.file_type().map_err(scan_error)?.is_dir() {
            continue;
        }
        let path = entry.path();
        match fs::symlink_metadata(path.join("SKILL.md")) {
            Ok(_) => packages.push(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(SkillError::Scan { path, source }),
        }
    }
    packages.sort();
    packages
        .into_iter()
        .map(|path| {
            Skill::directory(&path).map_err(|source| SkillError::Package {
                path,
                source: Box::new(source),
            })
        })
        .collect()
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Activate {
    /// The exact name of a registered skill.
    name: String,
}

pub(crate) fn activation_tool(skills: Vec<Skill>) -> Result<Option<Tool>, AgentBuildError> {
    if skills.is_empty() {
        return Ok(None);
    }
    let mut registered = BTreeMap::new();
    for skill in skills {
        let name = skill.name().to_owned();
        if registered.insert(name.clone(), skill).is_some() {
            return Err(AgentBuildError::DuplicateSkill(name));
        }
    }
    let catalog: Vec<_> = registered
        .values()
        .map(|skill| json!({ "name": skill.name(), "description": skill.description() }))
        .collect();
    let mut parameters = schema_for!(Activate).to_value();
    if let Some(fields) = parameters.as_object_mut() {
        fields.remove("$schema");
        fields.remove("title");
    }
    Ok(Some(Tool::with_preparation(
        ToolDefinition {
            name: "taru_activate_skill".into(),
            description: format!(
                "Load the instructions for a registered skill by name when it is relevant. \
                 A skill does not grant new tools or permissions. Available skills: {}",
                json!(catalog),
            ),
            parameters,
        },
        move |name, arguments| {
            let Activate { name: skill_name } =
                serde_json::from_value(arguments).map_err(|source| {
                    ProviderError::InvalidToolArguments {
                        tool: name.into(),
                        source,
                    }
                })?;
            let skill = registered
                .get(&skill_name)
                .cloned()
                .ok_or(ProviderError::UnknownSkill(skill_name))?;
            let preparation: PrepareInvocation = Box::new(move || {
                (
                    None,
                    Box::pin(async move {
                        Ok(json!({ "name": skill.name(), "instructions": &*skill.instructions }))
                    }),
                )
            });
            Ok((ApprovalRule::NoReview, preparation))
        },
    )))
}
