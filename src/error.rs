use thiserror::Error;

#[derive(Debug, Error)]
pub enum AgentBuildError {
    #[error(
        "Invalid executor profile `{0}`: use 1–64 ASCII letters, digits, underscores, or hyphens"
    )]
    InvalidToolProfile(String),

    #[error("In-process tool `{0}` cannot use a confined registration")]
    NativeToolCannotBeConfined(String),

    #[error("Executable tool `{0}` requires a confined registration")]
    ExecutableToolRequiresProfile(String),

    #[error("Invalid shell profile: use 1–64 ASCII letters, digits, underscores, or hyphens")]
    InvalidShellProfile,

    #[error("Skill `{0}` is registered more than once")]
    DuplicateSkill(String),

    #[error("Episode recording can only be attached to episodic memory")]
    CuratedRecording,

    #[error("Episodic recall must allow at least one result")]
    InvalidEpisodeLimit,

    #[error("Learned context entry count and character limits must be positive")]
    InvalidLearnedContextLimits,

    #[error("Invalid agent preference: {0}")]
    InvalidPreference(#[from] crate::PreferenceDefinitionError),

    #[error("An agent requires a provider")]
    MissingProvider,

    #[error("An agent requires a non-blank model name")]
    MissingModel,

    #[error("The input token budget must be greater than zero")]
    InvalidContextBudget,

    #[error("The sliding window must retain at least one model turn")]
    InvalidSlidingWindow,

    #[error(
        "Summarization requires a non-blank model, positive budgets and retention, and a trigger no higher than the main input budget"
    )]
    InvalidSummarizer,

    #[error("Tool `{0}` is registered more than once")]
    DuplicateTool(String),

    #[error("Invalid tool name `{0}`: use 1–64 ASCII letters, digits, underscores, or hyphens")]
    InvalidToolName(String),

    #[error("Invalid tool set name `{0}`: use 1–64 ASCII letters, digits, underscores, or hyphens")]
    InvalidToolSetName(String),

    #[error(
        "Invalid tool catalog name `{0}`: use 1–64 ASCII letters, digits, underscores, or hyphens"
    )]
    InvalidToolCatalogName(String),

    #[error("Tool set `{0}` occurs more than once in this catalog")]
    DuplicateToolSet(String),

    #[error("Tool registration path `{0}` is already in use")]
    DuplicateToolPath(String),

    #[error("Tool name `{0}` is reserved for a built-in tool on this agent")]
    ReservedToolName(String),
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("This agent requires a configured tool executor")]
    MissingExecutor,

    #[error("Shell command must be nonblank, contain no NUL, and be at most 8192 bytes")]
    InvalidShellCommand,

    #[error("Shell executor failed: {0}")]
    Executor(#[source] crate::executor::ExecutorError),

    #[error("Skill `{0}` is not registered for this agent")]
    UnknownSkill(String),

    #[error("Curated search requires a non-blank query of at most 256 characters")]
    InvalidCuratedQuery,

    #[error(
        "Curated record IDs must be 1–128 ASCII letters, digits, dots, hyphens, or underscores"
    )]
    InvalidCuratedId,

    #[error("Could not read curated memory")]
    CuratedRead(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("Could not encode a curated memory result")]
    CuratedEncoding(#[source] serde_json::Error),

    #[error("Episodic search requires a non-blank query of at most 256 characters")]
    InvalidEpisodeQuery,

    #[error("An episode proposal must be non-blank and at most 1024 characters")]
    InvalidEpisodeProposal,

    #[error("Could not save the approved episode")]
    EpisodeRecord(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("Episodic search failed")]
    EpisodeSearch(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("Could not encode an episodic search result")]
    EpisodeEncoding(#[source] serde_json::Error),

    #[error("Could not load learned context")]
    LearnedContextLoad(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("Could not save learned context")]
    LearnedContextSave(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("A learned context entry must be non-blank and at most {max_chars} characters")]
    InvalidLearnedContextEntry { max_chars: usize },

    #[error("Invalid agent preference: {0}")]
    InvalidPreference(#[source] crate::PreferenceDefinitionError),

    #[error("Could not load agent preferences")]
    PreferenceLoad(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("This preference key is not editable by the agent")]
    PreferenceNotEditable,

    #[error("Could not save agent preferences")]
    PreferenceSave(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error(
        "Required context is estimated at {estimated_input_tokens} input tokens, exceeding the budget of {max_input_tokens}"
    )]
    ContextBudgetExceeded {
        estimated_input_tokens: usize,
        max_input_tokens: usize,
    },

    #[error(
        "Summary input is estimated at {estimated_input_tokens} tokens, exceeding the summarizer budget of {max_input_tokens}"
    )]
    SummaryBudgetExceeded {
        estimated_input_tokens: usize,
        max_input_tokens: usize,
    },

    #[error("The summarizer did not complete within 60 seconds")]
    SummaryTimedOut,

    #[error("The summarizer produced more than 16 KiB of text")]
    SummaryTooLarge,

    #[error("The summarizer returned no text")]
    EmptySummary,

    #[error("The summarizer failed: {0}")]
    SummarizationFailed(#[source] Box<ProviderError>),

    #[error("Starting an agent run requires a Tokio runtime")]
    RunRuntimeUnavailable(#[source] tokio::runtime::TryCurrentError),

    /// Local execution was cancelled; external effects may have completed or
    /// still be in progress. This is not evidence that retrying is safe.
    #[error("The agent run was cancelled")]
    RunCancelled,

    #[error("Tool `{0}` requires an approval handler")]
    ApprovalUnavailable(String),

    #[error("Approval was denied for tool `{0}`")]
    ApprovalDenied(String),

    #[error("Approval expired for tool `{0}`")]
    ApprovalExpired(String),

    #[error("The approval deadline cannot be represented for tool `{0}`")]
    ApprovalDeadlineInvalid(String),

    #[error("The review response is not allowed for tool `{0}`")]
    ApprovalResponseNotAllowed(String),

    #[error("The approval inbox has reached its pending request limit")]
    ApprovalInboxFull,

    #[error("The approval request closed without a response")]
    ApprovalInboxClosed,

    #[error("The approval session is closed")]
    ApprovalSessionClosed,

    #[error("The approval session has reached its remembered decision limit")]
    ApprovalSessionFull,

    #[error("Approval preferences were revoked while this review was pending")]
    ApprovalPreferencesRevoked,

    #[error("The agent run task stopped without returning a result")]
    RunTaskStopped(#[source] tokio::task::JoinError),

    #[error("Missing API key")]
    MissingApiKey,

    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("OpenAI Responses requires structured tool results")]
    UnsupportedOpenAIToolMessage,

    #[error("This provider does not support buffered responses")]
    UnsupportedBufferedResponse,

    #[error("Expected a text/event-stream response from OpenAI")]
    UnexpectedOpenAIContentType,

    #[error("OpenAI SSE contained invalid UTF-8")]
    InvalidOpenAIStreamEncoding(#[source] std::str::Utf8Error),

    #[error("OpenAI SSE event exceeds the 16 MiB size limit")]
    OpenAIEventTooLarge,

    #[error("Invalid JSON in an OpenAI SSE event")]
    InvalidOpenAIStreamEvent(#[source] serde_json::Error),

    #[error("Invalid JSON in an OpenAI buffered response")]
    InvalidOpenAIBufferedResponse(#[source] serde_json::Error),

    #[error("OpenAI reported an error in the response stream")]
    OpenAIStreamError,

    #[error("OpenAI response did not complete (status: {status})")]
    OpenAIResponseNotCompleted { status: String },

    #[error("Provider response exceeds a structural collection limit")]
    ResponseCollectionLimit,

    #[error("Tool outputs exceed a structural collection limit")]
    ToolOutputCollectionLimit,

    #[error("Retained conversation exceeds its structural history budget")]
    RetainedHistoryLimit,

    #[error("Model stream ended before completion")]
    IncompleteStream,

    #[error("The model requested tool calls, but this execution path only supports text")]
    UnexpectedToolCalls,

    #[error("OpenAI returned malformed JSON arguments for tool `{tool}`")]
    InvalidOpenAIToolArguments {
        tool: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("OpenAI returned an unfinished tool call `{0}`")]
    IncompleteOpenAIToolCall(String),

    #[error("Tool `{0}` is not registered for this agent")]
    UnregisteredTool(String),

    #[error("Tool `{0}` has not been exposed to the model in this run")]
    ToolNotExposed(String),

    #[error("The model supplied an empty or repeated tool call ID: `{0}`")]
    InvalidToolCallId(String),

    #[error("The run exceeded its limit of {0} model turns")]
    ModelTurnLimit(usize),

    #[error("The run exceeded its limit of {0} tool calls")]
    ToolCallLimit(usize),

    #[error("The runtime already has its limit of {0} active runs")]
    ConcurrentRunLimit(usize),

    #[error("Arguments for tool `{tool}` must be a JSON object")]
    ToolArgumentsNotObject { tool: String },

    #[error("Invalid arguments for tool `{tool}`")]
    InvalidToolArguments {
        tool: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("Tool `{tool}` failed: {message}")]
    ToolExecution { tool: String, message: String },

    #[error("Could not serialize output from tool `{tool}`")]
    ToolOutput {
        tool: String,
        #[source]
        source: serde_json::Error,
    },
}
