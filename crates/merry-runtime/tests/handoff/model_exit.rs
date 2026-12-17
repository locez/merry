use super::{
    EVENT_TIMEOUT, HandoffHarness, RecordingProvider, runtime_builder, text_response,
    tool_call_output, tool_response, wait_for_event_until, wait_for_plan_approved,
    wait_for_plan_review_pause, wait_for_tool_diagnostic, write_workspace_plan,
};
use merry_core::{
    AgentRunState, ApprovalScope, PlanDocumentStatus, PlanModeState, PlanReviewDecision,
    RuntimeEvent,
};
use merry_runtime::{PermissionReviewMode, PermissionedAction, SessionHandoffMode};
use serde_json::json;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::time::timeout;

#[tokio::test(flavor = "current_thread")]
async fn model_exit_plan_mode_blocks_self_approval_and_allows_verbal_approval_in_review_box() {
    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-140000-verbal-ok.md";
    write_workspace_plan(
        workspace.path(),
        plan_rel,
        "# Verbal Approval Plan\n\nImplement cleanly.\n",
    );

    let provider = Arc::new(RecordingProvider::new(
        "verbal-approve-provider",
        vec![
            tool_response(vec![tool_call_output(
                "c-self-approve",
                "exit_plan_mode",
                json!({ "action": "approve", "file_path": plan_rel }),
            )]),
            tool_response(vec![tool_call_output(
                "c-submit-review",
                "exit_plan_mode",
                json!({ "file_path": plan_rel }),
            )]),
            tool_response(vec![tool_call_output(
                "c-approve-after-ok",
                "exit_plan_mode",
                json!({ "action": "approve" }),
            )]),
            text_response("Plan approved in place; proceeding with implementation."),
        ],
    ));
    let runtime = runtime_builder("session-verbal-ok", provider.clone(), workspace.path())
        .build()
        .expect("runtime builds");
    runtime.set_plan_mode(true, false).await.expect("arm plan");
    let mut h = HandoffHarness::start(runtime.clone(), provider.clone(), None);

    h.input.submit("Plan the module.").await.expect("submit");
    let mut self_approve_failed = false;
    let mut awaiting_plan_id = None;
    let plan_id =
        wait_for_event_until(
            &mut h.events,
            "self-approve reject + review",
            |event| match event {
                RuntimeEvent::ToolCallFinished { result, .. }
                    if result.call_id().as_str() == "c-self-approve" =>
                {
                    assert_eq!(
                        result.diagnostic().expect("self-approve fails").code(),
                        "plan_approval_requires_user_response"
                    );
                    self_approve_failed = true;
                    None
                }
                RuntimeEvent::PlanApprovalRequested { plan, .. } => {
                    awaiting_plan_id = Some(plan.summary.id);
                    None
                }
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                } => awaiting_plan_id.take(),
                _ => None,
            },
        )
        .await;
    assert!(self_approve_failed);

    h.control
        .resolve_plan_review(
            plan_id.clone(),
            PlanReviewDecision::ChangesRequested {
                feedback: "ok".to_owned(),
            },
        )
        .await
        .expect("send review reply");

    let (reviewed_id, _) = wait_for_plan_approved(&mut h.events, false).await;
    assert_eq!(reviewed_id, plan_id);

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 4);
    let turn2_json = serde_json::to_string(&requests[2]).expect("serialize turn 2");
    assert!(
        turn2_json.contains("Decide the appropriate action from the user's message")
            && !turn2_json.contains("The user requested changes to plan")
    );

    let snapshot = runtime.plan_session_snapshot().await;
    assert_eq!(snapshot.mode, PlanModeState::Inactive);
    assert_eq!(snapshot.plans[0].status, PlanDocumentStatus::Approved);
    assert_eq!(snapshot.plans[0].revision, 1);

    h.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn model_exit_plan_mode_approve_and_handoff_uses_host_permission_review_and_stops_session_a()
{
    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-143000-model-handoff.md";
    write_workspace_plan(
        workspace.path(),
        plan_rel,
        "# Model Handoff Plan\n\nSteps.\n",
    );

    let mut h = HandoffHarness::start_with_host(
        "session-model-handoff",
        workspace.path(),
        vec![
            tool_response(vec![tool_call_output(
                "c-review",
                "exit_plan_mode",
                json!({ "file_path": plan_rel }),
            )]),
            tool_response(vec![tool_call_output(
                "c-handoff-1",
                "exit_plan_mode",
                json!({
                    "action": "approve_and_handoff",
                    "handoff_mode": "orchestrate",
                    "reason": "Clean context for multi-slice implementation"
                }),
            )]),
            tool_response(vec![tool_call_output(
                "c-handoff-2",
                "exit_plan_mode",
                json!({
                    "action": "approve_and_handoff",
                    "handoff_mode": "direct",
                    "reason": "Start clean direct execution"
                }),
            )]),
            text_response("UNEXPECTED_POST_HANDOFF_MODEL_STEP"),
        ],
        PermissionReviewMode::HostDecisionOnly,
        true,
    )
    .await;

    h.input
        .submit("Draft the handoff plan.")
        .await
        .expect("submit");
    let plan_id = wait_for_plan_review_pause(&mut h.events).await;

    h.input
        .submit("ok, go ahead with a clean session")
        .await
        .expect("chat ok");

    let req1 = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
        .await
        .expect("perm 1 timeout")
        .expect("permission request 1");
    assert!(!req1.request().is_high_risk());
    assert!(!req1.request().allows_session_scope());
    assert!(!req1.request().allows_workspace_persistence());
    assert_eq!(
        req1.request().action(),
        &PermissionedAction::SessionHandoff {
            title: "Model Handoff Plan".to_owned(),
            source_file: plan_rel.to_owned(),
            source_is_workspace_file: true,
            launch_mode: SessionHandoffMode::Orchestrate,
            plan_previously_reviewed: true,
        }
    );
    req1.deny_with_note("Declined orchestrate", Some("use direct mode".to_owned()))
        .expect("deny 1");

    let req2 = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
        .await
        .expect("perm 2 timeout")
        .expect("permission request 2");
    assert_eq!(
        req2.request().action(),
        &PermissionedAction::SessionHandoff {
            title: "Model Handoff Plan".to_owned(),
            source_file: plan_rel.to_owned(),
            source_is_workspace_file: true,
            launch_mode: SessionHandoffMode::Direct,
            plan_previously_reviewed: true,
        }
    );
    req2.approve_with_scope_and_note(
        ApprovalScope::Once,
        "Approved once",
        Some("run unit tests first".to_owned()),
    )
    .expect("approve 2");

    let mut saw_denied_tool = false;
    let mut saw_approved = false;
    wait_for_event_until(
        &mut h.events,
        "deny + approve handoff",
        |event| match event {
            RuntimeEvent::ToolCallFinished { result, .. }
                if result.call_id().as_str() == "c-handoff-1" =>
            {
                let diag = result.diagnostic().expect("denied handoff fails");
                assert_eq!(diag.code(), "handoff_denied");
                assert!(diag.message().contains("use direct mode"));
                saw_denied_tool = true;
                None
            }
            RuntimeEvent::PlanReviewed {
                plan_id: reviewed_id,
                decision:
                    PlanReviewDecision::Approved {
                        note,
                        handoff: true,
                    },
                ..
            } => {
                assert_eq!(reviewed_id, plan_id);
                assert_eq!(note.as_deref(), Some("run unit tests first"));
                saw_approved = true;
                None
            }
            RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            } if saw_approved => Some(()),
            _ => None,
        },
    )
    .await;
    assert!(saw_denied_tool);

    let staged = h
        .runtime
        .take_pending_session_handoff()
        .expect("runtime stages PendingSessionHandoff");
    assert_eq!(staged.source_file, plan_rel);
    assert!(staged.source_is_workspace_file);
    assert_eq!(staged.title, "Model Handoff Plan");
    assert!(staged.content.contains("Steps."));
    assert_eq!(staged.user_note.as_deref(), Some("run unit tests first"));
    assert_eq!(staged.launch_mode, SessionHandoffMode::Direct);
    assert!(h.runtime.take_pending_session_handoff().is_none());

    let provider = h.provider.clone();
    let runtime = h.runtime.clone();
    h.close().await;

    assert_eq!(provider.recorded_requests().len(), 3);
    let snapshot = runtime.plan_session_snapshot().await;
    assert_eq!(snapshot.mode, PlanModeState::Inactive);
    assert_eq!(snapshot.plans[0].status, PlanDocumentStatus::Approved);
}

