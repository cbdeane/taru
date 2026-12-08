use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::stream;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::*;
use crate::provider::{ModelEvent, ModelStream, ModelToolCall, Provider};
use crate::{Tool, ToolDiscovery, tool};

static INVOCATIONS: AtomicUsize = AtomicUsize::new(0);
const WAIT: Duration = Duration::from_secs(30);

#[tool(description = "Publish a record", approval = "required", approval_preview = self::publish_preview)]
async fn publish(target: String, body: String) -> Result<String, &'static str> {
    INVOCATIONS.fetch_add(1, Ordering::Relaxed);
    Ok(format!("{target}: {body}"))
}

fn publish_preview(target: &str, _body: &str) -> String {
    format!("Publish to {target}")
}

#[tool(description = "Restricted action", approval = "required")]
async fn restricted(secret: String) -> Result<String, &'static str> {
    drop(secret);
    panic!("the restricted tool must not be invoked")
}

struct ToolProvider {
    name: &'static str,
    arguments: Value,
}

impl Provider for ToolProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let event = match request.messages.last() {
            Some(ConversationItem::Message(_)) => ModelEvent::ToolCall(ModelToolCall {
                call_id: "call_1".into(),
                name: self.name.into(),
                arguments: self.arguments.clone(),
            }),
            Some(ConversationItem::ToolResult { call_id, output }) => {
                assert_eq!(call_id, "call_1");
                assert_eq!(*output, json!("staging: private body"));
                ModelEvent::TextDelta("Done.".into())
            }
            _ => panic!("unexpected conversation"),
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

fn agent(tool: Tool, name: &'static str, arguments: Value) -> Agent {
    Agent::builder()
        .provider(ToolProvider { name, arguments })
        .model("fake-model")
        .tool(tool, ToolDiscovery::Eager)
        .build()
        .unwrap()
}

type Review = (ApprovalRequest, oneshot::Sender<ApprovalDecision>);

fn interactive_runtime() -> (AgentRuntime, mpsc::UnboundedReceiver<Review>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let runtime = AgentRuntime::new().with_approval_handler(WAIT, move |request| {
        let sender = sender.clone();
        async move {
            let (decide, decision) = oneshot::channel();
            if sender.send((request, decide)).is_err() {
                return ApprovalDecision::Deny;
            }
            decision.await.unwrap_or(ApprovalDecision::Deny)
        }
    });
    (runtime, receiver)
}

#[tokio::test(start_paused = true)]
async fn approval_waits_then_invokes_once_with_the_original_arguments() {
    let agent = agent(
        publish::tool(),
        "publish",
        json!({ "target": "staging", "body": "private body" }),
    );
    let (runtime, mut reviews) = interactive_runtime();
    let run = runtime.start(&agent, "Publish").await.unwrap();
    let mut status = run.subscribe_status();
    let mut events = run.subscribe_events();
    let (request, decide) = timeout(Duration::from_secs(5), reviews.recv())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(status.current(), RunStatus::WaitingForApproval);
    assert_eq!(INVOCATIONS.load(Ordering::Relaxed), 0);
    assert_eq!(request.run_id, run.id());
    assert_eq!(request.call_id, "call_1");
    assert_eq!(request.tool, "publish");
    assert_eq!(request.preview.as_deref(), Some("Publish to staging"));
    decide.send(ApprovalDecision::Approve).unwrap();

    assert_eq!(run.result().await.unwrap().text(), "Done.");
    assert_eq!(INVOCATIONS.load(Ordering::Relaxed), 1);
    assert_eq!(status.current(), RunStatus::Succeeded);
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
            AgentEvent::ApprovalRequested,
            AgentEvent::ToolStarted { turn: 1, call: 1 },
            AgentEvent::ToolFinished {
                turn: 1,
                call: 1,
                succeeded: true
            },
            AgentEvent::ModelTurnStarted { turn: 2 },
            AgentEvent::ModelTurnCompleted { turn: 2 },
            AgentEvent::RunFinished {
                status: RunStatus::Succeeded
            },
        ],
    );
}

#[tokio::test(start_paused = true)]
async fn restricted_invocations_fail_closed() {
    let approved_agent = agent(
        restricted::tool(),
        "restricted",
        json!({"secret":"private"}),
    );
    assert!(matches!(
        AgentRuntime::new().run(&approved_agent, "Request").await,
        Err(ProviderError::ApprovalUnavailable(_))
    ));

    let (runtime, mut reviews) = interactive_runtime();
    let invalid = agent(restricted::tool(), "restricted", json!({"secret":123}));
    assert!(matches!(
        runtime.run(&invalid, "Request").await,
        Err(ProviderError::InvalidToolArguments { .. })
    ));
    assert!(reviews.try_recv().is_err());

    let run = runtime.start(&approved_agent, "Deny").await.unwrap();
    let (request, decide) = reviews.recv().await.unwrap();
    assert!(request.preview.is_none());
    assert_eq!(request.description, "Restricted action");
    decide.send(ApprovalDecision::Deny).unwrap();
    assert!(matches!(
        run.result().await,
        Err(ProviderError::ApprovalDenied(_))
    ));

    let run = runtime.start(&approved_agent, "Expire").await.unwrap();
    let (_, decide) = reviews.recv().await.unwrap();
    tokio::time::advance(WAIT).await;
    assert!(matches!(
        run.result().await,
        Err(ProviderError::ApprovalExpired(_))
    ));
    assert!(decide.send(ApprovalDecision::Approve).is_err());

    let run = runtime.start(&approved_agent, "Cancel").await.unwrap();
    let (_, decide) = reviews.recv().await.unwrap();
    assert!(runtime.cancel(run.id()));
    // Even a decision immediately after the cancellation request cannot invoke the tool.
    let _ = decide.send(ApprovalDecision::Approve);
    assert!(matches!(
        run.result().await,
        Err(ProviderError::RunCancelled)
    ));
}

