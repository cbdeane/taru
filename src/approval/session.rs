use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{ApprovalDecision, ApprovalResponse, Remember};
use crate::error::ProviderError;

const MAX_ACTION_BYTES: usize = 64 * 1024;
const MAX_REMEMBERED: usize = 128;

/// Identifies an application-owned approval session. It grants no authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ApprovalSessionId(Uuid);

impl std::fmt::Display for ApprovalSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// An in-process scope for one authorized review context.
///
/// Give each reviewer and application session a separate handle. Only trusted
/// application code should attach it to runs. Close it when that scope ends.
#[derive(Clone)]
pub struct ApprovalSession(Arc<Session>);

struct Session {
    id: ApprovalSessionId,
    closed: CancellationToken,
    remembered: Mutex<Remembered>,
}

#[derive(Default)]
struct Remembered {
    revision: u64,
    actions: HashMap<Action, Decisions>,
}

#[derive(Default)]
struct Decisions {
    approval: bool,
    denial: bool,
}

impl Decisions {
    fn matching(&self, remember: Remember) -> Option<ApprovalDecision> {
        if self.denial && matches!(remember, Remember::Denial | Remember::Either) {
            Some(ApprovalDecision::Deny)
        } else if self.approval && matches!(remember, Remember::Approval | Remember::Either) {
            Some(ApprovalDecision::Approve)
        } else {
            None
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Action {
    agent: Uuid,
    tool: String,
    arguments: String,
}

pub(crate) struct ActionStamp {
    action: Action,
    revision: u64,
}

impl ApprovalSession {
    pub fn new() -> Self {
        Self(Arc::new(Session {
            id: ApprovalSessionId(Uuid::new_v4()),
            closed: CancellationToken::new(),
            remembered: Mutex::new(Remembered::default()),
        }))
    }

    pub fn id(&self) -> ApprovalSessionId {
        self.0.id
    }

    /// Removes all preferences; already pending reviews cannot add them back.
    pub fn revoke_all(&self) {
        let mut remembered = self
            .0
            .remembered
            .lock()
            .expect("approval session lock poisoned");
        remembered.actions.clear();
        remembered.revision += 1;
    }

    /// Ends the session and wakes any reviews still waiting in it.
    pub fn close(&self) {
        self.0.closed.cancel();
        self.revoke_all();
    }

    pub(crate) fn close_token(&self) -> CancellationToken {
        self.0.closed.clone()
    }

    pub(crate) fn ensure_open(&self) -> Result<(), ProviderError> {
        if self.0.closed.is_cancelled() {
            return Err(ProviderError::ApprovalSessionClosed);
        }
        Ok(())
    }

    pub(crate) fn lookup(
        &self,
        agent: Uuid,
        tool: &str,
        mut arguments: Value,
        allowed: Remember,
    ) -> Result<Option<(ActionStamp, Option<ApprovalDecision>)>, ProviderError> {
        arguments.sort_all_objects();
        let arguments = arguments.to_string();
        let remembered = self
            .0
            .remembered
            .lock()
            .expect("approval session lock poisoned");
        self.ensure_open()?;
        if arguments.len() > MAX_ACTION_BYTES {
            return Ok(None);
        }
        let action = Action {
            agent,
            tool: tool.into(),
            arguments,
        };
        let decision = remembered
            .actions
            .get(&action)
            .and_then(|entry| entry.matching(allowed));
        Ok(Some((
            ActionStamp {
                action,
                revision: remembered.revision,
            },
            decision,
        )))
    }

    pub(crate) fn resolve(
        &self,
        stamp: ActionStamp,
        response: ApprovalResponse,
        allowed: Remember,
    ) -> Result<ApprovalDecision, ProviderError> {
        let mut remembered = self
            .0
            .remembered
            .lock()
            .expect("approval session lock poisoned");
        self.ensure_open()?;
        let decision = response.decision();
        if response.remembered() {
            if remembered.revision != stamp.revision {
                return Err(ProviderError::ApprovalPreferencesRevoked);
            }
            if remembered.actions.len() >= MAX_REMEMBERED
                && !remembered.actions.contains_key(&stamp.action)
            {
                return Err(ProviderError::ApprovalSessionFull);
            }
            let entry = remembered.actions.entry(stamp.action.clone()).or_default();
            match decision {
                ApprovalDecision::Approve => entry.approval = true,
                ApprovalDecision::Deny => entry.denial = true,
            }
        }
        if remembered
            .actions
            .get(&stamp.action)
            .and_then(|entry| entry.matching(allowed))
            == Some(ApprovalDecision::Deny)
        {
            return Ok(ApprovalDecision::Deny);
        }
        Ok(decision)
    }
}

impl Default for ApprovalSession {
    fn default() -> Self {
        Self::new()
    }
}