#[tokio::test(flavor = "current_thread")]
async fn model_exit_plan_mode_abandon_requires_followup_user_turn_then_exits_cleanly() {
    let workspace = tempdir().expect("workspace");
    let provider = Arc::new(RecordingProvider::new(
        "abandon-provider",
        vec![
            tool_response(vec![tool_call_output(
                "c-abandon-early",
                "exit_plan_mode",
                json!({ "action": "abandon" }),
            )]),
            text_response("Let me know if you still want a plan."),
            tool_response(vec![tool_call_output(
                "c-abandon-ok",
                "exit_plan_mode",
                json!({ "action": "abandon" }),
            )]),
            text_response("Exited Plan Mode; ready to edit directly."),
        ],
    ));
    let runtime = runtime_builder("session-abandon-plan", provider.clone(), workspace.path())
        .build()
        .expect("runtime builds");
    runtime.set_plan_mode(true, false).await.expect("arm plan");
    let mut h = HandoffHarness::start(runtime.clone(), provider, None);

    h.input.submit("Plan feature X.").await.expect("turn 1");
    assert_eq!(
        wait_for_tool_diagnostic(&mut h.events, "c-abandon-early").await,
        "plan_abandon_requires_user_response"
    );
    assert_eq!(
        runtime.plan_session_snapshot().await.mode,
        PlanModeState::Active
    );

    h.input
        .submit("Never mind, skip planning and edit directly.")
        .await
        .expect("turn 2");
    let mut saw_inactive = false;
    wait_for_event_until(
        &mut h.events,
        "plan abandon inactive",
        |event| match event {
            RuntimeEvent::PlanModeChanged {
                mode: PlanModeState::Inactive,
                ..
            } => {
                saw_inactive = true;
                None
            }
            RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            } if saw_inactive => Some(()),
            _ => None,
        },
    )
    .await;
    assert_eq!(
        runtime.plan_session_snapshot().await.mode,
        PlanModeState::Inactive
    );
    h.close().await;
}
