use super::{
    LocalProcessBackend, ProcessBackend, ProcessBackendMode, ProcessBackendOptions,
    TokioProcessRunner,
};
use merry_runtime::{
    AcceptedLocalWorkspaceProcessAdmission, PermissionedProcessRunnerFactory, ProcessRunner,
    StaticPermissionedProcessRunnerFactory,
};
use std::sync::Arc;

#[cfg(unix)]
pub(crate) fn find_unix_bin(name: &str) -> Option<String> {
    let path_env = crate::action_process_path();
    let path = merry_core::host_paths::find_executable_in_path(&path_env, &[name], |candidate| {
        use std::os::unix::fs::PermissionsExt;
        candidate.is_absolute()
            && candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })?;
    Some(
        path.into_os_string()
            .into_string()
            .unwrap_or_else(|raw| panic!("non-UTF-8 executable path for `{name}`: {raw:?}")),
    )
}

#[cfg(unix)]
pub(crate) fn unix_bin(name: &str) -> String {
    find_unix_bin(name).unwrap_or_else(|| {
        panic!(
            "required unix test executable `{name}` was not found in PATH `{}`",
            crate::action_process_path().to_string_lossy()
        )
    })
}

#[test]
fn session_keeps_admission_with_runner_capabilities() {
    let runner: Arc<dyn ProcessRunner> = Arc::new(TokioProcessRunner::new());
    let factory: Arc<dyn PermissionedProcessRunnerFactory> = Arc::new(
        StaticPermissionedProcessRunnerFactory::new(Arc::clone(&runner)),
    );
    let admission = AcceptedLocalWorkspaceProcessAdmission::accept_host();
    let backend = LocalProcessBackend::from_parts(admission, runner, factory);

    assert_eq!(backend.new_session().admission(), admission);
}

#[test]
fn backend_mode_is_semantic_and_does_not_encode_a_platform() {
    assert_ne!(ProcessBackendMode::Host, ProcessBackendMode::Isolated);
}

#[test]
fn backend_options_default_to_no_host_overrides() {
    let options = ProcessBackendOptions::new();
    assert!(options.path_rules().is_empty());
    assert!(options.host_integrations().is_empty());
    assert!(options.environment_overrides().is_empty());
    assert!(options.workspace_writable);
}

#[test]
fn backend_options_attach_protected_and_writable_product_paths() {
    let home = if cfg!(windows) {
        std::path::PathBuf::from(r"C:\Users\alice")
    } else {
        std::path::PathBuf::from("/home/alice")
    };
    let state_dir = home.join(".local").join("state").join("merry");
    let providers_dir = home
        .join(".local")
        .join("share")
        .join("merry")
        .join("providers");
    let config_dir = home.join(".config").join("merry");
    let skills_dir = config_dir.join("skills");
    let memory_dir = home
        .join(".local")
        .join("share")
        .join("merry")
        .join("memory");

    let policy =
        merry_core::HostPathPolicy::from_merry_dirs(state_dir.clone(), providers_dir.clone())
            .extend_product_readonly([config_dir.clone()])
            .with_product_writable_config([skills_dir.clone()])
            .with_durable_memory_root(Some(memory_dir.clone()));
    let options = ProcessBackendOptions::new().with_host_path_policy(&policy);

    assert!(options.path_rules().iter().any(|rule| {
        rule.path() == state_dir
            && rule.access() == merry_runtime::PathAccess::ReadOnly
            && rule.source() == merry_runtime::PathAccessRuleSource::ProductReadOnly
    }));
    assert!(options.path_rules().iter().any(|rule| {
        rule.path() == config_dir
            && rule.access() == merry_runtime::PathAccess::ReadOnly
            && rule.source() == merry_runtime::PathAccessRuleSource::ProductReadOnly
    }));
    assert!(!options.path_rules().iter().any(|rule| {
        rule.path() == state_dir && rule.access() == merry_runtime::PathAccess::Deny
    }));
    assert!(options.path_rules().iter().any(|rule| {
        rule.path() == providers_dir
            && rule.access() == merry_runtime::PathAccess::Deny
            && rule.source() == merry_runtime::PathAccessRuleSource::ProductPrivate
    }));
    assert!(options.path_rules().iter().any(|rule| {
        rule.path() == skills_dir
            && rule.access() == merry_runtime::PathAccess::ReadWrite
            && rule.source() == merry_runtime::PathAccessRuleSource::ProductConfig
    }));
    assert!(options.path_rules().iter().any(|rule| {
        rule.path() == memory_dir
            && rule.access() == merry_runtime::PathAccess::ReadWrite
            && rule.source() == merry_runtime::PathAccessRuleSource::DurableMemory
    }));
}

