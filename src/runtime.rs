use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent::AgentConfig;
use crate::approval::{ActionStamp, ApprovalHandler};
use crate::collection::CollectionBudget;
use crate::compaction::RunCompaction;
use crate::error::ProviderError;
use crate::provider::{ConversationItem, Message, ModelRequest, ModelResponse, Role, collect_turn};
use crate::{
    Agent, ApprovalDecision, ApprovalInbox, ApprovalRequest, ApprovalRequestId, ApprovalResponse,
    ApprovalRule, ApprovalSession, ApprovalWait, Remember,
};

mod events;
mod history;

use events::EVENT_CAPACITY;
pub use events::{AgentEvent, RunEventSubscription, RunEventsLagged};
use history::HistoryBudget;

const MAX_MODEL_TURNS: usize = 8;
const MAX_TOOL_CALLS: usize = 32;

/// Application limits for runs owned by one [`AgentRuntime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunLimits {
    /// Main model turns per run. Compaction's separate summarizer is not included.
    pub max_model_turns: NonZeroUsize,
    /// Total tool calls per run. Use zero to disable tool execution.
    pub max_tool_calls: usize,
    /// Active runs, including runs waiting for approval. `None` adds no runtime cap.
    pub max_concurrent_runs: Option<NonZeroUsize>,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            max_model_turns: NonZeroUsize::new(MAX_MODEL_TURNS).unwrap(),
            max_tool_calls: MAX_TOOL_CALLS,
            max_concurrent_runs: None,
        }
    }
}

/// Identifies one run within the running application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RunId(Uuid);

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The current state of an in-process run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunStatus {
    Running,
    WaitingForApproval,
    Succeeded,
    Failed,
    Cancelled,
}

/// An independent view of a run's latest status, without access to its result.
pub struct RunStatusSubscription {
    receiver: watch::Receiver<RunStatus>,
}

impl RunStatusSubscription {
    /// Reads the current status and marks it as seen by this subscription.
    pub fn current(&mut self) -> RunStatus {
        *self.receiver.borrow_and_update()
    }

    /// Waits for the latest unseen status, or returns `None` after the run ends
    /// and the terminal status has been seen.
    ///
    /// Slow readers can miss intermediate states.
    pub async fn changed(&mut self) -> Option<RunStatus> {
        self.receiver.changed().await.ok()?;
        Some(self.current())
    }
}

/// The single owner of a run's final result. Dropping it detaches the waiter.
#[must_use = "keep the handle to retrieve the run's final result"]
pub struct RunHandle {
    id: RunId,
    task: JoinHandle<Result<ModelResponse, ProviderError>>,
    status: watch::Receiver<RunStatus>,
    events: broadcast::WeakSender<AgentEvent>,
}

impl RunHandle {
    pub fn id(&self) -> RunId {
        self.id
    }

    /// Creates a status subscription starting at the run's current state.
    pub fn subscribe_status(&self) -> RunStatusSubscription {
        let mut receiver = self.status.clone();
        receiver.mark_unchanged();
        RunStatusSubscription { receiver }
    }

    /// Subscribes to new events. Earlier events are not replayed; use
    /// [`Self::subscribe_status`] for a snapshot of the current state.
    pub fn subscribe_events(&self) -> RunEventSubscription {
        let receiver = self.events.upgrade().map(|sender| sender.subscribe());
        RunEventSubscription { receiver }
    }

    /// Waits for the run to finish and consumes its result handle.
    pub async fn result(self) -> Result<ModelResponse, ProviderError> {
        self.task.await.map_err(ProviderError::RunTaskStopped)?
    }
}

type ActiveRuns = Arc<Mutex<HashMap<RunId, CancellationToken>>>;

struct ActiveRun {
    id: RunId,
    runs: ActiveRuns,
    status: watch::Sender<RunStatus>,
    events: broadcast::Sender<AgentEvent>,
    terminal_status: RunStatus,
}

impl ActiveRun {
    fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event);
    }
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        self.runs
            .lock()
            .expect("active runs lock poisoned")
            .remove(&self.id);
        self.status.send_replace(self.terminal_status);
        self.emit(AgentEvent::RunFinished {
            status: self.terminal_status,
        });
    }
}

/// Executes runs using reusable agent configuration.
#[derive(Default)]
pub struct AgentRuntime {
    runs: ActiveRuns,
    approval: Option<ApprovalHandler>,
    tool_executor: Option<crate::Executor>,
    limits: RunLimits,
}

