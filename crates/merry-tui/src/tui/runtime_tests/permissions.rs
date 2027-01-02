use super::*;
use crate::permission_prompt::PermissionOptionAction;
use merry::events::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
use merry::permissions::{
    ApprovalScope, CapabilityPolicy, PermissionAdmissionContext, PermissionAdmissionDecision,
    PermissionAdmissionSource, parse_permission_request,
};
use tokio_util::sync::CancellationToken;

fn spawn_network_permission_request(
    source: &Arc<ChannelPermissionAdmissionSource>,
    id: &str,
    cmd: &str,
) -> (
    CancellationToken,
    tokio::task::JoinHandle<Result<PermissionAdmissionDecision, String>>,
) {
    let request = parse_permission_request(&PendingToolCall::new(
        ToolCallId::new(id).expect("id"),
        ToolName::new("request_permissions").expect("tool"),
        ToolCallArguments::try_from(serde_json::json!({
            "requested": { "network": true },
            "for_action": { "command": cmd, "cwd": "." }
        }))
        .expect("args"),
    ))
    .expect("req");
    let token = CancellationToken::new();
    let source = Arc::clone(source);
    let child_token = token.clone();
    let task = tokio::spawn(async move {
        source
            .review(request, PermissionAdmissionContext::new(child_token))
            .await
            .map_err(|err| err.to_string())
    });
    (token, task)
}

async fn submit_and_resolve_permission_review(
    session: &mut TuiRuntimeSession,
    call_id: &str,
    requested: serde_json::Value,
    action: PermissionOptionAction,
    note: Option<&str>,
    expected_allows_workspace: bool,
) -> PermissionAdmissionDecision {
    let request = parse_permission_request(&PendingToolCall::new(
        ToolCallId::new(call_id).expect("call id"),
        ToolName::new("request_permissions").expect("tool name"),
        ToolCallArguments::try_from(serde_json::json!({
            "requested": requested,
            "for_action": { "command": "curl https://docs.rs", "cwd": "." }
        }))
        .expect("valid args"),
    ))
    .expect("valid permission request");

    let source = Arc::clone(&session.permission_source);
    let review_task = tokio::spawn(async move {
        source
            .review(
                request,
                PermissionAdmissionContext::new(CancellationToken::new()),
            )
            .await
    });

    let review_request = session
        .permission_requests
        .recv()
        .await
        .expect("review request should arrive");
    let view = session
        .enqueue_permission_review(review_request)
        .expect("review overlay view");
    assert_eq!(view.allows_workspace_persistence, expected_allows_workspace);

    let outcome = session
        .resolve_permission_review(&view.approval_id, action, note.map(str::to_owned))
        .await
        .expect("resolve permission review");
    assert!(
        outcome.warning.is_none(),
        "unexpected warning: {:?}",
        outcome.warning
    );

    review_task
        .await
        .expect("join review")
        .expect("review resolved")
}

