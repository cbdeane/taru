use std::sync::{Arc, Mutex};

use tokio::sync::{oneshot, watch};

use super::{ApprovalRequest, ApprovalRequestId, ApprovalResponse, ReviewWindow};
use crate::error::ProviderError;

const MAX_PENDING: usize = 128;

/// An in-process queue of reviews for trusted application code.
///
/// Authenticate and authorize reviewers before returning requests or accepting decisions.
#[derive(Clone)]
pub struct ApprovalInbox(Arc<Inbox>);

struct Inbox {
    pending: Mutex<Vec<Pending>>,
    changes: watch::Sender<()>,
}

struct Pending {
    request: ApprovalRequest,
    window: ReviewWindow,
    reply: oneshot::Sender<ApprovalResponse>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalSubmitError {
    #[error("This approval request is no longer pending")]
    NotPending,
    #[error("This response is not allowed for the pending request")]
    ResponseNotAllowed,
}

impl ApprovalInbox {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Inbox {
            pending: Mutex::new(Vec::new()),
            changes: watch::channel(()).0,
        }))
    }

    /// Subscribe before taking a snapshot to avoid missing newly pending reviews.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.0.changes.subscribe()
    }

    /// Returns a snapshot of unresolved, unexpired requests.
    pub fn pending(&self) -> Vec<ApprovalRequest> {
        self.0
            .pending
            .lock()
            .expect("approval inbox lock poisoned")
            .iter()
            .filter(|pending| pending.window.is_open())
            .map(|pending| pending.request.clone())
            .collect()
    }

    /// Submits a decision once. This acknowledges receipt, not tool execution.
    pub fn respond(
        &self,
        id: ApprovalRequestId,
        response: ApprovalResponse,
    ) -> Result<(), ApprovalSubmitError> {
        let mut pending = self.0.pending.lock().expect("approval inbox lock poisoned");
        let index = pending
            .iter()
            .position(|entry| entry.request.id == id && entry.window.is_open())
            .ok_or(ApprovalSubmitError::NotPending)?;
        if !response.allowed(pending[index].request.remember) {
            return Err(ApprovalSubmitError::ResponseNotAllowed);
        }
        let entry = pending.remove(index);
        self.0.changes.send_replace(());
        entry
            .reply
            .send(response)
            .map_err(|_| ApprovalSubmitError::NotPending)
    }

    pub(super) async fn review(
        &self,
        request: ApprovalRequest,
        window: ReviewWindow,
    ) -> Result<ApprovalResponse, ProviderError> {
        let id = request.id;
        let (reply, decision) = oneshot::channel();
        {
            let mut pending = self.0.pending.lock().expect("approval inbox lock poisoned");
            if pending.len() >= MAX_PENDING {
                return Err(ProviderError::ApprovalInboxFull);
            }
            pending.push(Pending {
                request,
                window,
                reply,
            });
            self.0.changes.send_replace(());
        }
        let _pending = PendingGuard { inbox: self, id };
        decision
            .await
            .map_err(|_| ProviderError::ApprovalInboxClosed)
    }
}

struct PendingGuard<'a> {
    inbox: &'a ApprovalInbox,
    id: ApprovalRequestId,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        let inbox = &self.inbox.0;
        let mut pending = inbox.pending.lock().expect("approval inbox lock poisoned");
        if let Some(index) = pending.iter().position(|entry| entry.request.id == self.id) {
            pending.remove(index);
            inbox.changes.send_replace(());
        }
    }
}