#[test]
fn live_process_backend_host_mode_replaces_and_preserves_permission_view() {
    let workspace = tempfile::tempdir().expect("workspace");
    let backend = super::LiveProcessBackend::new(
        workspace.path(),
        ProcessBackendMode::Host,
        ProcessBackendOptions::new(),
    )
    .expect("host live backend should build on every platform");
    let initial = backend.new_session();
    assert_eq!(
        initial.admission().sandbox_profile(),
        merry_runtime::LocalWorkspaceProcessSandboxProfile::Host
    );
    assert!(
        initial.permission_view().is_some(),
        "host live backend should expose the shared session permission view"
    );

    let replaced = backend
        .replace(
            workspace.path(),
            ProcessBackendMode::Host,
            ProcessBackendOptions::new(),
        )
        .expect("host live backend replacement should succeed");
    assert_eq!(
        replaced.admission().sandbox_profile(),
        merry_runtime::LocalWorkspaceProcessSandboxProfile::Host
    );
    assert!(replaced.permission_view().is_some());

    let wrapped = super::LiveProcessBackend::from_session(replaced);
    assert_eq!(
        wrapped.new_session().admission().sandbox_profile(),
        merry_runtime::LocalWorkspaceProcessSandboxProfile::Host
    );
}

#[cfg(not(all(feature = "sandbox", any(target_os = "linux", target_os = "macos"))))]
mod unsupported_tests {
    use super::{
        super::ProcessBackendError, LocalProcessBackend, ProcessBackendMode, ProcessBackendOptions,
    };

    #[test]
    fn isolated_backend_reports_unavailable_platform() {
        let temp = tempfile::tempdir().expect("temporary workspace should be created");
        let Err(error) = LocalProcessBackend::new(
            temp.path(),
            ProcessBackendMode::Isolated,
            ProcessBackendOptions::new(),
        ) else {
            panic!("isolated backend should report unsupported platforms");
        };

        assert!(matches!(
            error,
            ProcessBackendError::UnsupportedIsolation { .. }
        ));
    }
}

#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
mod sandbox_tests {
    use super::{LocalProcessBackend, ProcessBackend, ProcessBackendMode, ProcessBackendOptions};
    use std::path::PathBuf;

    #[test]
    fn backend_selection_binds_admission_to_the_selected_behavior() {
        let temp = tempfile::tempdir().expect("temporary workspace should be created");
        let host = LocalProcessBackend::new(
            temp.path(),
            ProcessBackendMode::Host,
            ProcessBackendOptions::new(),
        )
        .expect("host backend should build");
        assert_eq!(
            host.new_session().admission().sandbox_profile(),
            merry_runtime::LocalWorkspaceProcessSandboxProfile::Host
        );

        let isolated = LocalProcessBackend::new(
            temp.path(),
            ProcessBackendMode::Isolated,
            ProcessBackendOptions::new(),
        )
        .expect("isolated backend should build before process execution");
        assert_eq!(
            isolated.new_session().admission().sandbox_profile(),
            merry_runtime::LocalWorkspaceProcessSandboxProfile::LocalWorkspace
        );
    }