#[tokio::test]
async fn allow_workspace_persists_to_state_dir_with_0600_hot_reloads_and_deletes_cleanly() {
    use crate::workspace_permissions::WorkspacePathAccess;

    let fixture = tempfile::tempdir().expect("fixture tempdir");
    let workspace = fixture.path().join("workspace");
    let state_dir = fixture.path().join("state");
    let external = fixture.path().join("external");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    std::fs::create_dir_all(&external).expect("external dir");
    let external_file = external.join("shared.txt");
    std::fs::write(&external_file, "hello\n").expect("seed external");

    let provider = Arc::new(crate::testing::ScriptedProvider::new(Vec::new()));
    let mut session = test_tui_runtime_session(
        &workspace,
        &state_dir,
        "workspace-persist-tui-session",
        provider,
    )
    .await;

    // Settled decision uses Once (no duplicate session grant), preserves `review.user_note()`
    // for the working model, and hot-reloads `saved.review_notes` immediately.
    match submit_and_resolve_permission_review(
        &mut session,
        "call-ws-persist",
        serde_json::json!({
            "network": true,
            "paths": [{ "path": external_file.display().to_string(), "access": "ro" }]
        }),
        PermissionOptionAction::AllowWorkspace,
        Some("Allow docs lookup for this repo"),
        true,
    )
    .await
    {
        PermissionAdmissionDecision::Approved(review) => {
            assert_eq!(review.approval_scope(), ApprovalScope::Once);
            assert_eq!(review.user_note(), Some("Allow docs lookup for this repo"));
        }
        other => panic!("expected approval, got {other:?}"),
    }

    // Zero files written into project workspace; permissions stored in XDG state dir with 0o600.
    assert_eq!(
        std::fs::read_dir(&workspace)
            .expect("read workspace")
            .count(),
        0,
        "workspace directory must remain completely untouched"
    );
    let perms_file = state_dir.join("workspace-permissions.json");
    assert!(
        perms_file.exists(),
        "workspace-permissions.json must be written"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&perms_file)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "workspace-permissions.json must be 0o600");
    }

    // In-memory state hot-reloaded immediately.
    let saved = session.saved_workspace_permissions().clone();
    assert_eq!(saved.network, Some(CapabilityPolicy::Allow));
    assert_eq!(saved.extra_paths.len(), 1);
    assert_eq!(saved.extra_paths[0].access, WorkspacePathAccess::Ro);
    assert_eq!(
        saved.review_notes,
        vec!["Allow docs lookup for this repo".to_owned()]
    );

    // Deleting each saved rule updates disk and live state cleanly.
    let saved_path = saved.extra_paths[0].path.clone();
    session
        .clear_saved_workspace_network()
        .await
        .expect("clear network");
    session
        .remove_saved_workspace_extra_path(&saved_path)
        .await
        .expect("remove extra path");
    session
        .remove_saved_workspace_review_note("Allow docs lookup for this repo")
        .await
        .expect("remove review note");
    assert!(session.saved_workspace_permissions().is_empty());

    // When process execution is externally managed (`local_process: None`),
    // workspace persistence is hidden from the approval modal presentation and
    // resolving `AllowWorkspace` falls back to `ApprovalScope::Session` so the
    // active session does not lose the grant.
    session.local_process = None;
    assert!(
        !session
            .permission_review_presentation()
            .can_persist_workspace
    );
    match submit_and_resolve_permission_review(
        &mut session,
        "call-ws-ext",
        serde_json::json!({ "network": true }),
        PermissionOptionAction::AllowWorkspace,
        None,
        false,
    )
    .await
    {
        PermissionAdmissionDecision::Approved(review) => {
            assert_eq!(review.approval_scope(), ApprovalScope::Session);
        }
        other => panic!("expected session approval fallback, got {other:?}"),
    }

    session.control.close().await.expect("close session");
}