#[tool(description = "Deploy an artifact", approval_policy = deploy_review)]
async fn deploy(target: String, version: String) -> Result<String, &'static str> {
    Ok(format!("{target}:{version}"))
}

fn deploy_review(target: &str, _version: &str) -> ApprovalRule {
    match target {
        "dry-run" => ApprovalRule::NoReview,
        "staging" => ApprovalRule::AskAndRemember(Remember::Either),
        "preview" => ApprovalRule::AskAndRemember(Remember::Denial),
        _ => ApprovalRule::AskEveryTime,
    }
}

struct DeployProvider;

impl Provider for DeployProvider {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let event = match request.messages.last() {
            Some(ConversationItem::Message(message)) => {
                let (target, version) = message.content.split_once(':').unwrap();
                ModelEvent::ToolCall(ModelToolCall {
                    call_id: "deploy_call".into(),
                    name: "deploy".into(),
                    arguments: json!({ "target": target, "version": version }),
                })
            }
            Some(ConversationItem::ToolResult { output, .. }) => {
                ModelEvent::TextDelta(output.as_str().unwrap().into())
            }
            _ => panic!("unexpected conversation"),
        };
        Ok(Box::pin(stream::iter([
            Ok(event),
            Ok(ModelEvent::Completed),
        ])))
    }
}

fn deployment_agent() -> Agent {
    Agent::builder()
        .provider(DeployProvider)
        .model("fake-model")
        .tool(deploy::tool(), ToolDiscovery::Eager)
        .build()
        .unwrap()
}

async fn pending_review(inbox: &ApprovalInbox, run: &RunHandle) -> ApprovalRequest {
    let mut changes = inbox.subscribe();
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(request) = inbox
                .pending()
                .into_iter()
                .find(|request| request.run_id == run.id())
            {
                break request;
            }
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("review was not submitted to the inbox")
}