    #[test]
    fn sandboxed_backend_allows_user_grant_covering_product_private_directory() {
        use merry_runtime::{PathAccess, PathAccessRule, PathAccessRuleSource};

        let workspace = tempfile::tempdir().expect("workspace");
        let parent = PathBuf::from("/var/merry-path-check");
        let private = parent.join("merry/providers");
        let options = ProcessBackendOptions::new().with_path_rules([
            PathAccessRule::new(
                parent,
                PathAccess::ReadOnly,
                PathAccessRuleSource::TrustedGlobalConfig,
            ),
            PathAccessRule::new(
                private,
                PathAccess::Deny,
                PathAccessRuleSource::ProductPrivate,
            ),
        ]);

        LocalProcessBackend::sandboxed(workspace.path(), options)
            .expect("explicit user grant covering a ProductPrivate path must not block startup");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn new_session_with_read_only_workspace_and_inherited_permissions_stays_isolated() {
        use crate::{
            ProcessSessionRequest,
            process_runner::tests::{fixture_root, permission_request},
        };
        use merry_runtime::{
            ProcessActionIntent, ProcessEnvPolicy, ProcessExitStatus, ProcessRunnerContext,
        };
        use serde_json::json;

        let root = tempfile::tempdir_in(fixture_root()).expect("fixture root outside /tmp");
        let workspace = root.path().join("workspace");
        let extra = root.path().join("extra");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        std::fs::create_dir_all(&extra).expect("extra dir");
        std::fs::write(workspace.join("hello.txt"), "hi\n").expect("seed workspace");
        std::fs::write(extra.join("shared.txt"), "from-extra\n").expect("seed extra");

        let backend = LocalProcessBackend::sandboxed(&workspace, ProcessBackendOptions::new())
            .expect("isolated backend should build");
        let parent_session = backend.new_session();
        let parent_view = parent_session
            .permission_view()
            .expect("sandboxed session should expose a permission view");

        // Grant the parent session read access to `extra` via an approved request.
        let grant_request = permission_request(json!({
            "requested": {
                "paths": [{
                    "path": extra.display().to_string(),
                    "access": "ro"
                }]
            },
            "for_action": { "command": "true", "cwd": "." }
        }));
        let _ = parent_session
            .permissioned_factory()
            .runner_for_decision(&grant_request, merry_core::ApprovalScope::Session);

        let child_session = backend
            .new_session_with(
                ProcessSessionRequest::new()
                    .read_only_workspace()
                    .with_inherited_permissions(parent_view.clone()),
            )
            .expect("read-only child session should build");
        let child_view = child_session
            .permission_view()
            .expect("child session should expose its own permission view");
        assert_eq!(
            child_view
                .snapshot()
                .expect("child snapshot")
                .path_rules()
                .len(),
            parent_view
                .snapshot()
                .expect("parent snapshot")
                .path_rules()
                .len(),
            "child should inherit parent's approved ordinary path grants"
        );

        // Child can read inside workspace & inherited extra dir, and cannot write workspace.
        let read_intent = ProcessActionIntent::new(
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                format!("cat hello.txt && cat {}/shared.txt", extra.display()),
            ],
            None,
            ProcessEnvPolicy::empty(),
            None,
            4096,
            4096,
        )
        .expect("valid read intent");
        let read_out = child_session
            .runner()
            .run(
                read_intent,
                ProcessRunnerContext::new(tokio_util::sync::CancellationToken::new()),
            )
            .await
            .expect("read command should run in read-only sandbox");
        assert_eq!(
            read_out.status(),
            ProcessExitStatus::Exited(0),
            "stderr: {}",
            read_out.stderr_text()
        );
        assert!(read_out.stdout_text().contains("hi"));
        assert!(read_out.stdout_text().contains("from-extra"));

        let write_intent = ProcessActionIntent::new(
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "touch should-fail.txt".to_owned(),
            ],
            None,
            ProcessEnvPolicy::empty(),
            None,
            4096,
            4096,
        )
        .expect("valid write intent");
        let write_out = child_session
            .runner()
            .run(
                write_intent,
                ProcessRunnerContext::new(tokio_util::sync::CancellationToken::new()),
            )
            .await
            .expect("write command should execute and be refused by OS sandbox");
        assert_ne!(write_out.status(), ProcessExitStatus::Exited(0));
        assert!(!workspace.join("should-fail.txt").exists());

