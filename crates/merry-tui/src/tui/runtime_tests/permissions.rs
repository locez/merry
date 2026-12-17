use super::*;
use crate::permission_prompt::PermissionOptionAction;
use merry::events::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
use merry::permissions::{
    ApprovalScope, CapabilityPolicy, PermissionAdmissionContext, PermissionAdmissionDecision,
    PermissionAdmissionSource, parse_permission_request,
};
use tokio_util::sync::CancellationToken;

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

    // Settled decision uses Once (no duplicate session grant) and clears note from session guidance.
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
            assert_eq!(review.user_note(), None);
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