impl AgentRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets model-turn, tool-call and active-run limits for this runtime.
    /// When the active-run limit is reached, new runs fail without queuing.
    pub fn with_run_limits(mut self, limits: RunLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Returns the limits currently selected for this runtime.
    pub fn run_limits(&self) -> RunLimits {
        self.limits
    }

    /// Uses the trusted executor for shell and executable-backed tools.
    pub fn with_executor(mut self, executor: impl Into<crate::Executor>) -> Self {
        self.tool_executor = Some(executor.into());
        self
    }

    /// Installs the application callback that asks an authorized reviewer.
    ///
    /// The callback may be called concurrently for different runs. Taru drops
    /// its future on expiry or cancellation. Use a Tokio runtime with time enabled.
    pub fn with_approval_handler<F, Fut>(mut self, wait: Duration, handler: F) -> Self
    where
        F: Fn(ApprovalRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ApprovalDecision> + Send + 'static,
    {
        self.approval = Some(ApprovalHandler::new(
            ApprovalWait::Timeout(wait),
            move |request| {
                let decision = handler(request);
                async move {
                    match decision.await {
                        ApprovalDecision::Approve => ApprovalResponse::ApproveOnce,
                        ApprovalDecision::Deny => ApprovalResponse::DenyOnce,
                    }
                }
            },
        ));
        self
    }

    /// Installs custom review middleware that can also return remember responses.
    pub fn with_approval_responder<F, Fut>(mut self, wait: ApprovalWait, handler: F) -> Self
    where
        F: Fn(ApprovalRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ApprovalResponse> + Send + 'static,
    {
        self.approval = Some(ApprovalHandler::new(wait, handler));
        self
    }

    /// Installs the built-in inbox in place of a custom approval handler.
    pub fn with_approval_inbox(mut self, wait: ApprovalWait) -> (Self, ApprovalInbox) {
        let inbox = ApprovalInbox::new();
        self.approval = Some(ApprovalHandler::inbox(wait, inbox.clone()));
        (self, inbox)
    }

    pub async fn run(&self, agent: &Agent, input: &str) -> Result<ModelResponse, ProviderError> {
        self.start(agent, input).await?.result().await
    }

    /// Runs with the approval scope supplied by trusted application code.
    pub async fn run_in_session(
        &self,
        agent: &Agent,
        input: &str,
        session: &ApprovalSession,
    ) -> Result<ModelResponse, ProviderError> {
        self.start_in_session(agent, input, session)
            .await?
            .result()
            .await
    }

    /// Starts in-process execution and returns its result handle.
    pub async fn start(&self, agent: &Agent, input: &str) -> Result<RunHandle, ProviderError> {
        self.start_run(agent, input, None)
    }

    /// Starts a run using the same approval scope as other calls in this session.
    pub async fn start_in_session(
        &self,
        agent: &Agent,
        input: &str,
        session: &ApprovalSession,
    ) -> Result<RunHandle, ProviderError> {
        session.ensure_open()?;
        self.start_run(agent, input, Some(session.clone()))
    }

    fn start_run(
        &self,
        agent: &Agent,
        input: &str,
        session: Option<ApprovalSession>,
    ) -> Result<RunHandle, ProviderError> {
        // Check admission before copying potentially oversized caller input.
        let history_budget = HistoryBudget::new(input)?;
        agent
            .config
            .tools
            .validate_executor(self.tool_executor.as_ref())?;
        if let Some(profile) = &agent.config.shell_profile {
            self.tool_executor
                .as_ref()
                .ok_or(ProviderError::MissingExecutor)?
                .validate_shell(profile)
                .map_err(ProviderError::Executor)?;
        }
        let sandbox = self.tool_executor.as_ref().map(crate::Executor::for_run);
        let executor =
            tokio::runtime::Handle::try_current().map_err(ProviderError::RunRuntimeUnavailable)?;
        let id = RunId(Uuid::new_v4());
        let cancellation = CancellationToken::new();
        let (status_sender, status) = watch::channel(RunStatus::Running);
        let (event_sender, _) = broadcast::channel(EVENT_CAPACITY);
        let events = event_sender.downgrade();
        {
            let mut runs = self.runs.lock().expect("active runs lock poisoned");
            if let Some(limit) = self.limits.max_concurrent_runs
                && runs.len() >= limit.get()
            {
                return Err(ProviderError::ConcurrentRunLimit(limit.get()));
            }
            runs.insert(id, cancellation.clone());
        }
        // Move the guard into the task so it cleans up even if the task never starts.
        let active = ActiveRun {
            id,
            runs: Arc::clone(&self.runs),
            status: status_sender,
            events: event_sender,
            terminal_status: RunStatus::Failed,
        };
        let agent = Arc::clone(&agent.config);
        let approval = self.approval.clone();
        let limits = self.limits;
        let input = input.to_owned();
        let task = executor.spawn(async move {
            let mut active = active;
            active.emit(AgentEvent::RunStarted);
            let review = RunReview {
                run: &active,
                cancellation: &cancellation,
                handler: approval.as_ref(),
                session: session.as_ref(),
                agent: agent.approval_identity,
            };
            let result = cancellation
                .run_until_cancelled(Self::execute(
                    &agent,
                    input,
                    &review,
                    sandbox.as_ref(),
                    limits,
                    history_budget,
                ))
                .await
                .unwrap_or(Err(ProviderError::RunCancelled));
            active.terminal_status = match &result {
                Ok(_) => RunStatus::Succeeded,
                Err(ProviderError::RunCancelled) => RunStatus::Cancelled,
                Err(_) => RunStatus::Failed,
            };
            result
        });
        Ok(RunHandle {
            id,
            task,
            status,
            events,
        })
    }

    /// Requests cancellation of a run owned by this runtime.
    ///
    /// Returns `false` if it is no longer active or belongs to another runtime.
    /// A `true` return is a request acknowledgment; `result()` reports the outcome.
    /// Cancellation is cooperative: the runtime drops its execution future,
    /// not necessarily the underlying operation. Completed effects are not
    /// rolled back, and an interrupted operation may still have effects.
    pub fn cancel(&self, id: RunId) -> bool {
        let token = self
            .runs
            .lock()
            .expect("active runs lock poisoned")
            .get(&id)
            .cloned();
        if let Some(token) = token {
            token.cancel();
            true
        } else {
            false
        }
    }

    async fn execute(
        agent: &AgentConfig,
        input: String,
        review: &RunReview<'_>,
        executor: Option<&crate::Executor>,
        limits: RunLimits,
        mut history_budget: HistoryBudget,
    ) -> Result<ModelResponse, ProviderError> {
        agent.tools.check_worker_readiness(executor).await?;
        if let Some(profile) = &agent.shell_profile
            && let Some(executor) = executor
        {
            executor
                .check_shell_readiness(profile, &agent.shell_requirements)
                .await
                .map_err(ProviderError::Executor)?;
        }
        let instructions = agent
            .preferences
            .append_to(
                agent.system_prompt.clone(),
                agent.preference_definitions.as_deref(),
            )
            .await?;
        let instructions = match &agent.learned_context {
            Some(context) => context.append_to(instructions).await?,
            None => instructions,
        };
        let mut messages = vec![
            Message {
                role: Role::User,
                content: input,
            }
            .into(),
        ];
        let mut call_ids = HashSet::new();
        let mut tools = agent.tools.for_run();
        tools.set_executor(executor);
        if let Some(profile) = &agent.shell_profile {
            let executor = executor.ok_or(ProviderError::MissingExecutor)?;
            tools.add_builtin(
                executor.shell_tool(profile.clone(), agent.shell_requirements.clone()),
            );
            for tool in executor
                .workspace_tools(profile)
                .await
                .map_err(ProviderError::Executor)?
            {
                tools.add_builtin(tool);
            }
        }
        let mut turn_usage = Vec::new();
        let mut completed_turn_lengths = Vec::new();
        let mut compaction = RunCompaction::default();

        let model_turn_limit = limits.max_model_turns.get();
        for turn_number in 1..=model_turn_limit {
            if review.cancellation.is_cancelled() {
                return Err(ProviderError::RunCancelled);
            }
            let mut request = ModelRequest {
                model: agent.model.clone(),
                instructions: instructions.clone(),
                messages: Vec::new(),
                tools: tools.definitions(),
            };
            agent
                .compaction
                .apply(
                    agent.provider.as_ref(),
                    &mut request,
                    &messages,
                    &completed_turn_lengths,
                    &mut compaction,
                )
                .await?;
            if review.cancellation.is_cancelled() {
                return Err(ProviderError::RunCancelled);
            }
            review
                .run
                .emit(AgentEvent::ModelTurnStarted { turn: turn_number });
            let events = agent
                .provider
                .open_stream(request, agent.response_mode)
                .await?;
            let turn = collect_turn(events).await?;
            turn_usage.push(turn.usage);
            review
                .run
                .emit(AgentEvent::ModelTurnCompleted { turn: turn_number });
            if turn.tool_calls.is_empty() {
                return Ok(ModelResponse::new(turn.text, turn_usage)
                    .with_summary_usage(compaction.summary_usage));
            }
            if turn_number == model_turn_limit {
                return Err(ProviderError::ModelTurnLimit(model_turn_limit));
            }
            if turn.tool_calls.len() > limits.max_tool_calls.saturating_sub(call_ids.len()) {
                return Err(ProviderError::ToolCallLimit(limits.max_tool_calls));
            }

            let turn_start = messages.len();
            if !turn.text.is_empty() {
                history_budget.message(&turn.text)?;
                messages.push(
                    Message {
                        role: Role::Assistant,
                        content: turn.text,
                    }
                    .into(),
                );
            }
            let mut invocations = Vec::with_capacity(turn.tool_calls.len());
            let first_call = messages.len();
            for call in turn.tool_calls {
                history_budget.call(&call)?;
                if call.call_id.trim().is_empty() || !call_ids.insert(call.call_id.clone()) {
                    return Err(ProviderError::InvalidToolCallId(call.call_id));
                }
                // Validate the whole batch before awaiting any invocation.
                let invoke = tools.prepare(&call.name, call.arguments.clone()).await?;
                messages.push(ConversationItem::ToolCall {
                    call_id: call.call_id.clone(),
                    name: call.name,
                    arguments: call.arguments,
                });
                invocations.push(invoke);
            }
            let mut output_budget = CollectionBudget::default();
            for (index, invoke) in invocations.into_iter().enumerate() {
                if review.cancellation.is_cancelled() {
                    return Err(ProviderError::RunCancelled);
                }
                let ConversationItem::ToolCall {
                    call_id,
                    name,
                    arguments,
                } = &messages[first_call + index]
                else {
                    unreachable!("tool calls were appended before invoking the batch");
                };
                let call = index + 1;
                let mut started = false;
                let output = tools
                    .invoke(
                        invoke,
                        |rule, description, preview| {
                            review.authorize(rule, call_id, name, arguments, description, preview)
                        },
                        || {
                            started = true;
                            review.run.emit(AgentEvent::ToolStarted {
                                turn: turn_number,
                                call,
                            });
                        },
                    )
                    .await
                    .and_then(|output| {
                        output_budget
                            .value(&output)
                            .map_err(|_| ProviderError::ToolOutputCollectionLimit)?;
                        history_budget.output(&output)?;
                        Ok(output)
                    });
                if started {
                    review.run.emit(AgentEvent::ToolFinished {
                        turn: turn_number,
                        call,
                        succeeded: output.is_ok(),
                    });
                }
                let output = output?;
                if agent.recall_tools.contains(name)
                    && (output.get("records").is_some()
                        || output.get("status").is_some()
                        || output["episodes"]
                            .as_array()
                            .is_some_and(|episodes| !episodes.is_empty()))
                {
                    compaction.recalled_memory = true;
                }
                messages.push(ConversationItem::ToolResult {
                    call_id: call_id.clone(),
                    output,
                });
            }
            completed_turn_lengths.push(messages.len() - turn_start);
        }
        Err(ProviderError::ModelTurnLimit(model_turn_limit))
    }
}

struct RunReview<'a> {
    run: &'a ActiveRun,
    cancellation: &'a CancellationToken,
    handler: Option<&'a ApprovalHandler>,
    session: Option<&'a ApprovalSession>,
    agent: Uuid,
}

impl RunReview<'_> {
    async fn authorize(
        &self,
        rule: ApprovalRule,
        call_id: &str,
        tool: &str,
        arguments: &serde_json::Value,
        description: String,
        preview: Option<String>,
    ) -> Result<(), ProviderError> {
        self.ensure_open()?;
        let mut remembered: Option<(&ApprovalSession, ActionStamp, Remember)> = None;
        if let (ApprovalRule::AskAndRemember(allowed), Some(session)) = (rule, self.session)
            && let Some((stamp, decision)) =
                session.lookup(self.agent, tool, arguments.clone(), allowed)?
        {
            if let Some(decision) = decision {
                self.ensure_open()?;
                return check_decision(tool, decision);
            }
            remembered = Some((session, stamp, allowed));
        }
        let handler = self
            .handler
            .ok_or_else(|| ProviderError::ApprovalUnavailable(tool.into()))?;
        self.run.status.send_replace(RunStatus::WaitingForApproval);
        self.run.emit(AgentEvent::ApprovalRequested);
        let response = handler
            .request(
                ApprovalRequest {
                    id: ApprovalRequestId::new(),
                    run_id: self.run.id,
                    call_id: call_id.into(),
                    tool: tool.into(),
                    description,
                    preview,
                    session_id: self.session.map(ApprovalSession::id),
                    remember: remembered.as_ref().map(|(_, _, allowed)| *allowed),
                },
                self.cancellation,
                self.session,
            )
            .await?;
        let decision = match remembered {
            Some((session, stamp, allowed)) => session.resolve(stamp, response, allowed)?,
            None => response.decision(),
        };
        check_decision(tool, decision)?;
        self.run.status.send_replace(RunStatus::Running);
        self.ensure_open()
    }

    fn ensure_open(&self) -> Result<(), ProviderError> {
        if self.cancellation.is_cancelled() {
            return Err(ProviderError::RunCancelled);
        }
        if let Some(session) = self.session {
            session.ensure_open()?;
        }
        Ok(())
    }
}