#[tokio::test]
async fn surgical_hot_reload_preserves_unrelated_grants_and_off_to_workspace_checks_trust() {
    use merry::process::{PermissionedProcessRunnerFactory, ProcessBackend};

    // `StaticPermissionedProcessRunnerFactory` rejects `HostIntegration` requests by design,
    // so this test uses a minimal permissive factory to seed an `ssh-agent` session grant.
    struct AcceptAllFactory(Arc<dyn merry::process::ProcessRunner>);
    impl PermissionedProcessRunnerFactory for AcceptAllFactory {
        fn runner_for(
            &self,
            _request: &merry::permissions::PermissionRequest,
        ) -> Arc<dyn merry::process::ProcessRunner> {
            Arc::clone(&self.0)
        }
    }

    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    let mut session = start_configured_tui_session(
        workspace.path(),
        sessions.path(),
        Arc::new(crate::testing::ScriptedProvider::new(Vec::new())),
        TuiProcessConfig::local(SandboxMode::Off),
        |cfg| {
            cfg.with_permission_mode(PermissionMode::AlwaysApprove)
                .with_skip_workspace_trust(false)
        },
        &TuiPreferences::default(),
    )
    .await;

    let live_backend = match session.local_process.as_ref() {
        Some(LocalProcessController::Direct {
            live_process_backend,
            ..
        }) => Arc::clone(live_process_backend),
        _ => panic!("expected Direct local process controller"),
    };

    // Seed an external domain session grant + ssh_agent session grant via live backend's session.
    let backend_session = live_backend.new_session();
    let perms = backend_session
        .session_permissions()
        .expect("session permissions");
    perms
        .retain_domain_grants(["docs.rs".to_owned()])
        .expect("retain domain grant");
    let ssh_req = parse_permission_request(&PendingToolCall::new(
        ToolCallId::new("call-ssh-tui").expect("call id"),
        ToolName::new("request_permissions").expect("tool name"),
        ToolCallArguments::try_from(serde_json::json!({
            "requested": { "host_integrations": ["ssh-agent"] },
            "for_action": { "command": "ssh-add -l", "cwd": null }
        }))
        .expect("args"),
    ))
    .expect("ssh req");
    let _ = perms
        .clone()
        .with_factory(AcceptAllFactory(backend_session.runner()))
        .runner_for_decision(&ssh_req, ApprovalScope::Session);
    assert_eq!(session.active_permission_grants().grants().len(), 2);

    // 1. Toggling ssh_agent to Deny surgically revokes ONLY ssh_agent, preserving the path grant.
    let mut deny_ssh = TuiPreferences::default();
    deny_ssh.permissions.ssh_agent = Some(CapabilityPolicy::Deny);
    let outcome = session
        .apply_preferences(&deny_ssh)
        .await
        .expect("apply ssh_agent=deny");
    assert!(outcome.notice.is_none());
    let grants = session.active_permission_grants();
    assert_eq!(
        grants.grants().len(),
        1,
        "unrelated external path grant must survive ssh_agent=deny toggle"
    );
    assert!(matches!(
        grants.grants()[0].kind(),
        merry::permissions::SessionPermissionGrantKind::NetworkDomain(d) if d == "docs.rs"
    ));

    // 2. Deleting a saved ReviewNote updates review notes without clearing remaining session grants.
    session
        .workspace_permissions_store
        .mutate_for_workspace(workspace.path(), |entry| {
            entry.add_review_note("Keep this session grant intact")?;
            Ok(())
        })
        .expect("seed review note");
    session
        .remove_saved_workspace_review_note("Keep this session grant intact")
        .await
        .expect("remove review note");
    assert!(
        session
            .saved_workspace_permissions()
            .review_notes
            .is_empty()
    );
    assert_eq!(
        session.active_permission_grants().grants().len(),
        1,
        "deleting a saved review note must not wipe session grants"
    );

    // 3. Switching off -> workspace on an untrusted directory enters workspace (ro) with a notice,
    //    and trust_workspace_read_write() promotes it live and persists workspace-trust.json.
    if merry::process::probe_workspace_sandbox().is_ok() {
        let mut to_workspace = deny_ssh.clone();
        to_workspace.permissions.sandbox = Some(SandboxMode::Workspace);
        let ws_outcome = session
            .apply_preferences(&to_workspace)
            .await
            .expect("switch off -> workspace");
        assert!(
            session.is_workspace_read_only_sandbox(),
            "untrusted directory must enter workspace (ro) on off -> workspace"
        );
        assert!(
            ws_outcome
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("read-only")),
            "untrusted off -> workspace must emit read-only notice: {ws_outcome:?}"
        );
        assert!(
            !backend_session
                .live_policy_handle(workspace.path(), true)
                .workspace_writable(),
            "live policy must reflect read-only workspace"
        );

        // 3b. While in Workspace (ro), RuntimeInner.workspace_writable is false (no .git/info/exclude
        //     touch on Plan Mode); switching Workspace (ro) -> SandboxMode::Off must flip runtime
        //     writability to true live even though trust remains false.
        let git_dir = workspace.path().join(".git");
        std::fs::create_dir_all(git_dir.join("objects")).expect("objects");
        std::fs::create_dir_all(git_dir.join("info")).expect("info");
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        session
            .control
            .set_plan_mode(true)
            .await
            .expect("enable plan mode while ro");
        assert!(
            !git_dir.join("info/exclude").exists(),
            "Workspace (ro) must keep RuntimeInner.workspace_writable == false"
        );

        let mut back_to_off = to_workspace.clone();
        back_to_off.permissions.sandbox = Some(SandboxMode::Off);
        session
            .apply_preferences(&back_to_off)
            .await
            .expect("switch workspace (ro) -> off");
        session
            .control
            .set_plan_mode(false)
            .await
            .expect("disable plan mode");
        session
            .control
            .set_plan_mode(true)
            .await
            .expect("enable plan mode while sandbox off");
        assert!(
            git_dir.join("info/exclude").exists(),
            "Workspace (ro) -> Off must update RuntimeInner.workspace_writable to true live"
        );
        session
            .control
            .set_plan_mode(false)
            .await
            .expect("disable plan mode before trust promotion");
        session
            .apply_preferences(&to_workspace)
            .await
            .expect("switch off -> workspace (ro) before trust promotion");

        session
            .trust_workspace_read_write()
            .await
            .expect("promote workspace trust to rw");
        assert!(
            !session.is_workspace_read_only_sandbox(),
            "trust promotion must flip workspace to rw live"
        );
        assert!(
            backend_session
                .live_policy_handle(workspace.path(), true)
                .workspace_writable(),
            "live policy must reflect rw workspace after trust promotion"
        );
        let (_, stored_trust) = crate::workspace_trust::lookup_stored_trust_async(
            workspace.path().to_path_buf(),
            sessions.path().to_path_buf(),
        )
        .await
        .expect("lookup trust");
        assert_eq!(
            stored_trust,
            Some(crate::workspace_trust::TrustWorkspace::Yes)
        );
    }

    session.control.close().await.expect("close session");
}

