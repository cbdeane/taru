use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::{FutureExt, future, stream};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;

use super::*;
use crate::provider::{ModelEvent, ModelStream, ModelToolCall, Provider};
use crate::{Tool, ToolDefinition, ToolDiscovery};

const WAIT: Duration = Duration::from_secs(5);

struct DropSignal(Arc<Notify>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

struct PendingStream {
    started: Arc<Notify>,
    dropped: Arc<Notify>,
}

impl Provider for PendingStream {
    async fn stream(&self, _: ModelRequest) -> Result<ModelStream, ProviderError> {
        let guard = DropSignal(self.dropped.clone());
        let started = self.started.clone();
        Ok(Box::pin(stream::once(async move {
            let _guard = guard;
            started.notify_one();
            future::pending::<Result<ModelEvent, ProviderError>>().await
        })))
    }
}

#[tokio::test]
async fn cancellation_drops_pending_provider_stream_before_releasing_run() {
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let agent = Agent::builder()
        .provider(PendingStream {
            started: started.clone(),
            dropped: dropped.clone(),
        })
        .model("controlled")
        .build()
        .unwrap();
    let runtime = AgentRuntime::new();
    let run = runtime.start(&agent, "wait").await.unwrap();
    let id = run.id();
    let mut status = run.subscribe_status();
    timeout(WAIT, started.notified()).await.unwrap();
    assert!(runtime.cancel(id));
    assert!(matches!(
        timeout(WAIT, run.result()).await.unwrap(),
        Err(ProviderError::RunCancelled)
    ));
    // A notification already exists: the future was dropped by result time.
    assert!(dropped.notified().now_or_never().is_some());
    assert_eq!(status.current(), RunStatus::Cancelled);
    assert!(!runtime.cancel(id));
}

struct BatchProvider(Arc<AtomicUsize>);

impl Provider for BatchProvider {
    async fn stream(&self, _: ModelRequest) -> Result<ModelStream, ProviderError> {
        assert_eq!(self.0.fetch_add(1, Ordering::SeqCst), 0);
        Ok(Box::pin(stream::iter(
            ["complete", "block", "later"]
                .into_iter()
                .map(|name| {
                    Ok(ModelEvent::ToolCall(ModelToolCall {
                        call_id: name.into(),
                        name: name.into(),
                        arguments: json!({}),
                    }))
                })
                .chain([Ok(ModelEvent::Completed)]),
        )))
    }
}

fn controlled_tool<F, Fut>(name: &str, invoke: F) -> Tool
where
    F: Fn() -> Fut + Send + Sync + Clone + 'static,
    Fut: Future<Output = Result<Value, ProviderError>> + Send + 'static,
{
    Tool::with_preparation(
        ToolDefinition {
            name: name.into(),
            description: "Controlled test operation".into(),
            parameters: json!({"type":"object"}),
        },
        move |_, _| {
            let invoke = invoke.clone();
            Ok((
                ApprovalRule::NoReview,
                Box::new(move || (None, Box::pin(async move { invoke().await }))),
            ))
        },
    )
}

#[tokio::test]
async fn cancellation_preserves_completed_effects_and_detaches_blocking_work() {
    let completed = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let late_effect = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(Notify::new());
    let turns = Arc::new(AtomicUsize::new(0));
    let (release, wait) = oneshot::channel();
    let wait = Arc::new(Mutex::new(Some(wait)));

    let agent = Agent::builder()
        .provider(BatchProvider(turns.clone()))
        .model("controlled")
        .tool(
            controlled_tool("complete", {
                let completed = completed.clone();
                move || {
                    completed.fetch_add(1, Ordering::SeqCst);
                    future::ready(Ok(json!("done")))
                }
            }),
            ToolDiscovery::Eager,
        )
        .tool(
            controlled_tool("block", {
                let (started, dropped, late_effect, finished) = (
                    started.clone(),
                    dropped.clone(),
                    late_effect.clone(),
                    finished.clone(),
                );
                move || {
                    let guard = DropSignal(dropped.clone());
                    let (started, late_effect, finished) =
                        (started.clone(), late_effect.clone(), finished.clone());
                    let wait = wait.lock().unwrap().take().expect("no retries");
                    async move {
                        let _guard = guard;
                        tokio::task::spawn_blocking(move || {
                            started.notify_one();
                            if wait.blocking_recv().is_ok() {
                                late_effect.fetch_add(1, Ordering::SeqCst);
                            }
                            finished.notify_one();
                        })
                        .await
                        .unwrap();
                        Ok(json!("done"))
                    }
                }
            }),
            ToolDiscovery::Eager,
        )
        .tool(
            controlled_tool("later", || async {
                panic!("no subsequent tool may execute")
            }),
            ToolDiscovery::Eager,
        )
        .build()
        .unwrap();

    let runtime = AgentRuntime::new();
    let run = runtime.start(&agent, "batch").await.unwrap();
    let id = run.id();
    let mut status = run.subscribe_status();
    let mut events = run.subscribe_events();
    timeout(WAIT, started.notified()).await.unwrap();
    assert_eq!(completed.load(Ordering::SeqCst), 1);
    assert!(runtime.cancel(id));
    assert!(matches!(
        timeout(WAIT, run.result()).await.unwrap(),
        Err(ProviderError::RunCancelled)
    ));
    assert!(dropped.notified().now_or_never().is_some());
    assert_eq!(status.current(), RunStatus::Cancelled);
    assert!(!runtime.cancel(id));
    assert_eq!(late_effect.load(Ordering::SeqCst), 0);
    assert_eq!(turns.load(Ordering::SeqCst), 1);
    let mut observed = Vec::new();
    while let Some(event) = events.recv().await.unwrap() {
        observed.push(event);
    }
    assert_eq!(
        observed,
        [
            AgentEvent::RunStarted,
            AgentEvent::ModelTurnStarted { turn: 1 },
            AgentEvent::ModelTurnCompleted { turn: 1 },
            AgentEvent::ToolStarted { turn: 1, call: 1 },
            AgentEvent::ToolFinished {
                turn: 1,
                call: 1,
                succeeded: true,
            },
            AgentEvent::ToolStarted { turn: 1, call: 2 },
            AgentEvent::RunFinished {
                status: RunStatus::Cancelled,
            },
        ]
    );

    // Local cancellation is not a join of the independently running work.
    release.send(()).unwrap();
    timeout(WAIT, finished.notified()).await.unwrap();
    assert_eq!(late_effect.load(Ordering::SeqCst), 1);
    assert_eq!(completed.load(Ordering::SeqCst), 1);
    assert_eq!(turns.load(Ordering::SeqCst), 1);
}