fn check_decision(tool: &str, decision: ApprovalDecision) -> Result<(), ProviderError> {
    match decision {
        ApprovalDecision::Approve => Ok(()),
        ApprovalDecision::Deny => Err(ProviderError::ApprovalDenied(tool.into())),
    }
}

#[cfg(test)]
mod approval_tests;

#[cfg(test)]
mod compaction_tests;

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::StreamExt;
    use futures_util::stream;
    use serde_json::json;
    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::*;
    use crate::ResponseMode;
    use crate::provider::{ModelEvent, ModelStream, ModelToolCall, Provider};
    use crate::{ToolDiscovery, tool};

    struct BusyProvider;

    impl Provider for BusyProvider {
        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
            let mut events = Vec::new();
            if request.messages.len() == 1 {
                for value in 0..20 {
                    events.push(Ok(ModelEvent::ToolCall(ModelToolCall {
                        call_id: format!("call_{value}"),
                        name: "echo_number".into(),
                        arguments: json!({ "value": value }),
                    })));
                }
            } else {
                events.push(Ok(ModelEvent::TextDelta("Finished".into())));
            }
            events.push(Ok(ModelEvent::Completed));
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn a_lagging_observer_does_not_delay_execution_and_can_resume() {
        let agent = Agent::builder()
            .provider(BusyProvider)
            .model("test-model")
            .tool(echo_number::tool(), ToolDiscovery::Eager)
            .build()
            .unwrap();
        let runtime = AgentRuntime::new();
        let run = runtime.start(&agent, "Observe a busy run").await.unwrap();
        let mut observer = run.subscribe_events();
        drop(run.subscribe_events());
        let mut status = run.subscribe_status();

        assert_eq!(
            timeout(Duration::from_secs(5), status.changed())
                .await
                .unwrap(),
            Some(RunStatus::Succeeded)
        );
        let mut late_observer = run.subscribe_events();
        assert_eq!(run.result().await.unwrap().text(), "Finished");
        assert!(matches!(observer.recv().await, Err(RunEventsLagged { missed }) if missed > 0));

        let mut remaining = Vec::new();
        while let Some(event) = observer.recv().await.unwrap() {
            remaining.push(event);
        }
        assert_eq!(remaining.len(), EVENT_CAPACITY);
        assert_eq!(
            remaining.last(),
            Some(&AgentEvent::RunFinished {
                status: RunStatus::Succeeded
            })
        );
        assert_eq!(late_observer.recv().await.unwrap(), None);
    }

    #[derive(Clone, Default)]
    struct ControlledProvider {
        started: Arc<Notify>,
        release: Arc<Notify>,
        finished: Arc<Notify>,
    }

    impl Provider for ControlledProvider {
        async fn stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
            self.started.notify_one();
            self.release.notified().await;
            let finished = Arc::clone(&self.finished);
            Ok(Box::pin(
                stream::iter([
                    Ok(ModelEvent::TextDelta("Finished".into())),
                    Ok(ModelEvent::Completed),
                ])
                .inspect(move |event| {
                    if matches!(event, Ok(ModelEvent::Completed)) {
                        finished.notify_one();
                    }
                }),
            ))
        }
    }

    #[tokio::test]
    async fn status_observers_are_independent_of_the_result_waiter() {
        let provider = ControlledProvider::default();
        let agent = Agent::builder()
            .provider(provider.clone())
            .model("test-model")
            .build()
            .unwrap();
        let runtime = AgentRuntime::new();
        let handle = runtime.start(&agent, "Observe this run").await.unwrap();
        let mut observer = handle.subscribe_status();
        assert_eq!(observer.current(), RunStatus::Running);
        drop(handle.subscribe_status());

        provider.release.notify_one();
        assert_eq!(
            timeout(Duration::from_secs(5), observer.changed())
                .await
                .unwrap(),
            Some(RunStatus::Succeeded)
        );
        let mut late_observer = handle.subscribe_status();
        assert_eq!(late_observer.current(), RunStatus::Succeeded);
        assert_eq!(handle.result().await.unwrap().text(), "Finished");
        assert_eq!(observer.changed().await, None);
    }

    #[tokio::test]
    async fn concurrent_run_limit_rejects_until_a_slot_is_released() {
        let provider = ControlledProvider::default();
        let agent = Agent::builder()
            .provider(provider.clone())
            .model("test-model")
            .build()
            .unwrap();
        let runtime = AgentRuntime::new().with_run_limits(RunLimits {
            max_concurrent_runs: NonZeroUsize::new(1),
            ..RunLimits::default()
        });
        let first = runtime.start(&agent, "hold the only slot").await.unwrap();
        assert!(matches!(
            runtime.start(&agent, "fail instead of queuing").await,
            Err(ProviderError::ConcurrentRunLimit(1))
        ));
        assert!(runtime.cancel(first.id()));
        assert!(matches!(
            first.result().await,
            Err(ProviderError::RunCancelled)
        ));
        provider.release.notify_one();
        assert_eq!(
            runtime.run(&agent, "slot is free").await.unwrap().text(),
            "Finished"
        );
    }

    #[tokio::test]
    async fn dropping_handle_does_not_cancel_the_run() {
        let provider = ControlledProvider::default();
        let agent = Agent::builder()
            .provider(provider.clone())
            .model("test-model")
            .build()
            .unwrap();
        let runtime = AgentRuntime::new();
        let handle = runtime
            .start(&agent, "Finish without a waiter")
            .await
            .unwrap();
        let id = handle.id();
        drop(handle);
        drop(agent);

        provider.release.notify_one();
        timeout(Duration::from_secs(5), provider.finished.notified())
            .await
            .expect("detached run did not finish");
        assert!(!runtime.cancel(id));
    }

    #[tokio::test]
    async fn running_agent_can_be_cancelled_by_id_while_result_is_awaited() {
        let provider = ControlledProvider::default();
        let agent = Agent::builder()
            .provider(provider.clone())
            .model("test-model")
            .build()
            .unwrap();
        let runtime = AgentRuntime::new();
        let handle = runtime
            .start(&agent, "Wait for cancellation")
            .await
            .unwrap();
        let id = handle.id();
        let mut observer = handle.subscribe_status();
        let mut events = handle.subscribe_events();
        assert!(!AgentRuntime::new().cancel(id));

        let (outcome, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(handle.result(), async {
                provider.started.notified().await;
                assert!(runtime.cancel(id));
            })
        })
        .await
        .expect("run did not stop after cancellation");

        assert!(matches!(outcome, Err(ProviderError::RunCancelled)));
        assert_eq!(observer.changed().await, Some(RunStatus::Cancelled));
        assert_eq!(observer.changed().await, None);
        assert_eq!(events.recv().await.unwrap(), Some(AgentEvent::RunStarted));
        assert_eq!(
            events.recv().await.unwrap(),
            Some(AgentEvent::ModelTurnStarted { turn: 1 })
        );
        assert_eq!(
            events.recv().await.unwrap(),
            Some(AgentEvent::RunFinished {
                status: RunStatus::Cancelled
            })
        );
        assert_eq!(events.recv().await.unwrap(), None);
        assert!(!runtime.cancel(id));
    }

    #[tokio::test]
    async fn dropping_run_future_detaches_after_execution_starts() {
        let provider = ControlledProvider::default();
        let agent = Agent::builder()
            .provider(provider.clone())
            .model("test-model")
            .build()
            .unwrap();
        let runtime = AgentRuntime::new();
        let mut waiting = Box::pin(runtime.run(&agent, "Finish without a waiter"));
        tokio::select! {
            () = provider.started.notified() => {}
            _ = &mut waiting => panic!("the run should have waited for release"),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("the run did not start"),
        }
        drop(waiting);

        provider.release.notify_one();
        timeout(Duration::from_secs(5), provider.finished.notified())
            .await
            .expect("detached run did not finish");
    }

    #[tool(description = "A tool that must not be invoked during batch validation")]
    async fn must_not_run(value: i64) -> Result<i64, &'static str> {
        panic!("validation should reject the batch before invoking this tool: {value}");
    }

    struct InvalidToolBatch {
        failing_name: &'static str,
        failing_arguments: serde_json::Value,
    }

    impl Provider for InvalidToolBatch {
        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
            assert_eq!(request.messages.len(), 1, "no continuation is expected");
            Ok(Box::pin(stream::iter([
                Ok(ModelEvent::ToolCall(ModelToolCall {
                    call_id: "first".into(),
                    name: "must_not_run".into(),
                    arguments: json!({ "value": 1 }),
                })),
                Ok(ModelEvent::ToolCall(ModelToolCall {
                    call_id: "second".into(),
                    name: self.failing_name.into(),
                    arguments: self.failing_arguments.clone(),
                })),
                Ok(ModelEvent::Completed),
            ])))
        }
    }

    #[tokio::test]
    async fn invalid_tool_batch_is_rejected_before_any_invocation() {
        let runtime = AgentRuntime::new();
        for provider in [
            InvalidToolBatch {
                failing_name: "unregistered",
                failing_arguments: json!({ "value": 2 }),
            },
            InvalidToolBatch {
                failing_name: "must_not_run",
                failing_arguments: json!({ "value": "not an integer" }),
            },
        ] {
            let unregistered = provider.failing_name == "unregistered";
            let agent = Agent::builder()
                .provider(provider)
                .model("test-model")
                .tool(must_not_run::tool(), ToolDiscovery::Eager)
                .build()
                .unwrap();

            let error = runtime.run(&agent, "Test batch").await.err().unwrap();
            if unregistered {
                assert!(
                    matches!(error, ProviderError::UnregisteredTool(name) if name == "unregistered")
                );
            } else {
                assert!(
                    matches!(error, ProviderError::InvalidToolArguments { tool, .. } if tool == "must_not_run")
                );
            }
        }
    }

    #[tool(description = "Echo one integer")]
    async fn echo_number(value: i64) -> Result<i64, &'static str> {
        Ok(value)
    }

    #[tool(description = "Return a collection of numbers")]
    async fn collection_output(count: usize) -> Result<Vec<u8>, &'static str> {
        Ok(vec![1; count])
    }

    struct CollectionProvider;

    impl Provider for CollectionProvider {
        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
            assert_eq!(request.messages.len(), 1);
            Ok(Box::pin(stream::iter([
                Ok(ModelEvent::ToolCall(ModelToolCall {
                    call_id: "first".into(),
                    name: "collection_output".into(),
                    arguments: json!({"count": crate::collection::MAX_ITEMS}),
                })),
                Ok(ModelEvent::Completed),
            ])))
        }
    }

    #[tokio::test]
    async fn oversized_tool_collection_ends_run_before_continuation() {
        let agent = Agent::builder()
            .provider(CollectionProvider)
            .model("test-model")
            .tool(collection_output::tool(), ToolDiscovery::Eager)
            .build()
            .unwrap();
        assert!(matches!(
            AgentRuntime::new().run(&agent, "Return collection").await,
            Err(ProviderError::ToolOutputCollectionLimit)
        ));
    }

    struct HistoryProvider {
        turns: Arc<std::sync::atomic::AtomicUsize>,
        compacted: bool,
    }

    impl Provider for HistoryProvider {
        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
            use std::sync::atomic::Ordering;
            let turn = self.turns.fetch_add(1, Ordering::Relaxed);
            let retained = if self.compacted { turn.min(1) } else { turn };
            assert_eq!(request.messages.len(), 1 + retained * 4);
            for (offset, group) in request.messages[1..].as_chunks::<4>().0.iter().enumerate() {
                let previous = turn - retained + offset;
                for index in 0..2 {
                    let expected = format!("{previous}-{index}");
                    assert!(
                        matches!(&group[index], ConversationItem::ToolCall { call_id, .. } if call_id == &expected)
                    );
                    assert!(
                        matches!(&group[index + 2], ConversationItem::ToolResult { call_id, output } if call_id == &expected && output.as_array().unwrap().len() == 10_000)
                    );
                }
            }
            Ok(Box::pin(stream::iter([
                Ok(ModelEvent::ToolCall(ModelToolCall {
                    call_id: format!("{turn}-0"),
                    name: "collection_output".into(),
                    arguments: json!({"count": 10_000}),
                })),
                Ok(ModelEvent::ToolCall(ModelToolCall {
                    call_id: format!("{turn}-1"),
                    name: "collection_output".into(),
                    arguments: json!({"count": 10_000}),
                })),
                Ok(ModelEvent::Completed),
            ])))
        }
    }

    #[tokio::test]
    async fn retained_history_is_bounded_even_when_compaction_keeps_requests_small() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for compacted in [false, true] {
            let turns = Arc::new(AtomicUsize::new(0));
            let agent = Agent::builder()
                .provider(HistoryProvider {
                    turns: turns.clone(),
                    compacted,
                })
                .model("test-model")
                .compaction(if compacted {
                    crate::Compaction::SlidingWindow {
                        retain_recent: 1,
                        max_input_tokens: usize::MAX,
                    }
                } else {
                    crate::Compaction::None
                })
                .tool(collection_output::tool(), ToolDiscovery::Eager)
                .build()
                .unwrap();
            let runtime = AgentRuntime::new().with_run_limits(RunLimits {
                max_model_turns: NonZeroUsize::new(100).unwrap(),
                max_tool_calls: 200,
                ..RunLimits::default()
            });
            let run = runtime.start(&agent, "Start").await.unwrap();
            let mut status = run.subscribe_status();
            let mut events = run.subscribe_events();
            assert!(matches!(
                run.result().await,
                Err(ProviderError::RetainedHistoryLimit)
            ));
            assert_eq!(status.current(), RunStatus::Failed);
            // The fourteenth batch exceeds the cumulative node budget; no partial
            // call/result group is ever sent in a fifteenth request.
            assert_eq!(turns.load(Ordering::Relaxed), 14);
            // The accepted output from a previous turn remains valid, but the
            // overflowing invocation fails and its sibling is never started.
            let mut tail = Vec::new();
            loop {
                match events.recv().await {
                    Ok(Some(event)) => tail.push(event),
                    Ok(None) => break,
                    Err(_) => continue,
                }
            }
            assert!(tail.ends_with(&[
                AgentEvent::ToolStarted { turn: 14, call: 1 },
                AgentEvent::ToolFinished {
                    turn: 14,
                    call: 1,
                    succeeded: false
                },
                AgentEvent::RunFinished {
                    status: RunStatus::Failed
                },
            ]));
        }
    }

    struct RepeatingProvider;

    impl Provider for RepeatingProvider {
        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
            let turn = request.messages.len().div_ceil(2);
            Ok(Box::pin(stream::iter([
                Ok(ModelEvent::ToolCall(ModelToolCall {
                    call_id: format!("call_{turn}"),
                    name: "echo_number".into(),
                    arguments: json!({ "value": 1 }),
                })),
                Ok(ModelEvent::Completed),
            ])))
        }
    }

    #[tokio::test]
    async fn runtime_bounds_model_continuations() {
        let agent = Agent::builder()
            .provider(RepeatingProvider)
            .model("test-model")
            .tool(echo_number::tool(), ToolDiscovery::Eager)
            .build()
            .unwrap();
        assert!(matches!(
            AgentRuntime::new().run(&agent, "Test limit").await,
            Err(ProviderError::ModelTurnLimit(MAX_MODEL_TURNS))
        ));
        let runtime = AgentRuntime::new().with_run_limits(RunLimits {
            max_model_turns: NonZeroUsize::new(10).unwrap(),
            ..RunLimits::default()
        });
        assert!(matches!(
            runtime.run(&agent, "Run beyond the default").await,
            Err(ProviderError::ModelTurnLimit(10))
        ));
        let runtime = AgentRuntime::new().with_run_limits(RunLimits {
            max_tool_calls: 0,
            ..RunLimits::default()
        });
        assert!(matches!(
            runtime.run(&agent, "Reject tool calls").await,
            Err(ProviderError::ToolCallLimit(0))
        ));
    }

    struct EchoProvider;

    impl Provider for EchoProvider {
        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
            assert_eq!(request.model, "test-model");
            assert_eq!(request.instructions.as_deref(), Some("Echo the input."));
            assert_eq!(request.messages.len(), 1);
            let ConversationItem::Message(message) = request.messages.into_iter().next().unwrap()
            else {
                panic!("expected a text message");
            };
            assert_eq!(message.role, Role::User);
            Ok(Box::pin(stream::iter([
                Ok(ModelEvent::TextDelta("Echo: ".into())),
                Ok(ModelEvent::TextDelta(message.content)),
                Ok(ModelEvent::Completed),
            ])))
        }
    }

    #[tokio::test]
    async fn run_builds_a_fresh_request_and_assembles_the_reply() {
        let agent = Agent::builder()
            .provider(EchoProvider)
            .model("test-model")
            .system_prompt("Echo the input.")
            .build()
            .unwrap();
        let runtime = AgentRuntime::new();

        let first = runtime.run(&agent, "one").await.unwrap();
        let second = runtime.run(&agent, "two").await.unwrap();

        assert_eq!(first.text(), "Echo: one");
        assert_eq!(second.text(), "Echo: two");
    }

    struct BufferedProvider;

    impl Provider for BufferedProvider {
        async fn stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
            panic!("buffered mode should reach stream_with_mode")
        }

        async fn stream_with_mode(
            &self,
            _request: ModelRequest,
            mode: ResponseMode,
        ) -> Result<ModelStream, ProviderError> {
            assert_eq!(mode, ResponseMode::Buffered);
            Ok(Box::pin(stream::iter([
                Ok(ModelEvent::TextDelta("Complete reply".into())),
                Ok(ModelEvent::Completed),
            ])))
        }
    }

    #[tokio::test]
    async fn runtime_collects_buffered_responses_through_the_same_events() {
        let agent = Agent::builder()
            .provider(BufferedProvider)
            .model("test-model")
            .response_mode(ResponseMode::Buffered)
            .build()
            .unwrap();

        let reply = AgentRuntime::new().run(&agent, "Hello").await.unwrap();
        assert_eq!(reply.text(), "Complete reply");
    }

    #[tokio::test]
    async fn runtime_reports_an_unsupported_buffered_mode() {
        let agent = Agent::builder()
            .provider(EchoProvider)
            .model("test-model")
            .response_mode(ResponseMode::Buffered)
            .build()
            .unwrap();

        let handle = AgentRuntime::new().start(&agent, "Hello").await.unwrap();
        let mut observer = handle.subscribe_status();
        assert!(matches!(
            handle.result().await,
            Err(ProviderError::UnsupportedBufferedResponse)
        ));
        assert_eq!(observer.current(), RunStatus::Failed);
        assert_eq!(observer.changed().await, None);
    }
}
