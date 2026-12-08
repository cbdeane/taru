use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{RunId, error::ProviderError};

mod inbox;
mod session;

pub use inbox::{ApprovalInbox, ApprovalSubmitError};
pub(crate) use session::ActionStamp;
pub use session::{ApprovalSession, ApprovalSessionId};

/// The answers a tool permits a reviewer to remember.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remember {
    Approval,
    Denial,
    Either,
}

/// The review requirement for one validated invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalRule {
    NoReview,
    AskEveryTime,
    AskAndRemember(Remember),
}

/// How long an in-process approval request may wait.
#[derive(Debug, Clone, Copy)]
pub enum ApprovalWait {
    Timeout(Duration),
    UntilResolved,
}

/// Identifies a pending request. It does not authorize a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ApprovalRequestId(Uuid);

impl ApprovalRequestId {
    pub(crate) fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Display for ApprovalRequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::str::FromStr for ApprovalRequestId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

/// A request to approve one validated tool invocation.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub id: ApprovalRequestId,
    pub run_id: RunId,
    pub call_id: String,
    pub tool: String,
    pub description: String,
    /// A developer-supplied preview; argument values are otherwise omitted.
    pub preview: Option<String>,
    pub session_id: Option<ApprovalSessionId>,
    /// `None` means that only one-time responses are accepted.
    pub remember: Option<Remember>,
}

/// A one-time decision supplied by the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approve,
    Deny,
}

/// An explicit review response, optionally including a session preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalResponse {
    ApproveOnce,
    DenyOnce,
    ApproveAndRemember,
    DenyAndRemember,
}

impl ApprovalResponse {
    pub(crate) fn allowed(self, remember: Option<Remember>) -> bool {
        match self {
            Self::ApproveOnce | Self::DenyOnce => true,
            Self::ApproveAndRemember => {
                matches!(remember, Some(Remember::Approval | Remember::Either))
            }
            Self::DenyAndRemember => matches!(remember, Some(Remember::Denial | Remember::Either)),
        }
    }

    pub(crate) fn decision(self) -> ApprovalDecision {
        match self {
            Self::ApproveOnce | Self::ApproveAndRemember => ApprovalDecision::Approve,
            Self::DenyOnce | Self::DenyAndRemember => ApprovalDecision::Deny,
        }
    }

    pub(crate) fn remembered(self) -> bool {
        matches!(self, Self::ApproveAndRemember | Self::DenyAndRemember)
    }
}

type ReviewFuture = BoxFuture<'static, Result<ApprovalResponse, ProviderError>>;

#[derive(Clone)]
pub(crate) struct ApprovalHandler {
    wait: ApprovalWait,
    handler: Arc<dyn Fn(ApprovalRequest, ReviewWindow) -> ReviewFuture + Send + Sync>,
}

#[derive(Clone)]
struct ReviewWindow {
    deadline: Option<Instant>,
    cancellation: CancellationToken,
    session_closed: Option<CancellationToken>,
}

impl ReviewWindow {
    fn is_open(&self) -> bool {
        self.deadline
            .is_none_or(|deadline| Instant::now() < deadline)
            && !self.cancellation.is_cancelled()
            && !self
                .session_closed
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }
}

impl ApprovalHandler {
    pub(crate) fn new<F, Fut>(wait: ApprovalWait, handler: F) -> Self
    where
        F: Fn(ApprovalRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ApprovalResponse> + Send + 'static,
    {
        Self {
            wait,
            handler: Arc::new(move |request, _| {
                let response = handler(request);
                Box::pin(async move { Ok(response.await) })
            }),
        }
    }

    pub(crate) fn inbox(wait: ApprovalWait, inbox: ApprovalInbox) -> Self {
        Self {
            wait,
            handler: Arc::new(move |request, window| {
                let inbox = inbox.clone();
                Box::pin(async move { inbox.review(request, window).await })
            }),
        }
    }

    pub(crate) async fn request(
        &self,
        request: ApprovalRequest,
        cancellation: &CancellationToken,
        session: Option<&ApprovalSession>,
    ) -> Result<ApprovalResponse, ProviderError> {
        let tool = request.tool.clone();
        let remember = request.remember;
        let deadline = match self.wait {
            ApprovalWait::Timeout(duration) => Some(
                Instant::now()
                    .checked_add(duration)
                    .ok_or_else(|| ProviderError::ApprovalDeadlineInvalid(tool.clone()))?,
            ),
            ApprovalWait::UntilResolved => None,
        };
        let window = ReviewWindow {
            deadline,
            cancellation: cancellation.clone(),
            session_closed: session.map(ApprovalSession::close_token),
        };
        let review = async {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(ProviderError::ApprovalExpired(tool.clone()));
            }
            let response = async { (self.handler)(request, window.clone()).await };
            let decision = match deadline {
                Some(deadline) => timeout_at(deadline, response)
                    .await
                    .map_err(|_| ProviderError::ApprovalExpired(tool.clone()))?,
                None => response.await,
            };
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(ProviderError::ApprovalExpired(tool.clone()));
            }
            decision
        };
        let result = match &window.session_closed {
            Some(closed) => closed
                .run_until_cancelled(review)
                .await
                .unwrap_or(Err(ProviderError::ApprovalSessionClosed)),
            None => review.await,
        };
        if cancellation.is_cancelled() {
            return Err(ProviderError::RunCancelled);
        }
        if window
            .session_closed
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(ProviderError::ApprovalSessionClosed);
        }
        let response = result?;
        if !response.allowed(remember) {
            return Err(ProviderError::ApprovalResponseNotAllowed(tool));
        }
        Ok(response)
    }
}
