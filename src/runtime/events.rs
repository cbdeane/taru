use tokio::sync::broadcast;

use super::RunStatus;

pub(super) const EVENT_CAPACITY: usize = 32;

/// A live progress notification for one run. Numbers are one-based within
/// the run for model turns and within the model turn for tool calls.
///
/// Events contain no prompts, tool names, arguments, results, or error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentEvent {
    RunStarted,
    ModelTurnStarted {
        turn: usize,
    },
    ModelTurnCompleted {
        turn: usize,
    },
    ApprovalRequested,
    ToolStarted {
        turn: usize,
        call: usize,
    },
    ToolFinished {
        turn: usize,
        call: usize,
        succeeded: bool,
    },
    RunFinished {
        status: RunStatus,
    },
}

/// A live, best-effort event subscription that does not own the run or result.
pub struct RunEventSubscription {
    pub(super) receiver: Option<broadcast::Receiver<AgentEvent>>,
}

/// The observer fell behind and older events were overwritten.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Run event observer missed {missed} events")]
pub struct RunEventsLagged {
    pub missed: u64,
}

impl RunEventSubscription {
    /// Receives the next event, or `None` once the run ends and the buffer drains.
    ///
    /// On lag, calling `recv` again resumes at the oldest available event.
    /// An interrupted model turn or tool may not emit its own completion event;
    /// use the terminal run status to distinguish cancellation from failure.
    pub async fn recv(&mut self) -> Result<Option<AgentEvent>, RunEventsLagged> {
        let Some(receiver) = &mut self.receiver else {
            return Ok(None);
        };
        match receiver.recv().await {
            Ok(event) => Ok(Some(event)),
            Err(broadcast::error::RecvError::Closed) => Ok(None),
            Err(broadcast::error::RecvError::Lagged(missed)) => Err(RunEventsLagged { missed }),
        }
    }
}
