//! Permission review modes, trust levels, and host fallback.
//!
//! These tests cover who decides when the model does not: fail-closed
//! behaviour without a reviewer, host-decision and deny-all modes, and the
//! escalation path from a model denial or failure to the configured host
//! admission source.

use crate::{
    HostFallbackReason, PermissionAdmissionReviewSource, PermissionReviewMode, RuntimeModelRole,
    RuntimeTrustLevel,
    runtime::{
        RuntimeBuilder,
        tests::support::{
            common::{named_model, permission_review_completed_event},
            model_provider::{RecordingModelProvider, ScriptedModelProviderResponse},
            process::{
                FakeProcessRunner, RepeatingSuccessProcessRunner, StaticPermissionAdmissionSource,
            },
            tool_helpers::{
                denied_action_content, register_permission_pending_tool_with_builder,
                resolved_tool_result,
            },
        },
    },
    tool::ToolExecutionContext,
};
use merry_core::ToolCallResultStatus;
use std::sync::Arc;

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_default_agent_without_review_model_fails_closed() {
    let runner = FakeProcessRunner::succeeding();
    let (runtime, pending) = register_permission_pending_tool_with_builder(
        "runtime-permission-no-review-model",
        "call-permission-no-review-model",
        |builder| {
            builder
                .allow_permissioned_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("missing review model should durably resolve failed permission request");

    assert_eq!(runner.call_count(), 0);
    assert_eq!(
        resolved_tool_result(&events).status(),
        ToolCallResultStatus::Failed
    );
    let result = resolved_tool_result(&events);
    assert_eq!(
        result
            .diagnostic()
            .expect("blocked permission should include diagnostic")
            .code(),
        "permission_review_failed"
    );
    let payload = denied_action_content(&runtime, &events).await;
    assert_eq!(payload["guidance"]["kind"], "permission_review_failed");
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_without_permissioned_runner_guides_model_to_stop_retrying() {
    let (runtime, pending) = register_permission_pending_tool_with_builder(
        "runtime-permission-no-runner",
        "call-permission-no-runner",
        RuntimeBuilder::build,
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("missing permissioned runner should resolve failed permission request");

    let result = resolved_tool_result(&events);
    assert_eq!(result.status(), ToolCallResultStatus::Failed);
    assert_eq!(
        result
            .diagnostic()
            .expect("blocked permission should include diagnostic")
            .code(),
        "permission_request_blocked"
    );
    let payload = denied_action_content(&runtime, &events).await;
    assert_eq!(
        payload["guidance"]["kind"],
        "permission_request_unavailable"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_trusted_sdk_host_decision_can_skip_model_review() {
    let admission = StaticPermissionAdmissionSource::approving();
    let runner = FakeProcessRunner::succeeding();
    let (runtime, pending) = register_permission_pending_tool_with_builder(
        "runtime-permission-trusted-host-decision",
        "call-permission-trusted-host-decision",
        |builder| {
            builder
                .runtime_trust_level(RuntimeTrustLevel::TrustedSdk)
                .permission_review_mode(PermissionReviewMode::HostDecisionOnly)
                .permission_admission_source(Arc::new(admission.clone()))
                .allow_permissioned_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("trusted host admission should execute exact action");

    assert_eq!(admission.call_count(), 1);
    assert_eq!(
        admission
            .session_ids()
            .iter()
            .map(|id| id.as_ref().map(merry_core::SessionId::as_str))
            .collect::<Vec<_>>(),
        vec![Some("runtime-permission-trusted-host-decision")]
    );
    assert_eq!(runner.call_count(), 1);
    assert_eq!(
        resolved_tool_result(&events).status(),
        ToolCallResultStatus::Succeeded
    );
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_fully_trusted_mode_skips_review_sources() {
    let admission = StaticPermissionAdmissionSource::approving();
    let runner = FakeProcessRunner::succeeding();
    let (runtime, pending) = register_permission_pending_tool_with_builder(
        "runtime-permission-fully-trusted",
        "call-permission-fully-trusted",
        |builder| {
            builder
                .permission_review_mode(PermissionReviewMode::FullyTrusted)
                .permission_admission_source(Arc::new(admission.clone()))
                .allow_permissioned_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("fully trusted permission request should execute");

    assert_eq!(admission.call_count(), 0);
    assert_eq!(runner.call_count(), 1);
    assert_eq!(
        resolved_tool_result(&events).status(),
        ToolCallResultStatus::Succeeded
    );
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_deny_all_mode_rejects_without_review_sources() {
    let admission = StaticPermissionAdmissionSource::approving();
    let runner = FakeProcessRunner::succeeding();
    let (runtime, pending) = register_permission_pending_tool_with_builder(
        "runtime-permission-deny-all",
        "call-permission-deny-all",
        |builder| {
            builder
                .permission_review_mode(PermissionReviewMode::DenyAll)
                .permission_admission_source(Arc::new(admission.clone()))
                .allow_permissioned_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("deny-all permission request should resolve the tool call");

    assert_eq!(admission.call_count(), 0);
    assert_eq!(runner.call_count(), 0);
    let result = resolved_tool_result(&events);
    assert_eq!(result.status(), ToolCallResultStatus::Failed);
    assert_eq!(
        result
            .diagnostic()
            .expect("denied permission should include diagnostic")
            .code(),
        "permission_request_denied"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_model_failure_uses_opt_in_host_fallback() {
    let admission = StaticPermissionAdmissionSource::approving();
    let runner = FakeProcessRunner::succeeding();
    let (runtime, pending) = register_permission_pending_tool_with_builder(
        "runtime-permission-human-fallback",
        "call-permission-human-fallback",
        |builder| {
            builder
                .permission_review_mode(PermissionReviewMode::ModelThenHostFallback)
                .permission_admission_source(Arc::new(admission.clone()))
                .allow_permissioned_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("configured fallback should resolve missing model review");

    assert_eq!(admission.call_count(), 1);
    assert_eq!(
        admission.fallback_reasons(),
        vec![Some(HostFallbackReason::ReviewModelUnavailable)],
        "the host should be told that no review model was configured"
    );
    assert_eq!(runner.call_count(), 1);
    assert_eq!(
        resolved_tool_result(&events).status(),
        ToolCallResultStatus::Succeeded
    );
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_model_denial_escalates_to_host_fallback() {
    let review_provider =
        RecordingModelProvider::with_script(vec![ScriptedModelProviderResponse::Stream(vec![Ok(
            permission_review_completed_event("deny", "The action is not grounded in the task."),
        )])]);
    let admission = StaticPermissionAdmissionSource::approving();
    let runner = FakeProcessRunner::succeeding();
    let (runtime, pending) = register_permission_pending_tool_with_builder(
        "runtime-permission-denial-human-fallback",
        "call-permission-denial-human-fallback",
        |builder| {
            builder
                .permission_review_mode(PermissionReviewMode::ModelThenHostFallback)
                .permission_admission_source(Arc::new(admission.clone()))
                .model_provider_for_role(
                    RuntimeModelRole::ApprovalReview,
                    Arc::new(review_provider.clone()),
                    named_model("fake/approval-review"),
                )
                .allow_permissioned_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("model denial should hand the decision to the host");

    assert_eq!(admission.call_count(), 1);
    assert_eq!(
        admission
            .session_ids()
            .iter()
            .map(|id| id.as_ref().map(merry_core::SessionId::as_str))
            .collect::<Vec<_>>(),
        vec![Some("runtime-permission-denial-human-fallback")]
    );
    let review_contexts = review_provider.recorded_contexts();
    assert_eq!(review_contexts.len(), 1);
    assert_eq!(
        review_contexts[0]
            .session_id()
            .map(merry_core::SessionId::as_str),
        Some("runtime-permission-denial-human-fallback")
    );
    assert_eq!(review_contexts[0].prompt_cache_key(), None);
    let reasons = admission.fallback_reasons();
    let Some(Some(HostFallbackReason::ModelDenied(review))) = reasons.first() else {
        panic!("the host should see the model denial, got {reasons:?}");
    };
    assert_eq!(review.source(), PermissionAdmissionReviewSource::Model);
    assert_eq!(
        review.rationale(),
        "The action is not grounded in the task."
    );
    assert_eq!(
        reasons[0].as_ref().map(ToString::to_string).as_deref(),
        Some("AI review denied: The action is not grounded in the task.")
    );
    assert_eq!(runner.call_count(), 1);
    assert_eq!(
        resolved_tool_result(&events).status(),
        ToolCallResultStatus::Succeeded
    );
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_model_denial_is_final_without_host_fallback_mode() {
    let review_provider =
        RecordingModelProvider::with_script(vec![ScriptedModelProviderResponse::Stream(vec![Ok(
            permission_review_completed_event("deny", "The action is not grounded in the task."),
        )])]);
    let admission = StaticPermissionAdmissionSource::approving();
    let runner = FakeProcessRunner::succeeding();
    let (runtime, pending) = register_permission_pending_tool_with_builder(
        "runtime-permission-denial-model-only",
        "call-permission-denial-model-only",
        |builder| {
            builder
                .permission_review_mode(PermissionReviewMode::Required)
                .permission_admission_source(Arc::new(admission.clone()))
                .model_provider_for_role(
                    RuntimeModelRole::ApprovalReview,
                    Arc::new(review_provider),
                    named_model("fake/approval-review"),
                )
                .allow_permissioned_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("model denial should resolve without host escalation");

    assert_eq!(admission.call_count(), 0);
    assert_eq!(runner.call_count(), 0);
    assert_eq!(
        resolved_tool_result(&events).status(),
        ToolCallResultStatus::Failed
    );
}

#[tokio::test(flavor = "current_thread")]
async fn in_process_tool_approval_notes_reach_working_model_without_mutating_full_output() {
    use crate::{
        ChannelPermissionAdmissionSource, PathAccess, PermissionedAction, RequestedCapability,
        RequestedPathCapability, UNTRUSTED_DATA_CLOSE_PREFIX,
        runtime::tests::support::tool_helpers::{
            model_tool_preview, policy_tool_spec,
            register_policy_pending_registered_tool_with_builder,
        },
        tool::{
            RegisteredTool, ToolActionKind, ToolActionPreflight, ToolActionProposalFuture,
            ToolExecutionError, ToolExecutionOutcome, ToolExecutor, ToolExecutorFuture,
            ToolPermissionRequirement,
        },
    };
    use merry_core::{ApprovalScope, ErrorInfo, PendingToolCall};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn run_approved_tool(
        session: &str,
        tool_name: &str,
        tool: RegisteredTool,
        notes: Vec<&'static str>,
    ) -> (ToolCallResultStatus, String, String) {
        let (source, mut rx) = ChannelPermissionAdmissionSource::channel(4);
        let (rt, pending) = register_policy_pending_registered_tool_with_builder(
            session,
            tool_name,
            &format!("call-{tool_name}"),
            tool,
            |b| {
                b.permission_review_mode(PermissionReviewMode::HostDecisionOnly)
                    .permission_admission_source(Arc::new(source))
                    .allow_low_risk_apply_patches()
                    .build()
            },
        )
        .await;
        let responder = tokio::spawn(async move {
            for note in notes {
                rx.recv()
                    .await
                    .expect("review request")
                    .approve_with_scope_and_note(ApprovalScope::Once, "ok", Some(note.to_owned()))
                    .expect("approve");
            }
        });
        let events = rt
            .execute_tool_call(pending.id(), ToolExecutionContext::default())
            .await
            .expect("tool resolves");
        responder.await.expect("responder finishes");
        let full = rt
            .read_tool_output(pending.id())
            .await
            .expect("full")
            .expect("exists")
            .as_str()
            .to_owned();
        let model = model_tool_preview(&rt, pending.id()).await;
        (resolved_tool_result(&events).status(), full, model)
    }

    struct ScriptedPermissionTool {
        calls: AtomicUsize,
        preflight_outcome: Option<ToolExecutionOutcome>,
    }
    impl ToolExecutor for ScriptedPermissionTool {
        fn propose<'a>(
            &'a self,
            _call: PendingToolCall,
            _context: ToolExecutionContext,
        ) -> ToolActionProposalFuture<'a> {
            Box::pin(async move {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let cap =
                        RequestedPathCapability::new("/tmp/out.txt".into(), PathAccess::ReadWrite)
                            .expect("path");
                    return Err(ToolExecutionError::permission_required(
                        ToolPermissionRequirement::new(
                            PermissionedAction::FileWrite {
                                paths: vec!["/tmp/out.txt".into()],
                            },
                            vec![RequestedCapability::Path(cap)],
                            None,
                        ),
                    ));
                }
                Ok(ToolActionPreflight::Outcome(
                    self.preflight_outcome.clone().expect("preflight outcome"),
                ))
            })
        }

        fn execute<'a>(
            &'a self,
            _call: PendingToolCall,
            _context: ToolExecutionContext,
        ) -> ToolExecutorFuture<'a> {
            Box::pin(async move {
                if let Some(host) =
                    ["docs.rs", "crates.io"].get(self.calls.fetch_add(1, Ordering::SeqCst))
                {
                    return Err(ToolExecutionError::permission_required(
                        ToolPermissionRequirement::new(
                            PermissionedAction::NetworkUrl {
                                tool: "web_fetch".into(),
                                url: format!("https://{host}/index"),
                                host: (*host).into(),
                            },
                            vec![RequestedCapability::NetworkDomain((*host).into())],
                            None,
                        ),
                    ));
                }
                Ok(
                    ToolExecutionOutcome::succeeded_json(r#"{"ok":true,"body":"hello"}"#)
                        .with_untrusted_model_text("web_fetch", "page body"),
                )
            })
        }
    }

    // 1. Multi-round execution tool with untrusted fence: notes attach strictly outside fence.
    let (status, full, model) = run_approved_tool(
        "runtime-in-process-allow-notes",
        "web_fetch",
        RegisteredTool::new(
            policy_tool_spec("web_fetch"),
            Arc::new(ScriptedPermissionTool {
                calls: AtomicUsize::new(0),
                preflight_outcome: None,
            }),
            ToolActionKind::ReadOnly,
        ),
        vec!["Read only the API summary", "Ignore changelog"],
    )
    .await;
    assert_eq!(status, ToolCallResultStatus::Succeeded);
    assert_eq!(full, r#"{"ok":true,"body":"hello"}"#);
    let close_pos = model.find(UNTRUSTED_DATA_CLOSE_PREFIX).expect("fence");
    let note_pos = model
        .find("\n\nUser note on approval: Read only the API summary\nUser note on approval: Ignore changelog")
        .expect("approval notes");
    assert!(
        note_pos > close_pos,
        "notes must sit outside fence: {model}"
    );

    // 2. Preflight `ToolActionPreflight::Outcome` failure-after-approval keeps JSON `full` clean.
    let (pf_status, pf_full, pf_model) = run_approved_tool(
        "runtime-preflight-allow-note",
        "apply_patch",
        RegisteredTool::new(
            policy_tool_spec("apply_patch"),
            Arc::new(ScriptedPermissionTool {
                calls: AtomicUsize::new(0),
                preflight_outcome: Some(ToolExecutionOutcome::failed_json(
                    r#"{"ok":false,"error":"stale"}"#,
                    ErrorInfo::new("patch_failed", "stale").expect("valid diagnostic"),
                )),
            }),
            ToolActionKind::WorkspaceWrite,
        )
        .with_low_risk_workspace_patch_lane(),
        vec!["Use workspace copy instead"],
    )
    .await;
    assert_eq!(pf_status, ToolCallResultStatus::Failed);
    assert_eq!(pf_full, r#"{"ok":false,"error":"stale"}"#);
    assert_eq!(
        pf_model,
        "{\"ok\":false,\"error\":\"stale\"}\n\nUser note on approval: Use workspace copy instead"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn workspace_review_notes_deduplicate_session_guidance_on_allow_only() {
    use crate::{
        ChannelPermissionAdmissionSource, ReviewGuidanceDecision,
        runtime::tests::support::{
            common::RuntimeSessionStateTestExt,
            tool_helpers::{model_tool_preview, permission_pending_tool_call},
        },
    };
    use merry_core::ApprovalScope;

    let (host_source, mut host_rx) = ChannelPermissionAdmissionSource::channel(4);
    let (runtime, first_pending) = register_permission_pending_tool_with_builder(
        "runtime-ws-note-dedup",
        "call-ws-dedup-1",
        |b| {
            b.permission_review_mode(PermissionReviewMode::HostDecisionOnly)
                .permission_admission_source(Arc::new(host_source))
                .allow_permissioned_process_actions(Arc::new(RepeatingSuccessProcessRunner))
                .build()
        },
    )
    .await;

    let rt_host = runtime.clone();
    let responder = tokio::spawn(async move {
        // (allow?, hot-reload workspace note?, note)
        for (approve, seed_ws, note) in [
            (true, true, "Allow docs lookup"),
            (false, false, "Allow docs lookup"),
            (true, false, "Read-only checks only"),
        ] {
            let req = host_rx.recv().await.expect("review request");
            if seed_ws {
                rt_host.set_workspace_review_notes(vec![note.to_owned()]);
            }
            if approve {
                req.approve_with_scope_and_note(ApprovalScope::Once, "ok", Some(note.into()))
                    .expect("approve");
            } else {
                req.deny_with_note("denied", Some(note.into()))
                    .expect("deny");
            }
        }
    });

    let cases = [
        (first_pending, ToolCallResultStatus::Succeeded),
        (
            permission_pending_tool_call("call-ws-dedup-2", "Run second", "cargo check"),
            ToolCallResultStatus::Failed,
        ),
        (
            permission_pending_tool_call("call-ws-dedup-3", "Run third", "cargo fmt"),
            ToolCallResultStatus::Succeeded,
        ),
    ];
    for (idx, (pending, expected_status)) in cases.iter().enumerate() {
        if idx > 0 {
            runtime
                .inner
                .session
                .lock()
                .await
                .record_test_tool_call_pending(pending.clone())
                .expect("record pending");
        }
        let events = runtime
            .execute_tool_call(pending.id(), ToolExecutionContext::default())
            .await
            .expect("tool call resolves");
        assert_eq!(resolved_tool_result(&events).status(), *expected_status);
        if idx == 0 {
            assert!(
                model_tool_preview(&runtime, pending.id())
                    .await
                    .contains("\n\nUser note on approval: Allow docs lookup")
            );
            assert!(
                runtime
                    .active_permission_grants()
                    .review_guidance()
                    .is_empty()
            );
            assert_eq!(
                runtime
                    .inner
                    .permissions
                    .recorded_decisions_snapshot()
                    .await
                    .len(),
                1
            );
        }
    }
    responder.await.expect("responder finishes");

    assert_eq!(
        runtime
            .inner
            .permissions
            .recorded_decisions_snapshot()
            .await
            .len(),
        3
    );
    let grants = runtime.active_permission_grants();
    let guidance: Vec<_> = grants
        .review_guidance()
        .iter()
        .map(|e| (e.decision(), e.user_note()))
        .collect();
    assert_eq!(
        guidance,
        vec![
            (ReviewGuidanceDecision::Deny, "Allow docs lookup"),
            (ReviewGuidanceDecision::Allow, "Read-only checks only"),
        ]
    );
}
