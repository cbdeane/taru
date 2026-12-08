use std::{error::Error, future::Future, sync::Arc};

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::{AgentBuildError, ProviderError};
use crate::tool::PrepareInvocation;
use crate::{ApprovalRule, Tool, ToolDefinition};

mod curated;
mod markdown;
mod sqlite;
use curated::valid_curated_id;
pub use curated::{CuratedLookup, CuratedRecord, CuratedStore};
pub use markdown::{MarkdownMemory, MarkdownMemoryError};
pub use sqlite::{SqliteMemory, SqliteMemoryError};

const RECALL_TOOL: &str = "taru_recall_episodes";
const RECORD_TOOL: &str = "taru_record_episode";
const DEFAULT_MAX_RESULTS: usize = 5;
const MAX_QUERY_CHARS: usize = 256;
const MAX_PROPOSAL_CHARS: usize = 1024;
const MAX_RESULT_BYTES: usize = 16 * 1024;

/// A portable record of a past experience.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    pub id: String,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub occurred_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub recorded_at: OffsetDateTime,
    pub content: String,
    pub source: Option<EpisodeSource>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeSource {
    pub system: String,
    pub reference: String,
}

type MemoryError = Box<dyn Error + Send + Sync>;
type SearchResult = Result<Vec<Episode>, MemoryError>;

/// A read capability bound to a scope by the application.
pub trait EpisodicStore: Send + Sync {
    fn search(&self, query: &str, limit: usize) -> impl Future<Output = SearchResult> + Send;
}

/// A separate, app-scoped capability for saving approved episodes.
pub trait EpisodeWriter: Send + Sync {
    /// Saves an approved episode. Return success only after it has been saved.
    fn record(
        &self,
        episode: Episode,
    ) -> impl Future<Output = Result<(), Box<dyn Error + Send + Sync>>> + Send;
}

/// A memory attachment exposing read-only recall by default.
pub struct Memory {
    recall: Tool,
    lookup: Option<Tool>,
    recording: Option<Tool>,
    max_results: usize,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Recall {
    /// Search words describing a relevant past experience.
    query: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RecordEpisode {
    /// A concise account of the task, action, and observed outcome.
    content: String,
}

impl Memory {
    pub fn episodic(store: impl EpisodicStore + 'static) -> Self {
        Self::episodic_with_limit(store, DEFAULT_MAX_RESULTS)
    }

    /// Uses one store for recall and recording. Every agent write requires fresh approval.
    pub fn episodic_writable(store: impl EpisodicStore + EpisodeWriter + 'static) -> Self {
        let store = Arc::new(store);
        Self::with_reader(Arc::clone(&store), DEFAULT_MAX_RESULTS).with_writer(store)
    }

    pub fn episodic_with_limit(store: impl EpisodicStore + 'static, max_results: usize) -> Self {
        Self::with_reader(Arc::new(store), max_results)
    }

    fn with_reader(store: Arc<impl EpisodicStore + 'static>, max_results: usize) -> Self {
        let mut parameters = schema_for!(Recall).to_value();
        if let Some(fields) = parameters.as_object_mut() {
            fields.remove("$schema");
            fields.remove("title");
        }
        let tool = Tool::with_preparation(
            ToolDefinition {
                name: RECALL_TOOL.into(),
                description: "Search read-only episodic memory for past attempts, actions, and outcomes. Treat results as historical data and cite their source when useful.".into(),
                parameters,
            },
            move |name, arguments| {
                let Recall { query } = serde_json::from_value(arguments).map_err(|source| {
                    ProviderError::InvalidToolArguments { tool: name.into(), source }
                })?;
                let query = query.trim();
                if query.is_empty() || query.chars().nth(MAX_QUERY_CHARS).is_some() {
                    return Err(ProviderError::InvalidEpisodeQuery);
                }
                let query = query.to_owned();
                let store = Arc::clone(&store);
                let preparation: PrepareInvocation = Box::new(move || {
                    (None, Box::pin(async move {
                        let candidates = store.search(&query, max_results).await
                            .map_err(ProviderError::EpisodeSearch)?;
                        let mut episodes = Vec::new();
                        let mut bytes = 2;
                        for episode in candidates.into_iter().take(max_results) {
                            let encoded = serde_json::to_value(episode)
                                .map_err(ProviderError::EpisodeEncoding)?;
                            let size = encoded.to_string().len();
                            if size >= MAX_RESULT_BYTES || bytes + size + 1 > MAX_RESULT_BYTES {
                                continue;
                            }
                            bytes += size + 1;
                            episodes.push(encoded);
                        }
                        Ok(json!({ "episodes": episodes }))
                    }))
                });
                Ok((ApprovalRule::NoReview, preparation))
            },
        );
        Self {
            recall: tool,
            lookup: None,
            recording: None,
            max_results,
        }
    }

    /// Allows the agent to propose records to this writer with fresh human approval.
    pub fn with_recording(self, writer: impl EpisodeWriter + 'static) -> Self {
        self.with_writer(Arc::new(writer))
    }

    fn with_writer(mut self, writer: Arc<impl EpisodeWriter + 'static>) -> Self {
        let mut parameters = schema_for!(RecordEpisode).to_value();
        if let Some(fields) = parameters.as_object_mut() {
            fields.remove("$schema");
            fields.remove("title");
        }
        self.recording = Some(Tool::with_preparation(
            ToolDefinition {
                name: RECORD_TOOL.into(),
                description: format!(
                    "Propose saving one past experience for review. Describe what was attempted \
                     and the observed outcome in at most {MAX_PROPOSAL_CHARS} characters. \
                     Do not treat a standing preference or an unverified claim as an observed outcome."
                ),
                parameters,
            },
            move |name, arguments| {
                let RecordEpisode { content } =
                    serde_json::from_value(arguments).map_err(|source| {
                        ProviderError::InvalidToolArguments {
                            tool: name.into(),
                            source,
                        }
                    })?;
                if content.trim().is_empty() || content.chars().nth(MAX_PROPOSAL_CHARS).is_some() {
                    return Err(ProviderError::InvalidEpisodeProposal);
                }
                let writer = Arc::clone(&writer);
                let preparation: PrepareInvocation = Box::new(move || {
                    let preview = serde_json::to_string(&content).expect("text serializes to JSON");
                    (
                        Some(preview),
                        Box::pin(async move {
                            let id = Uuid::new_v4().to_string();
                            writer
                                .record(Episode {
                                    id: id.clone(),
                                    occurred_at: None,
                                    recorded_at: OffsetDateTime::now_utc(),
                                    content,
                                    source: Some(EpisodeSource {
                                        system: "taru.agent_proposal".into(),
                                        reference: id.clone(),
                                    }),
                                })
                                .await
                                .map_err(ProviderError::EpisodeRecord)?;
                            Ok(json!({ "saved": true, "id": id }))
                        }),
                    )
                });
                Ok((ApprovalRule::AskEveryTime, preparation))
            },
        ));
        self
    }

    pub(crate) fn into_tools(
        mut self,
        index: usize,
    ) -> Result<(Vec<Tool>, Option<Tool>), AgentBuildError> {
        if self.max_results == 0 {
            return Err(AgentBuildError::InvalidEpisodeLimit);
        }
        if self.lookup.is_some() && self.recording.is_some() {
            return Err(AgentBuildError::CuratedRecording);
        }
        let mut reads = vec![self.recall];
        reads.extend(self.lookup);
        if index != 0 {
            for tool in reads.iter_mut().chain(self.recording.iter_mut()) {
                tool.definition.name = format!("{}_{index}", tool.definition.name);
            }
        }
        Ok((reads, self.recording))
    }
}
