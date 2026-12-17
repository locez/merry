//! Regression tests for standalone `handoff_session`, zero dirty plan-snapshot
//! writes on failure, legacy non-workspace plan handoffs, and headless rejection.

use super::{
    EVENT_TIMEOUT, HandoffHarness, RecordingProvider, runtime_builder, sample_distilled_markdown,
    text_response, tool_call_output, tool_response, wait_for_event_until, wait_for_plan_approved,
    wait_for_plan_review_pause, wait_for_tool_diagnostic, write_legacy_plan_journal,
    write_workspace_plan,
};
use merry_core::{AgentRunState, RuntimeEvent, SessionId};
use merry_llm::ModelName;
use merry_runtime::{
    ChannelPermissionAdmissionSource, FileSessionStore, LoadedSession, PermissionReviewMode,
    Runtime, RuntimeModelRole, SessionHandoffMode,
};
use serde_json::json;
use std::{fs, sync::Arc};
use tempfile::tempdir;
use tokio::time::timeout;

#[tokio::test(flavor = "current_thread")]
async fn handoff_session_tool_distills_under_auto_and_rejects_invalid_states() {
    let workspace = tempdir().expect("workspace");

    let approval_provider = Arc::new(RecordingProvider::new(
        "handoff-tool-approval",
        vec![text_response(
            r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"medium","user_authorization":"high","rationale":"User asked to hand off cleanly."}"#,
        )],
    ));
    let compactor_provider = Arc::new(RecordingProvider::new(
        "handoff-tool-compactor",
        vec![text_response(&sample_distilled_markdown("Cache Layer"))],
    ));
    let (perm_source, mut perm_rx) = ChannelPermissionAdmissionSource::channel(2);
    let provider = Arc::new(RecordingProvider::new(
        "handoff-tool-primary",
        vec![
            tool_response(vec![tool_call_output(
                "c-in-plan",
                "handoff_session",
                json!({ "focus": "cache layer" }),
            )]),
            text_response("Cannot handoff_session while in Plan Mode."),
            tool_response(vec![tool_call_output(
                "c-ho-standalone",
                "handoff_session",
                json!({
                    "focus": "cache layer",
                    "launch_mode": "orchestrate",
                    "reason": "Clean context for orchestrated execution"
                }),
            )]),
            text_response("UNEXPECTED_POST_HANDOFF_TURN"),
        ],
    ));

    let runtime = runtime_builder("session-standalone-ho", provider.clone(), workspace.path())
        .model_provider_for_role(
            RuntimeModelRole::ApprovalReview,
            approval_provider.clone(),
            ModelName::new("test/approval").expect("m"),
        )
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            compactor_provider.clone(),
            ModelName::new("test/compactor").expect("m"),
        )
        .permission_review_mode(PermissionReviewMode::ModelThenHostFallback)
        .permission_admission_source(Arc::new(perm_source))
        .build()
        .expect("runtime builds");
    runtime.set_plan_mode(true, false).await.expect("arm plan");
    let mut h = HandoffHarness::start(runtime.clone(), provider.clone(), None);

    h.input.submit("Explore cache.").await.expect("t1");
    assert_eq!(
        wait_for_tool_diagnostic(&mut h.events, "c-in-plan").await,
        "plan_mode_active"
    );
    assert!(approval_provider.recorded_requests().is_empty());

    h.control
        .set_plan_mode(false)
        .await
        .expect("exit plan mode");
    h.input
        .submit("Great, hand off this cache exploration to a fresh orchestrate session.")
        .await
        .expect("t2");
    let mut saw_ok = false;
    wait_for_event_until(
        &mut h.events,
        "standalone handoff ok",
        |event| match event {
            RuntimeEvent::ToolCallFinished { result, .. }
                if result.call_id().as_str() == "c-ho-standalone" =>
            {
                assert!(result.diagnostic().is_none(), "{:?}", result.diagnostic());
                saw_ok = true;
                None
            }
            RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            } if saw_ok => Some(()),
            _ => None,
        },
    )
    .await;

    assert_eq!(approval_provider.recorded_requests().len(), 1);
    let review_prompt =
        serde_json::to_string(&approval_provider.recorded_requests()[0]).expect("json");
    assert!(
        review_prompt.contains("RECENT RUNTIME CONTEXT START")
            && review_prompt.contains("Great, hand off this cache exploration")
            && !review_prompt.contains("<no retained runtime context>")
    );
    assert_eq!(compactor_provider.recorded_requests().len(), 1);
    assert!(perm_rx.try_recv().is_err());
    assert_eq!(provider.recorded_requests().len(), 3);

    let staged = runtime.take_pending_session_handoff().expect("staged");
    assert!(staged.source_file.starts_with(".merry/handoffs/"));
    assert!(staged.source_is_workspace_file);
    assert_eq!(staged.title, "Cache Layer");
    assert!(staged.content.contains("Handoff: Cache Layer"));
    assert_eq!(staged.launch_mode, SessionHandoffMode::Orchestrate);
    assert!(workspace.path().join(&staged.source_file).is_file());
    h.close().await;

    // Read-only workspace rejects `handoff_session` BEFORE prompting host.
    let (ro_source, mut ro_rx) = ChannelPermissionAdmissionSource::channel(2);
    let ro_provider = Arc::new(RecordingProvider::new(
        "handoff-ro",
        vec![
            tool_response(vec![tool_call_output("c-ro", "handoff_session", json!({}))]),
            text_response("handled ro"),
        ],
    ));
    let ro_rt = runtime_builder("session-ho-ro", ro_provider.clone(), workspace.path())
        .workspace_writable(false)
        .permission_review_mode(PermissionReviewMode::HostDecisionOnly)
        .permission_admission_source(Arc::new(ro_source))
        .build()
        .expect("ro runtime");
    let mut ro = HandoffHarness::start(ro_rt, ro_provider, None);
    ro.input.submit("Hand off.").await.expect("ro t1");
    assert_eq!(
        wait_for_tool_diagnostic(&mut ro.events, "c-ro").await,
        "handoff_unavailable"
    );
    assert!(ro_rx.try_recv().is_err());
    ro.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn plan_toctou_failure_does_not_dirty_write_session_store_backup_file() {
    let workspace = tempdir().expect("workspace");
    let store_dir = tempdir().expect("store");
    let store = FileSessionStore::new(store_dir.path());
    let plan_rel = ".merry/plans/20261217-161000-dirty-check.md";
    let disk_plan = write_workspace_plan(
        workspace.path(),
        plan_rel,
        "# Initial Plan\n\nOriginal body.\n",
    );

    let session_id = SessionId::new("session-no-dirty-write").expect("id");
    let (perm_source, perm_rx) = ChannelPermissionAdmissionSource::channel(2);
    let provider = Arc::new(RecordingProvider::new(
        "dirty-write-provider",
        vec![
            tool_response(vec![tool_call_output(
                "c-rev",
                "exit_plan_mode",
                json!({ "file_path": plan_rel }),
            )]),
            tool_response(vec![tool_call_output(
                "c-ho-toctou",
                "exit_plan_mode",
                json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
            )]),
            text_response("handled mode changed"),
        ],
    ));
    let runtime = runtime_builder(session_id.as_str(), provider.clone(), workspace.path())
        .permission_review_mode(PermissionReviewMode::HostDecisionOnly)
        .permission_admission_source(Arc::new(perm_source))
        .session_store(store)
        .build()
        .expect("builds");
    runtime.set_plan_mode(true, false).await.expect("arm");
    let mut h = HandoffHarness::start(runtime, provider, Some(perm_rx));

    h.input.submit("Plan.").await.expect("t1");
    let _ = wait_for_plan_review_pause(&mut h.events).await;
    let backup_file = store_dir
        .path()
        .join(session_id.as_str())
        .join("plans/20261217-161000-dirty-check.md");
    assert_eq!(
        fs::read_to_string(&backup_file).expect("backup v1"),
        "# Initial Plan\n\nOriginal body.\n"
    );

    fs::write(&disk_plan, "# Initial Plan\n\nUNCOMMITTED_DIRTY_BODY\n").expect("write v2");
    h.input.submit("ok").await.expect("t2");
    let req = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
        .await
        .expect("perm")
        .expect("req");
    h.control
        .set_plan_mode(false)
        .await
        .expect("toggle off mid-wait");
    req.approve("stale approve").expect("send stale approve");

    assert_eq!(
        wait_for_tool_diagnostic(&mut h.events, "c-ho-toctou").await,
        "plan_mode_changed"
    );
    assert_eq!(
        fs::read_to_string(&backup_file).expect("backup still v1"),
        "# Initial Plan\n\nOriginal body.\n"
    );
    h.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_non_workspace_plan_handoff_stages_authoritative_content_and_rejects_empty() {
    let store_dir = tempdir().expect("store");
    let store = FileSessionStore::new(store_dir.path());

    // 1. Legacy plan with cached body stages authoritative content.
    let ok_id = SessionId::new("session-legacy-handoff").expect("id");
    let legacy_body = "# Legacy Plan\n\nAUTHORITATIVE_LEGACY_CONTENT\n";
    write_legacy_plan_journal(
        store_dir.path(),
        &ok_id,
        "001-legacy-plan.md",
        "Legacy Plan",
        Some(legacy_body),
    );
    let loaded = LoadedSession::load(&store, &ok_id).await.expect("loads");
    let provider = Arc::new(RecordingProvider::new(
        "legacy-ho-provider",
        vec![tool_response(vec![tool_call_output(
            "c-legacy-ho",
            "exit_plan_mode",
            json!({ "action": "approve_and_handoff" }),
        )])],
    ));
    let rt = Runtime::builder(ok_id)
        .model_provider(provider.clone(), ModelName::new("test/primary").expect("m"))
        .permission_review_mode(PermissionReviewMode::FullyTrusted)
        .session_store(store.clone())
        .with_loaded_session(loaded)
        .coordinator_plan_tools()
        .session_handoff_supported(true)
        .build()
        .expect("resume legacy");
    let mut h = HandoffHarness::start(rt.clone(), provider, None);
    h.input
        .submit("ok, hand off legacy plan")
        .await
        .expect("t1");
    let _ = wait_for_plan_approved(&mut h.events, true).await;
    let staged = rt.take_pending_session_handoff().expect("staged legacy");
    assert_eq!(staged.source_file, "001-legacy-plan.md");
    assert!(!staged.source_is_workspace_file);
    assert_eq!(staged.title, "Legacy Plan");
    assert_eq!(staged.content, legacy_body);
    h.close().await;

    // 2. Legacy plan with missing/empty cached body fails cleanly with `plan_empty_content`.
    let empty_id = SessionId::new("session-empty-legacy").expect("id");
    write_legacy_plan_journal(
        store_dir.path(),
        &empty_id,
        "001-missing-legacy.md",
        "Missing Body Legacy Plan",
        None,
    );
    let empty_loaded = LoadedSession::load(&store, &empty_id).await.expect("loads");
    let empty_provider = Arc::new(RecordingProvider::new(
        "empty-legacy-provider",
        vec![
            tool_response(vec![tool_call_output(
                "c-empty-legacy",
                "exit_plan_mode",
                json!({ "action": "approve_and_handoff" }),
            )]),
            text_response("legacy empty handled"),
        ],
    ));
    let empty_rt = Runtime::builder(empty_id)
        .model_provider(
            empty_provider.clone(),
            ModelName::new("test/primary").expect("m"),
        )
        .permission_review_mode(PermissionReviewMode::FullyTrusted)
        .session_store(store)
        .with_loaded_session(empty_loaded)
        .coordinator_plan_tools()
        .session_handoff_supported(true)
        .build()
        .expect("builds");
    let mut eh = HandoffHarness::start(empty_rt.clone(), empty_provider, None);
    eh.input
        .submit("Hand off empty legacy plan.")
        .await
        .expect("t1");
    assert_eq!(
        wait_for_tool_diagnostic(&mut eh.events, "c-empty-legacy").await,
        "plan_empty_content"
    );
    assert!(empty_rt.take_pending_session_handoff().is_none());
    eh.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn headless_host_without_handoff_support_rejects_handoffs_under_always_approve_and_auto() {
    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-162000-headless.md";
    write_workspace_plan(workspace.path(), plan_rel, "# Headless Plan\n\nSteps.\n");

    for (session_name, mode) in [
        (
            "headless-always-approve",
            PermissionReviewMode::FullyTrusted,
        ),
        ("headless-auto", PermissionReviewMode::ModelThenHostFallback),
    ] {
        let approval_provider = Arc::new(RecordingProvider::new(
            "unused-approval",
            vec![text_response(
                r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"medium","user_authorization":"high","rationale":"ok"}"#,
            )],
        ));
        let provider = Arc::new(RecordingProvider::new(
            session_name,
            vec![
                tool_response(vec![tool_call_output(
                    "c-ho-standalone",
                    "handoff_session",
                    json!({ "focus": "cache" }),
                )]),
                text_response("continued in-place"),
                tool_response(vec![tool_call_output(
                    "c-ho-plan",
                    "exit_plan_mode",
                    json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
                )]),
                text_response("stayed in plan mode"),
            ],
        ));
        // `session_handoff_supported` defaults to `false` (headless CLI / SDK contract).
        let rt = Runtime::builder(SessionId::new(session_name).expect("id"))
            .model_provider(provider.clone(), ModelName::new("test/primary").expect("m"))
            .model_provider_for_role(
                RuntimeModelRole::ApprovalReview,
                approval_provider.clone(),
                ModelName::new("test/approval").expect("m"),
            )
            .workspace_root(workspace.path())
            .workspace_writable(true)
            .permission_review_mode(mode)
            .coordinator_plan_tools()
            .build()
            .expect("headless runtime builds");
        let mut h = HandoffHarness::start(rt.clone(), provider, None);

        h.input.submit("Try standalone handoff.").await.expect("t1");
        assert_eq!(
            wait_for_tool_diagnostic(&mut h.events, "c-ho-standalone").await,
            "handoff_unsupported"
        );
        h.control.set_plan_mode(true).await.expect("arm plan");
        h.input.submit("Try plan handoff.").await.expect("t2");
        assert_eq!(
            wait_for_tool_diagnostic(&mut h.events, "c-ho-plan").await,
            "handoff_unsupported"
        );
        assert!(approval_provider.recorded_requests().is_empty());
        assert!(rt.take_pending_session_handoff().is_none());
        assert!(!workspace.path().join(".merry/handoffs").exists());
        h.close().await;
    }
}