#[tokio::test(start_paused = true)]
async fn remembers_matching_approvals_and_denials_only_in_the_same_scope() {
    let (runtime, inbox) = AgentRuntime::new().with_approval_inbox(ApprovalWait::UntilResolved);
    let agent = deployment_agent();
    let session = ApprovalSession::new();

    let run = runtime
        .start_in_session(&agent, "preview:v1", &session)
        .await
        .unwrap();
    let request = pending_review(&inbox, &run).await;
    assert_eq!(request.session_id, Some(session.id()));
    assert_eq!(request.remember, Some(Remember::Denial));
    assert_eq!(
        inbox.respond(request.id, ApprovalResponse::ApproveAndRemember),
        Err(crate::ApprovalSubmitError::ResponseNotAllowed)
    );
    let request_id = request.id.to_string().parse().unwrap();
    inbox
        .respond(request_id, ApprovalResponse::DenyAndRemember)
        .unwrap();
    assert_eq!(
        inbox.respond(request.id, ApprovalResponse::ApproveOnce),
        Err(crate::ApprovalSubmitError::NotPending)
    );
    assert!(matches!(
        run.result().await,
        Err(ProviderError::ApprovalDenied(_))
    ));
    let repeat = timeout(WAIT, runtime.run_in_session(&agent, "preview:v1", &session))
        .await
        .unwrap();
    assert!(matches!(repeat, Err(ProviderError::ApprovalDenied(_))));

    let other_session = ApprovalSession::new();
    let other_agent = deployment_agent();
    for (selected_agent, target, scope) in [
        (&agent, "preview:v2", &session),
        (&agent, "preview:v1", &other_session),
        (&other_agent, "preview:v1", &session),
    ] {
        let run = runtime
            .start_in_session(selected_agent, target, scope)
            .await
            .unwrap();
        let request = pending_review(&inbox, &run).await;
        inbox
            .respond(request.id, ApprovalResponse::ApproveOnce)
            .unwrap();
        assert_eq!(run.result().await.unwrap().text(), target);
    }

    let run = runtime
        .start_in_session(&agent, "staging:v1", &session)
        .await
        .unwrap();
    let request = pending_review(&inbox, &run).await;
    inbox
        .respond(request.id, ApprovalResponse::ApproveAndRemember)
        .unwrap();
    assert_eq!(run.result().await.unwrap().text(), "staging:v1");
    let repeat = timeout(WAIT, runtime.run_in_session(&agent, "staging:v1", &session))
        .await
        .unwrap();
    assert_eq!(repeat.unwrap().text(), "staging:v1");

    session.revoke_all();
    let run = runtime
        .start_in_session(&agent, "staging:v1", &session)
        .await
        .unwrap();
    let request = pending_review(&inbox, &run).await;
    inbox
        .respond(request.id, ApprovalResponse::DenyOnce)
        .unwrap();
    assert!(matches!(
        run.result().await,
        Err(ProviderError::ApprovalDenied(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn inbox_supports_indefinite_waits_but_only_permitted_responses() {
    let (runtime, inbox) = AgentRuntime::new().with_approval_inbox(ApprovalWait::UntilResolved);
    let agent = deployment_agent();
    let session = ApprovalSession::new();
    assert_eq!(
        runtime.run(&agent, "dry-run:v1").await.unwrap().text(),
        "dry-run:v1"
    );

    let run = runtime.start(&agent, "staging:v1").await.unwrap();
    let request = pending_review(&inbox, &run).await;
    assert_eq!(request.remember, None);
    inbox
        .respond(request.id, ApprovalResponse::ApproveOnce)
        .unwrap();
    assert_eq!(run.result().await.unwrap().text(), "staging:v1");

    for _ in 0..2 {
        let run = runtime
            .start_in_session(&agent, "production:v1", &session)
            .await
            .unwrap();
        let request = pending_review(&inbox, &run).await;
        assert_eq!(request.remember, None);
        tokio::time::advance(Duration::from_secs(86_400)).await;
        inbox
            .respond(request.id, ApprovalResponse::ApproveOnce)
            .unwrap();
        assert_eq!(run.result().await.unwrap().text(), "production:v1");
    }

    let run = runtime
        .start_in_session(&agent, "staging:v1", &session)
        .await
        .unwrap();
    let request = pending_review(&inbox, &run).await;
    session.close();
    assert_eq!(
        inbox.respond(request.id, ApprovalResponse::ApproveAndRemember),
        Err(crate::ApprovalSubmitError::NotPending)
    );
    assert!(matches!(
        run.result().await,
        Err(ProviderError::ApprovalSessionClosed)
    ));
    assert!(inbox.pending().is_empty());
}

#[tokio::test(start_paused = true)]
async fn inbox_drops_expired_and_cancelled_requests() {
    let (runtime, inbox) = AgentRuntime::new().with_approval_inbox(ApprovalWait::Timeout(WAIT));
    let agent = deployment_agent();

    let run = runtime.start(&agent, "production:v1").await.unwrap();
    let request = pending_review(&inbox, &run).await;
    tokio::time::advance(WAIT).await;
    assert!(matches!(
        run.result().await,
        Err(ProviderError::ApprovalExpired(_))
    ));
    assert_eq!(
        inbox.respond(request.id, ApprovalResponse::ApproveOnce),
        Err(crate::ApprovalSubmitError::NotPending)
    );
    assert!(inbox.pending().is_empty());

    let run = runtime.start(&agent, "production:v1").await.unwrap();
    let request = pending_review(&inbox, &run).await;
    assert!(runtime.cancel(run.id()));
    assert_eq!(
        inbox.respond(request.id, ApprovalResponse::ApproveOnce),
        Err(crate::ApprovalSubmitError::NotPending)
    );
    assert!(matches!(
        run.result().await,
        Err(ProviderError::RunCancelled)
    ));
    assert!(inbox.pending().is_empty());
}

#[tokio::test(start_paused = true)]
async fn concurrent_denial_wins_and_revoked_preferences_cannot_be_restored() {
    let (runtime, inbox) = AgentRuntime::new().with_approval_inbox(ApprovalWait::UntilResolved);
    let agent = deployment_agent();
    let session = ApprovalSession::new();
    let first = runtime
        .start_in_session(&agent, "staging:v1", &session)
        .await
        .unwrap();
    let second = runtime
        .start_in_session(&agent, "staging:v1", &session)
        .await
        .unwrap();
    let first_request = pending_review(&inbox, &first).await;
    let second_request = pending_review(&inbox, &second).await;
    assert_ne!(first_request.id, second_request.id);
    inbox
        .respond(first_request.id, ApprovalResponse::DenyAndRemember)
        .unwrap();
    assert!(matches!(
        first.result().await,
        Err(ProviderError::ApprovalDenied(_))
    ));
    inbox
        .respond(second_request.id, ApprovalResponse::ApproveAndRemember)
        .unwrap();
    assert!(matches!(
        second.result().await,
        Err(ProviderError::ApprovalDenied(_))
    ));

    let run = runtime
        .start_in_session(&agent, "staging:v2", &session)
        .await
        .unwrap();
    let request = pending_review(&inbox, &run).await;
    session.revoke_all();
    inbox
        .respond(request.id, ApprovalResponse::ApproveAndRemember)
        .unwrap();
    assert!(matches!(
        run.result().await,
        Err(ProviderError::ApprovalPreferencesRevoked)
    ));
}
