use std::borrow::Cow;
use std::collections::HashMap;

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ToolDefinition;
use crate::error::ProviderError;

pub(super) const DISCOVERY_NAME: &str = "taru_discover_tools";
const PAGE_SIZE: usize = 16;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DiscoveryKind {
    Tool,
    ToolSet,
    ToolCatalog,
}

#[derive(Serialize)]
pub(super) struct DiscoveryEntry {
    path: String,
    description: String,
    kind: DiscoveryKind,
    #[serde(skip)]
    callable: Option<(String, usize)>,
    #[serde(skip)]
    search_path: String,
    #[serde(skip)]
    search_description: String,
}

impl DiscoveryEntry {
    pub(super) fn group(path: String, description: &str, kind: DiscoveryKind) -> Self {
        let description: String = description.chars().take(160).collect();
        Self {
            search_path: path.to_lowercase(),
            search_description: description.to_lowercase(),
            path,
            description,
            kind,
            callable: None,
        }
    }

    pub(super) fn tool(path: String, description: &str, callable: String, index: usize) -> Self {
        let mut entry = Self::group(path, description, DiscoveryKind::Tool);
        entry.callable = Some((callable, index));
        entry
    }

    fn parent(&self) -> Option<&str> {
        self.path.rsplit_once('.').map(|(parent, _)| parent)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Action {
    List,
    Search,
    Select,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DiscoveryRequest {
    /// List a group, search descriptions and paths, or select a tool for the next turn.
    action: Action,
    /// Exact group path for list (omit to list roots), or exact tool path for select.
    path: Option<String>,
    /// Case-insensitive search phrase for search.
    query: Option<String>,
    /// Optional pagination offset for list and search.
    offset: Option<usize>,
}

impl DiscoveryRequest {
    pub(super) fn parse(arguments: Value) -> Result<Self, ProviderError> {
        if !arguments.is_object() {
            return Err(ProviderError::ToolArgumentsNotObject {
                tool: DISCOVERY_NAME.into(),
            });
        }
        serde_json::from_value(arguments).map_err(|source| ProviderError::InvalidToolArguments {
            tool: DISCOVERY_NAME.into(),
            source,
        })
    }
}

pub(super) struct Discovery {
    pub(super) definition: ToolDefinition,
    entries: Vec<DiscoveryEntry>,
    by_path: HashMap<String, usize>,
    children: HashMap<String, Vec<usize>>,
}

impl Discovery {
    pub(super) fn new(entries: Vec<DiscoveryEntry>) -> Option<Self> {
        if entries.is_empty() {
            return None;
        }
        let mut parameters = schema_for!(DiscoveryRequest).to_value();
        if let Some(fields) = parameters.as_object_mut() {
            fields.remove("$schema");
            fields.remove("title");
        }
        let mut description = String::from(
            "Discover registered lazy tools. List root entries or a group, search by phrase, then select an exact tool path to expose its callable schema on the next turn.",
        );
        for entry in entries
            .iter()
            .filter(|entry| entry.parent().is_none())
            .take(2)
        {
            let short: String = entry.description.chars().take(40).collect();
            description.push_str(&format!(" {}: {short}.", entry.path));
        }
        let mut by_path = HashMap::new();
        let mut children: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, entry) in entries.iter().enumerate() {
            by_path.insert(entry.path.clone(), index);
            // Empty string denotes roots; valid registered paths cannot be empty.
            children
                .entry(entry.parent().unwrap_or_default().to_owned())
                .or_default()
                .push(index);
        }
        Some(Self {
            definition: ToolDefinition {
                name: DISCOVERY_NAME.into(),
                description,
                parameters,
            },
            entries,
            by_path,
            children,
        })
    }

    pub(super) fn execute(
        &self,
        request: DiscoveryRequest,
        exposed: &mut Cow<'_, [usize]>,
    ) -> Value {
        let offset = request.offset.unwrap_or_default();
        match request.action {
            Action::List => {
                let path = request.path.as_deref();
                if let Some(path) = path
                    && !self
                        .by_path
                        .get(path)
                        .is_some_and(|&index| self.entries[index].callable.is_none())
                {
                    return json!({ "error": "Unknown lazy tool group; list roots to browse available paths." });
                }
                page(
                    self.children
                        .get(path.unwrap_or_default())
                        .into_iter()
                        .flatten()
                        .map(|&index| &self.entries[index]),
                    offset,
                )
            }
            Action::Search => {
                let Some(query) = request
                    .query
                    .as_deref()
                    .map(str::trim)
                    .filter(|query| !query.is_empty())
                else {
                    return json!({ "error": "Search requires a non-empty query." });
                };
                let query = query.to_lowercase();
                page(
                    self.entries.iter().filter(|entry| {
                        entry.search_path.contains(&query)
                            || entry.search_description.contains(&query)
                    }),
                    offset,
                )
            }
            Action::Select => {
                let selection = request
                    .path
                    .as_deref()
                    .and_then(|path| self.by_path.get(path))
                    .map(|&index| &self.entries[index]);
                let Some((entry, (name, index))) =
                    selection.and_then(|entry| entry.callable.as_ref().map(|name| (entry, name)))
                else {
                    return json!({ "error": "Unknown lazy tool path; list or search for a tool to select." });
                };
                if let Err(position) = exposed.binary_search(index) {
                    exposed.to_mut().insert(position, *index);
                }
                json!({ "path": entry.path, "name": name, "available": "next_turn" })
            }
        }
    }
}

fn page<'a>(entries: impl Iterator<Item = &'a DiscoveryEntry>, offset: usize) -> Value {
    let mut entries = entries.skip(offset);
    let results: Vec<_> = entries.by_ref().take(PAGE_SIZE).collect();
    let next_offset = entries.next().and_then(|_| offset.checked_add(PAGE_SIZE));
    json!({ "entries": results, "next_offset": next_offset })
}
