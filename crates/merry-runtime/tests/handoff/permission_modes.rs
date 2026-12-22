//! Unified permission-mode coverage for model-initiated session handoffs:
//! `AlwaysApprove` (`FullyTrusted`), `Auto` (`ModelThenHostFallback`),
//! `Required` (`ModelOnly`), `Ask` (`HostDecisionOnly`), `DenyAll`,
//! `SessionReviewGuidance` isolation, and B2 TOCTOU disk re-verification.

use super::{
    EVENT_TIMEOUT, HandoffHarness, RecordingProvider, runtime_builder, text_response,
    tool_call_output, tool_response, wait_for_plan_approved, wait_for_plan_review_pause,
    wait_for_tool_diagnostic, write_workspace_plan,
};
use merry_core::{ApprovalScope, PlanModeState};
use merry_llm::ModelName;
use merry_runtime::{
    ChannelPermissionAdmissionSource, FileSessionStore, PermissionReviewMode, RuntimeModelRole,
    SessionHandoffMode,
};
use serde_json::json;
use std::{fs, sync::Arc};
use tempfile::tempdir;
use tokio::time::timeout;

#[tokio::test(flavor = "current_thread")]
async fn approve_and_handoff_honors_unified_permission_modes_and_guidance_hygiene() {
    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-151000-perm-boundaries.md";
    write_workspace_plan(workspace.path(), plan_rel, "# Boundary Plan\n\nSteps.\n");

    // 1. DenyAll and HostDecisionOnly-without-host fail cleanly without prompting.
    for (session_name, mode, attach_host, expected_code) in [
        (
            "session-deny-all",
            PermissionReviewMode::DenyAll,
            true,
            "handoff_denied",
        ),
        (
            "session-no-host",
            PermissionReviewMode::HostDecisionOnly,
            false,
            "handoff_unavailable",
        ),
    ] {
        let (perm_source, mut perm_rx) = ChannelPermissionAdmissionSource::channel(2);
        let provider = Arc::new(RecordingProvider::new(
            session_name,
            vec![
                tool_response(vec![tool_call_output(
                    "c-ho",
                    "exit_plan_mode",
                    json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
                )]),
                text_response("handled"),
            ],
        ));
        let mut builder = runtime_builder(session_name, provider.clone(), workspace.path())
            .permission_review_mode(mode);
        if attach_host {
            builder = builder.permission_admission_source(Arc::new(perm_source));
        }
        let runtime = builder.build().expect("builds");
        runtime.set_plan_mode(true, false).await.expect("arm");
        let mut h = HandoffHarness::start(runtime.clone(), provider, None);

        h.input.submit("Plan and hand off.").await.expect("t1");
        assert_eq!(
            wait_for_tool_diagnostic(&mut h.events, "c-ho").await,
            expected_code
        );
        assert!(perm_rx.try_recv().is_err());
        assert!(runtime.take_pending_session_handoff().is_none());
        assert_eq!(
            runtime.plan_session_snapshot().await.mode,
            PlanModeState::Active
        );
        h.close().await;
    }

    // 2. FullyTrusted (`always_approve`) approves Turn-1 `approve_and_handoff` directly.
    {
        let mut h = HandoffHarness::start_with_host(
            "session-ft-handoff",
            workspace.path(),
            vec![
                tool_response(vec![tool_call_output(
                    "c-ho-ft",
                    "exit_plan_mode",
                    json!({
                        "action": "approve_and_handoff",
                        "file_path": plan_rel,
                        "handoff_mode": "direct"
                    }),
                )]),
                text_response("MUST_NOT_RUN"),
            ],
            PermissionReviewMode::FullyTrusted,
            true,
        )
        .await;
        h.input
            .submit("Draft plan and immediately hand off.")
            .await
            .expect("t1");
        let _ = wait_for_plan_approved(&mut h.events, true).await;
        assert!(h.perm_rx().try_recv().is_err());
        let staged = h.runtime.take_pending_session_handoff().expect("staged");
        assert_eq!(staged.source_file, plan_rel);
        assert_eq!(staged.content, "# Boundary Plan\n\nSteps.\n");
        assert_eq!(staged.launch_mode, SessionHandoffMode::Direct);
        assert_eq!(h.provider.recorded_requests().len(), 1);
        h.close().await;
    }

    // 3. Auto (`ModelThenHostFallback`): AI ApprovalReview approves without interrupting host.
    {
        let approval_provider = Arc::new(RecordingProvider::new(
            "auto-approve-model",
            vec![text_response(
                r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"medium","user_authorization":"high","rationale":"User explicitly confirmed handoff."}"#,
            )],
        ));
        let (perm_source, mut perm_rx) = ChannelPermissionAdmissionSource::channel(2);
        let provider = Arc::new(RecordingProvider::new(
            "auto-handoff-ok",
            vec![
                tool_response(vec![tool_call_output(
                    "c-rev",
                    "exit_plan_mode",
                    json!({ "file_path": plan_rel }),
                )]),
                tool_response(vec![tool_call_output(
                    "c-ho-auto",
                    "exit_plan_mode",
                    json!({ "action": "approve_and_handoff" }),
                )]),
                text_response("MUST_NOT_RUN"),
            ],
        ));
        let runtime = runtime_builder("session-auto-approve", provider.clone(), workspace.path())
            .model_provider_for_role(
                RuntimeModelRole::ApprovalReview,
                approval_provider.clone(),
                ModelName::new("test/approval").expect("m"),
            )
            .permission_review_mode(PermissionReviewMode::ModelThenHostFallback)
            .permission_admission_source(Arc::new(perm_source))
            .build()
            .expect("builds");
        runtime.set_plan_mode(true, false).await.expect("arm");
        let mut h = HandoffHarness::start(runtime.clone(), provider, None);

        h.input.submit("Plan.").await.expect("t1");
        let _ = wait_for_plan_review_pause(&mut h.events).await;
        h.input
            .submit("ok, open a new session and orchestrate")
            .await
            .expect("t2");
        let _ = wait_for_plan_approved(&mut h.events, true).await;

        assert_eq!(approval_provider.recorded_requests().len(), 1);
        let review_prompt =
            serde_json::to_string(&approval_provider.recorded_requests()[0]).expect("json");
        assert!(
            review_prompt.contains("RECENT RUNTIME CONTEXT START")
                && review_prompt.contains("ok, open a new session and orchestrate")
                && review_prompt.contains(r#"\"plan_previously_reviewed\":true"#)
                && !review_prompt.contains("<no retained runtime context>"),
            "AI review prompt: {review_prompt}"
        );
        assert!(perm_rx.try_recv().is_err());
        let staged = runtime.take_pending_session_handoff().expect("staged");
        assert_eq!(staged.source_file, plan_rel);
        assert_eq!(staged.user_note, None);
        h.close().await;
    }

    // 4. Required (`ModelOnly`): AI denial fails closed with ZERO host popup.
    {
        let approval_provider = Arc::new(RecordingProvider::new(
            "required-deny-model",
            vec![text_response(
                r#"{"schema_version":"permission_review.v1","decision":"deny","risk":"medium","user_authorization":"low","rationale":"User only asked to draft a plan first."}"#,
            )],
        ));
        let (perm_source, mut perm_rx) = ChannelPermissionAdmissionSource::channel(2);
        let provider = Arc::new(RecordingProvider::new(
            "required-handoff-deny",
            vec![
                tool_response(vec![tool_call_output(
                    "c-ho-req",
                    "exit_plan_mode",
                    json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
                )]),
                text_response("waiting for review"),
            ],
        ));
        let runtime = runtime_builder("session-required-deny", provider.clone(), workspace.path())
            .model_provider_for_role(
                RuntimeModelRole::ApprovalReview,
                approval_provider.clone(),
                ModelName::new("test/approval").expect("m"),
            )
            .permission_review_mode(PermissionReviewMode::Required)
            .permission_admission_source(Arc::new(perm_source))
            .build()
            .expect("builds");
        runtime.set_plan_mode(true, false).await.expect("arm");
        let mut h = HandoffHarness::start(runtime, provider, None);

        h.input.submit("Draft a plan first.").await.expect("t1");
        assert_eq!(
            wait_for_tool_diagnostic(&mut h.events, "c-ho-req").await,
            "handoff_denied"
        );
        assert_eq!(approval_provider.recorded_requests().len(), 1);
        assert!(perm_rx.try_recv().is_err());
        h.close().await;
    }

    // 5. Auto + Ask (`ModelThenHostFallback`): AI denial escalates to host;
    //    approved Session B note does NOT leak into Session A's SessionReviewGuidance,
    //    whereas a host denial note IS recorded as guidance.
    {
        let approval_provider = Arc::new(RecordingProvider::new(
            "fallback-deny-model",
            vec![
                text_response(
                    r#"{"schema_version":"permission_review.v1","decision":"deny","risk":"medium","user_authorization":"low","rationale":"Need human confirmation."}"#,
                ),
                text_response(
                    r#"{"schema_version":"permission_review.v1","decision":"deny","risk":"medium","user_authorization":"low","rationale":"Confirm again."}"#,
                ),
            ],
        ));
        let (perm_source, perm_rx) = ChannelPermissionAdmissionSource::channel(2);
        let provider = Arc::new(RecordingProvider::new(
            "fallback-guidance-check",
            vec![
                tool_response(vec![tool_call_output(
                    "c-ho-1",
                    "exit_plan_mode",
                    json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
                )]),
                tool_response(vec![tool_call_output(
                    "c-ho-2",
                    "exit_plan_mode",
                    json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
                )]),
            ],
        ));
        let runtime = runtime_builder("session-auto-fallback", provider.clone(), workspace.path())
            .model_provider_for_role(
                RuntimeModelRole::ApprovalReview,
                approval_provider,
                ModelName::new("test/approval").expect("m"),
            )
            .permission_review_mode(PermissionReviewMode::ModelThenHostFallback)
            .permission_admission_source(Arc::new(perm_source))
            .build()
            .expect("builds");
        runtime.set_plan_mode(true, false).await.expect("arm");
        let mut h = HandoffHarness::start(runtime.clone(), provider, Some(perm_rx));
        h.input.submit("Plan.").await.expect("t1");

        let req1 = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
            .await
            .expect("req1 timeout")
            .expect("req1");
        req1.deny_with_note("stay here", Some("stay in this session".to_owned()))
            .expect("deny");
        let req2 = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
            .await
            .expect("req2 timeout")
            .expect("req2");
        req2.approve_with_scope_and_note(
            ApprovalScope::Once,
            "approved",
            Some("SESSION_B_ONLY_NOTE".to_owned()),
        )
        .expect("approve");
        let _ = wait_for_plan_approved(&mut h.events, true).await;

        let guidance = runtime
            .active_permission_grants()
            .review_guidance()
            .to_vec();
        assert!(
            guidance
                .iter()
                .any(|e| e.user_note() == "stay in this session")
        );
        assert!(
            !guidance
                .iter()
                .any(|e| e.user_note().contains("SESSION_B_ONLY_NOTE"))
        );
        h.close().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn plan_handoff_toctou_adopts_human_disk_edits_and_rejects_ai_mid_review_mutation() {
    let workspace = tempdir().expect("workspace");
    let store_dir = tempdir().expect("store");
    let store = FileSessionStore::new(store_dir.path());
    let plan_rel = ".merry/plans/20261217-152000-toctou-edit.md";
    let disk_plan = write_workspace_plan(workspace.path(), plan_rel, "# Plan v1\n\nInitial.\n");

    // 1. Ask (`HostDecisionOnly`): human edits disk file before approving -> both Session A
    //    plan document and PendingSessionHandoff adopt the latest disk truth without `<session_dir>/plans/`.
    {
        let (perm_source, perm_rx) = ChannelPermissionAdmissionSource::channel(2);
        let provider = Arc::new(RecordingProvider::new(
            "ask-toctou-provider",
            vec![tool_response(vec![tool_call_output(
                "c-ask-ho",
                "exit_plan_mode",
                json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
            )])],
        ));
        let runtime = runtime_builder("session-ask-toctou", provider.clone(), workspace.path())
            .permission_review_mode(PermissionReviewMode::HostDecisionOnly)
            .permission_admission_source(Arc::new(perm_source))
            .session_store(store)
            .build()
            .expect("builds");
        runtime.set_plan_mode(true, false).await.expect("arm");
        let mut h = HandoffHarness::start(runtime.clone(), provider, Some(perm_rx));
        h.input.submit("Hand off plan.").await.expect("t1");

        let req = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
            .await
            .expect("perm")
            .expect("req");
        let human_edit = "# Plan v2\n\nHuman edited during Ask confirmation.\n";
        fs::write(&disk_plan, human_edit).expect("human edit");
        req.approve("looks good now").expect("approve");
        let _ = wait_for_plan_approved(&mut h.events, true).await;

        let staged = runtime.take_pending_session_handoff().expect("staged");
        assert_eq!(staged.content, human_edit);
        assert_eq!(staged.title, "Plan v2");
        assert_eq!(runtime.plan_documents().await[0].content, human_edit);
        assert!(
            !store_dir.path().join("session-ask-toctou/plans").exists(),
            "session store must not create legacy plans/ backup directory"
        );
        h.close().await;
    }

    // 2. Auto (`ModelThenHostFallback`): disk file mutates while AI approval model runs ->
    //    reject with `plan_file_changed` and stage nothing.
    {
        fs::write(&disk_plan, "# Plan AI v1\n\nBefore AI review.\n").expect("reset plan");
        let disk_plan_clone = disk_plan.clone();
        let approval_provider = Arc::new(
            RecordingProvider::new(
                "auto-toctou-model",
                vec![text_response(
                    r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"medium","user_authorization":"high","rationale":"ok"}"#,
                )],
            )
            .with_on_request(move || {
                fs::write(&disk_plan_clone, "# Plan AI v2\n\nMutated during AI review.\n")
                    .expect("mutate mid-review");
            }),
        );
        let provider = Arc::new(RecordingProvider::new(
            "auto-toctou-primary",
            vec![
                tool_response(vec![tool_call_output(
                    "c-ai-ho",
                    "exit_plan_mode",
                    json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
                )]),
                text_response("re-reading mutated plan"),
            ],
        ));
        let runtime = runtime_builder("session-auto-toctou", provider.clone(), workspace.path())
            .model_provider_for_role(
                RuntimeModelRole::ApprovalReview,
                approval_provider,
                ModelName::new("test/approval").expect("m"),
            )
            .permission_review_mode(PermissionReviewMode::ModelThenHostFallback)
            .build()
            .expect("builds");
        runtime.set_plan_mode(true, false).await.expect("arm");
        let mut h = HandoffHarness::start(runtime.clone(), provider, None);

        h.input.submit("Hand off plan.").await.expect("t1");
        assert_eq!(
            wait_for_tool_diagnostic(&mut h.events, "c-ai-ho").await,
            "plan_file_changed"
        );
        assert!(runtime.take_pending_session_handoff().is_none());
        assert_eq!(
            runtime.plan_session_snapshot().await.mode,
            PlanModeState::Active
        );
        h.close().await;
    }
}