#[tokio::test]
async fn fifo_queue_prunes_mid_queue_cancellations_and_resolution_clears_lock_on_all_branches() {
    use crate::tui::{
        controller::{ControllerEffect, apply_resolve_permission_effect, handle_key_event},
        keymap::Keymap,
        state::TuiState,
        theme::TuiTheme,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let workspace = tempfile::tempdir().expect("workspace");
    let state_dir = tempfile::tempdir().expect("state");
    let provider = Arc::new(crate::testing::ScriptedProvider::new(Vec::new()));
    let mut session = test_tui_runtime_session(
        workspace.path(),
        state_dir.path(),
        "perm-queue-prune-session",
        provider,
    )
    .await;

    let permission_source = Arc::clone(&session.permission_source);

    let (tok1, task1) =
        spawn_network_permission_request(&permission_source, "q1", "rm -rf ../tmp-cache");
    let r1 = session.permission_requests.recv().await.expect("r1");
    let v1 = session.enqueue_permission_review(r1).expect("v1");
    assert_eq!(v1.queue_previews.len(), 1);
    assert_eq!(v1.queue_previews[0].label, "rm");

    let (tok2, _task2) =
        spawn_network_permission_request(&permission_source, "q2", "curl https://example.com");
    let r2 = session.permission_requests.recv().await.expect("r2");
    let v1_with_2 = session.enqueue_permission_review(r2).expect("v1+2");
    assert_eq!(v1_with_2.approval_id, v1.approval_id);
    assert_eq!(
        v1_with_2
            .queue_previews
            .iter()
            .map(|p| p.label.as_str())
            .collect::<Vec<_>>(),
        vec!["rm", "curl"]
    );

    let (_tok3, task3) =
        spawn_network_permission_request(&permission_source, "q3", "git push origin main");
    let r3 = session.permission_requests.recv().await.expect("r3");
    let v1_with_3 = session.enqueue_permission_review(r3).expect("v1+3");
    assert_eq!(
        v1_with_3
            .queue_previews
            .iter()
            .map(|p| p.label.as_str())
            .collect::<Vec<_>>(),
        vec!["rm", "curl", "git"]
    );

    // Mid-queue cancellation (`curl`) is pruned immediately across the full queue (no ghost pill).
    tok2.cancel();
    let pruned = session
        .prune_cancelled_permission_reviews()
        .expect("mid-queue cancel must emit updated front view")
        .expect("front still active");
    assert_eq!(pruned.approval_id, v1.approval_id);
    assert_eq!(
        pruned
            .queue_previews
            .iter()
            .map(|p| p.label.as_str())
            .collect::<Vec<_>>(),
        vec!["rm", "git"]
    );

    // Wire into TuiState: verify double-Enter lock, Err branch lock clear, Ok(Some) in-place transition,
    // and Ok(None) dock dismissal.
    let mut state = TuiState::new(
        workspace.path().to_path_buf(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.open_permission_review_view(pruned);

    // First Enter locks `submitting_approval_id`; second Enter while in flight is swallowed.
    let first = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    let ControllerEffect::ResolvePermission {
        approval_id,
        action,
        note,
    } = first
    else {
        panic!("expected ResolvePermission, got {first:?}");
    };
    assert!(state.permission_dock().is_some_and(|d| d.is_submitting()));
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );

    // Err branch (stale/mismatched approval_id) must clear `submitting_approval_id` so UI never deadlocks.
    assert!(
        apply_resolve_permission_effect(
            &mut session,
            &mut state,
            "stale-approval-id",
            action,
            None,
        )
        .await
        .is_err()
    );
    assert!(state.permission_dock().is_some_and(|d| !d.is_submitting()));

    // Real cancellation of the front item (`tok1.cancel()` -> `Closed` / `is_cancelled()`) must
    // NOT fail or crash the controller; it gracefully advances in place to `git` (2/2).
    tok1.cancel();
    apply_resolve_permission_effect(&mut session, &mut state, &approval_id, action, note)
        .await
        .expect("cancelled front must advance cleanly without failing TUI");
    let _ = task1.await;
    let dock_after_first = state.permission_dock().expect("dock stays open for 2/2");
    assert!(!dock_after_first.is_submitting());
    assert_eq!(dock_after_first.view().queue_total, 1);
    assert_eq!(dock_after_first.view().queue_previews[0].label, "git");
    let second_id = dock_after_first.approval_id().to_owned();

    // Ok(None) resolves final item and explicitly dismisses the dock.
    apply_resolve_permission_effect(
        &mut session,
        &mut state,
        &second_id,
        PermissionOptionAction::Deny,
        None,
    )
    .await
    .expect("resolve 2/2");
    let _ = task3.await;
    assert!(state.permission_dock().is_none());

    session.control.close().await.expect("close session");
}

#[tokio::test]
async fn coalesced_double_enter_in_single_vt_batch_never_submits_second_approval() {
    use crate::tui::{
        controller::{ControllerHost, run_controller},
        input_history_store::InputHistoryStore,
        keymap::Keymap,
        preferences::TuiPreferencesStore,
        state::TuiState,
        terminal::TerminalSession,
        theme::TuiTheme,
        virtual_terminal::{VirtualOutputSink, VirtualTerminalConfig},
    };

    let workspace = tempfile::tempdir().expect("workspace");
    let state_dir = tempfile::tempdir().expect("state");
    let provider = Arc::new(crate::testing::ScriptedProvider::new(Vec::new()));
    let session = test_tui_runtime_session(
        workspace.path(),
        state_dir.path(),
        "coalesced-double-enter-session",
        provider,
    )
    .await;

    use tokio::sync::Notify;

    let (_t1, mut task1) = spawn_network_permission_request(
        &session.permission_source,
        "batch-1",
        "curl https://alpha.example",
    );
    let (t2, task2) = spawn_network_permission_request(
        &session.permission_source,
        "batch-2",
        "wget https://beta-unique.test",
    );

    let two_queued = Arc::new(Notify::new());
    let second_rendered = Arc::new(Notify::new());
    let two_queued_cb = Arc::clone(&two_queued);
    let second_rendered_cb = Arc::clone(&second_rendered);
    let render_sync = std::sync::Mutex::new((0u8, String::new()));

    let (mut terminal, handle) = TerminalSession::enter_virtual(
        VirtualTerminalConfig::new(90, 26),
        VirtualOutputSink::from_callback(move |bytes| {
            let mut guard = render_sync.lock().expect("output buffer");
            guard.1.push_str(&String::from_utf8_lossy(&bytes));
            if guard.0 == 0 && guard.1.contains("(1/2)") {
                guard.0 = 1;
                guard.1.clear();
                two_queued_cb.notify_one();
            } else if guard.0 == 1 && guard.1.contains("beta-unique") {
                guard.0 = 2;
                second_rendered_cb.notify_one();
            }
        }),
    )
    .expect("enter vt");
    let mut state = TuiState::new(
        workspace.path().to_path_buf(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.insert_input_str("hidden draft must not submit");
    let prefs_store = TuiPreferencesStore::new(state_dir.path().join("tui-preferences.json"));
    let history_store = InputHistoryStore::for_workspace(state_dir.path(), workspace.path());
    let controller = tokio::spawn(async move {
        let host = ControllerHost {
            preferences_store: &prefs_store,
            input_history_store: &history_store,
            provider_management: None,
            allow_cross_workspace_resume: false,
            update_notice: None,
            model_cards_sync: None,
        };
        run_controller(&mut terminal, session, state, host).await
    });

    // Wait deterministically until both requests are queued and rendered as "(1/2)",
    // then send TWO Enter keys in ONE VT chunk so `drain_queued_events` coalesces them.
    let timeout = std::time::Duration::from_secs(2);
    tokio::time::timeout(timeout, two_queued.notified())
        .await
        .expect("controller should render both queued approvals as (1/2)");
    handle.send_input(b"\r\r").expect("send double enter");

    // Request 1 must resolve promptly.
    let res1 = tokio::time::timeout(timeout, &mut task1)
        .await
        .expect("first approval should resolve")
        .expect("join 1")
        .expect("decision 1");
    assert!(matches!(res1, PermissionAdmissionDecision::Approved(_)));

    // Wait deterministically for the post-batch render of request 2 (`second-approval`),
    // confirming the coalesced loop finished and dropped the trailing Enter without submitting 2/2.
    tokio::time::timeout(timeout, second_rendered.notified())
        .await
        .expect("controller should render second approval after resolving first");
    assert!(
        !task2.is_finished(),
        "second Enter in the same coalesced batch must NOT auto-submit 2/2"
    );

    t2.cancel();
    let _ = task2.await;
    handle.shutdown();
    let _ = controller.await.expect("join controller");
}
