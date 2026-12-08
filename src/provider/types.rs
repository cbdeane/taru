use std::pin::Pin;

use futures_core::Stream;

use crate::ToolDefinition;
use crate::error::ProviderError;

/// How a provider delivers its response to Taru.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ResponseMode {
    /// Receive events as the provider produces them.
    #[default]
    Streaming,
    /// Read a complete provider response before yielding model events.
    Buffered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

/// An entry in the conversation sent to a provider.
#[derive(Debug, Clone)]
pub enum ConversationItem {
    Message(Message),
    /// A tool invocation requested by the model.
    ToolCall {
        call_id: String,
        name: String,
        arguments: serde_json::Value,
    },
    /// The result returned for a specific tool call.
    ToolResult {
        call_id: String,
        output: serde_json::Value,
    },
}

impl From<Message> for ConversationItem {
    fn from(message: Message) -> Self {
        Self::Message(message)
    }
}

pub struct ModelRequest {
    pub model: String,
    pub instructions: Option<String>,
    pub messages: Vec<ConversationItem>,
    pub tools: Vec<ToolDefinition>,
}

/// Token counts reported by the provider for one model turn.
///
/// `None` means unreported. Cache counts describe input processing and should
/// not be added to `input_tokens` to calculate total usage.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModelUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_write_input_tokens: Option<u64>,
}

pub struct ModelResponse {
    pub text: String,
    turn_usage: Vec<Option<ModelUsage>>,
    summary_usage: Vec<Option<ModelUsage>>,
}

impl ModelResponse {
    pub(crate) fn new(text: String, turn_usage: Vec<Option<ModelUsage>>) -> Self {
        Self {
            text,
            turn_usage,
            summary_usage: Vec::new(),
        }
    }

    pub(crate) fn with_summary_usage(mut self, usage: Vec<Option<ModelUsage>>) -> Self {
        self.summary_usage = usage;
        self
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Provider-reported usage, one entry per completed model turn in order.
    /// A missing entry's counts are unknown, not zero.
    pub fn turn_usage(&self) -> &[Option<ModelUsage>] {
        &self.turn_usage
    }

    /// Usage for summarization calls made during this run, in order.
    pub fn summary_usage(&self) -> &[Option<ModelUsage>] {
        &self.summary_usage
    }
}

/// A complete tool request from a provider, pending runtime validation.
#[derive(Debug, PartialEq)]
pub struct ModelToolCall {
    pub call_id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// An event from a provider's model response.
#[derive(Debug)]
pub enum ModelEvent {
    /// New text to append to the response.
    TextDelta(String),
    /// A fully received call. The runtime still needs to wait for completion.
    ToolCall(ModelToolCall),
    /// The provider confirmed that generation finished successfully.
    Completed,
    /// Successful completion with usage reported by the provider.
    CompletedWithUsage(ModelUsage),
}

/// A provider response that can yield events or fail after opening.
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, ProviderError>> + Send>>;