        // Child's extra grant must not leak back to parent.
        let child_only_dir = root.path().join("child-only");
        std::fs::create_dir_all(&child_only_dir).expect("child only dir");
        let child_grant_request = permission_request(json!({
            "requested": {
                "paths": [{
                    "path": child_only_dir.display().to_string(),
                    "access": "ro"
                }]
            },
            "for_action": { "command": "true", "cwd": "." }
        }));
        let _ = child_session
            .permissioned_factory()
            .runner_for_decision(&child_grant_request, merry_core::ApprovalScope::Session);
        assert_eq!(
            parent_view
                .snapshot()
                .expect("parent snapshot")
                .path_rules()
                .len(),
            1,
            "child-only grants must not mutate parent session permissions"
        );
    }

    #[tokio::test]
    async fn live_process_backend_replace_switches_modes_preserves_background_and_resets_permissions()
     {
        use crate::process_runner::tests::permission_request;
        use serde_json::json;

        let workspace = tempfile::tempdir().expect("workspace");
        let extra = tempfile::tempdir().expect("extra dir");
        let backend = crate::LiveProcessBackend::new(
            workspace.path(),
            ProcessBackendMode::Isolated,
            ProcessBackendOptions::new(),
        )
        .expect("live isolated backend");
        let initial_session = backend.new_session();
        assert_eq!(
            initial_session.admission().sandbox_profile(),
            merry_runtime::LocalWorkspaceProcessSandboxProfile::LocalWorkspace
        );
        let shared_permission_view = initial_session
            .permission_view()
            .expect("live backend exposes shared permission view");
        let initial_control = initial_session
            .runner()
            .background_control()
            .expect("background control");

        // Record a session-scoped grant before replacing the backend.
        let pre_reload_grant = permission_request(json!({
            "requested": {
                "paths": [{
                    "path": extra.path().display().to_string(),
                    "access": "ro"
                }]
            },
            "for_action": { "command": "true", "cwd": "." }
        }));
        let _ = initial_session
            .permissioned_factory()
            .runner_for_decision(&pre_reload_grant, merry_core::ApprovalScope::Session);
        assert_eq!(
            shared_permission_view
                .snapshot()
                .expect("snapshot")
                .path_rules()
                .len(),
            1
        );

        let intent = merry_runtime::ProcessActionIntent::new(
            vec![super::unix_bin("sleep"), "30".to_owned()],
            None,
            merry_runtime::ProcessEnvPolicy::empty(),
            None,
            1024,
            1024,
        )
        .expect("sleep intent")
        .with_background(true)
        .with_display_name(Some("live-swap-bg".to_owned()));
        let bg_output = initial_session
            .runner()
            .run(
                intent,
                merry_runtime::ProcessRunnerContext::new(Default::default()),
            )
            .await
            .expect("background sleep should start");
        let bg_id = bg_output
            .background_process_id()
            .expect("background id")
            .clone();
        assert_eq!(initial_control.list().len(), 1);
        let live_access_policy = initial_session.live_policy_handle(workspace.path(), true);
        assert!(
            live_access_policy.is_restricted(),
            "isolated backend starts with an active WorkspaceAccessPolicy"
        );

        let host_session = backend
            .replace(
                workspace.path(),
                ProcessBackendMode::Host,
                ProcessBackendOptions::new(),
            )
            .expect("live replace to host should succeed");
        assert!(
            !live_access_policy.is_restricted(),
            "live swap to Host must disable WorkspaceAccessPolicy on the shared handle"
        );
        assert_eq!(
            host_session.admission().sandbox_profile(),
            merry_runtime::LocalWorkspaceProcessSandboxProfile::Host
        );
        assert!(
            shared_permission_view
                .snapshot()
                .expect("snapshot after replace")
                .path_rules()
                .is_empty(),
            "replacing sandbox settings must clear stale pre-reload session grants on the shared view"
        );
        let child_after_swap = backend
            .new_session_with(crate::ProcessSessionRequest::new())
            .expect("subagent session after swap");
        assert_eq!(
            child_after_swap.admission().sandbox_profile(),
            merry_runtime::LocalWorkspaceProcessSandboxProfile::Host
        );

        let host_control = host_session
            .runner()
            .background_control()
            .expect("host background control");
        assert!(
            host_control.list().iter().any(|item| item.id() == &bg_id),
            "background process started before live swap must stay visible"
        );
        host_control
            .stop(&bg_id)
            .expect("background process should stop cleanly through swapped session");

        let restored_session = backend
            .replace(
                workspace.path(),
                ProcessBackendMode::Isolated,
                ProcessBackendOptions::new(),
            )
            .expect("live replace back to isolated should succeed");
        assert!(
            live_access_policy.is_restricted(),
            "live swap back to Isolated must re-enable WorkspaceAccessPolicy on the shared handle"
        );
        assert_eq!(
            restored_session.admission().sandbox_profile(),
            merry_runtime::LocalWorkspaceProcessSandboxProfile::LocalWorkspace
        );

        // Grants recorded after reload flow through the same view held by child factories.
        let _ = restored_session
            .permissioned_factory()
            .runner_for_decision(&pre_reload_grant, merry_core::ApprovalScope::Session);
        let child_after_restore = backend
            .new_session_with(
                crate::ProcessSessionRequest::new()
                    .with_inherited_permissions(shared_permission_view.clone()),
            )
            .expect("child after restore");
        assert_eq!(
            child_after_restore
                .permission_view()
                .expect("child view")
                .snapshot()
                .expect("child snapshot")
                .path_rules()
                .len(),
            1,
            "post-reload parent grants must remain visible to subsequent subagents"
        );
    }
}
