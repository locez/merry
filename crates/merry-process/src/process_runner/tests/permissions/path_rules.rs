//! Path capability admission: trusted rules, review materialization, session
//! retention, symlink aliases, and the read-only and deny ceilings.

use crate::process_runner::tests::{permission_request, request_process_intent};
use crate::process_runner::{
    ProcessSessionPermissions, WorkspaceProcessRunner, WorkspaceProcessRunnerFactory,
};
use merry_core::ApprovalScope;
use merry_runtime::{
    PathAccess, PathAccessRule, PathAccessRuleSource, PermissionedProcessRunnerFactory,
};
use serde_json::json;
use std::path::PathBuf;

fn contains_path(paths: &[String], expected: &str) -> bool {
    paths.iter().any(|path| path == expected)
}

#[cfg(unix)]
#[test]
fn permissioned_factory_matches_rules_through_symlink_aliases() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("temporary path");
    let real = temp.path().join("real");
    let link = temp.path().join("link");
    std::fs::create_dir_all(&real).expect("real directory");
    symlink(&real, &link).expect("directory symlink");

    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_path_rules([PathAccessRule::new(
            real.clone(),
            PathAccess::ReadWrite,
            PathAccessRuleSource::TrustedGlobalConfig,
        )]);
    let request = permission_request(json!({
        "requested": {
            "paths": [{
                "path": link.to_str().expect("UTF-8 test path"),
                "access": "rw"
            }]
        },
        "for_action": { "command": "touch", "cwd": "." }
    }));

    assert!(
        factory
            .request_capabilities_are_satisfied(&request)
            .expect("path capability should be evaluated")
    );

    let denied_factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_path_rules([PathAccessRule::new(
            real,
            PathAccess::Deny,
            PathAccessRuleSource::TrustedGlobalConfig,
        )]);
    assert!(
        !denied_factory
            .request_capabilities_are_satisfied(&request)
            .expect("denied path capability should be evaluated")
    );
}

#[test]
fn permissioned_factory_preserves_trusted_path_rules() {
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_path_rules([PathAccessRule::new(
            PathBuf::from("/var/log"),
            PathAccess::ReadOnly,
            PathAccessRuleSource::TrustedGlobalConfig,
        )]);
    let request = permission_request(json!({
        "requested": { "network": true },
        "for_action": { "command": "cargo test", "cwd": "." }
    }));

    let launch = factory
        .build_runner(&request)
        .plan_for(request_process_intent(&request))
        .expect("trusted path launch");

    let resolved_var_log = merry_core::host_paths::resolve_path_with_existing_ancestor(
        std::path::Path::new("/var/log"),
    );
    assert!(contains_path(
        launch.read_only(),
        resolved_var_log.to_str().expect("utf-8 path")
    ));
    assert!(launch.network());
}

#[test]
fn permissioned_factory_materializes_requested_path_rules() {
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry");
    let request = permission_request(json!({
        "requested": {
            "paths": [{ "path": "deps/cache", "access": "rw" }]
        },
        "for_action": { "command": "cargo test", "cwd": "." }
    }));

    let launch = factory
        .build_runner(&request)
        .plan_for(request_process_intent(&request))
        .expect("requested path launch");

    assert!(contains_path(
        launch.read_write(),
        "/workspace/merry/deps/cache"
    ));
    assert!(!launch.network());
}

#[test]
fn permissioned_factory_keeps_approved_paths_for_later_actions() {
    let session_permissions = ProcessSessionPermissions::new();
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_session_permissions(session_permissions.clone());
    let base_runner = WorkspaceProcessRunner::new_at_workspace_root("/workspace/merry")
        .with_session_permissions(session_permissions);
    let first_request = permission_request(json!({
        "requested": {
            "paths": [
                { "path": "/var/lib/merry-demo.txt", "access": "ro" }
            ]
        },
        "for_action": { "command": "touch /var/lib/merry-demo.txt", "cwd": null }
    }));
    let later_request = permission_request(json!({
        "requested": { "network": true },
        "for_action": { "command": "cat /var/lib/merry-demo.txt", "cwd": null }
    }));

    // `runner_for` / ApprovalScope::Once must NOT silently retain path grants.
    let _ = factory.runner_for(&first_request);
    let after_once = base_runner
        .plan_for(request_process_intent(&later_request))
        .expect("later ordinary process plan after once should build");
    let resolved_demo = merry_core::host_paths::resolve_path_with_existing_ancestor(
        std::path::Path::new("/var/lib/merry-demo.txt"),
    );
    assert!(
        !contains_path(
            after_once.read_only(),
            resolved_demo.to_str().expect("utf-8 path")
        ),
        "ApprovalScope::Once must not leak path grants to later actions"
    );

    // Explicit ApprovalScope::Session retains the path grant for later actions.
    let _ = factory.runner_for_decision(&first_request, ApprovalScope::Session);
    let launch = base_runner
        .plan_for(request_process_intent(&later_request))
        .expect("later ordinary process plan should build");

    let resolved_tmp =
        merry_core::host_paths::resolve_path_with_existing_ancestor(std::path::Path::new("/tmp"));
    let resolved_var_tmp = merry_core::host_paths::resolve_path_with_existing_ancestor(
        std::path::Path::new("/var/tmp"),
    );
    assert!(contains_path(
        launch.read_only(),
        resolved_demo.to_str().expect("utf-8 path")
    ));
    assert!(!launch.network());
    assert!(contains_path(
        launch.read_write(),
        resolved_tmp.to_str().expect("utf-8 path")
    ));
    assert!(contains_path(
        launch.read_write(),
        resolved_var_tmp.to_str().expect("utf-8 path")
    ));
}

#[test]
fn permissioned_factory_reuses_parent_path_grants_for_descendants() {
    let session_permissions = ProcessSessionPermissions::new();
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_session_permissions(session_permissions);
    let parent_request = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/var/merry-parent", "access": "rw" }]
        },
        "for_action": { "command": "mkdir -p /var/merry-parent", "cwd": null }
    }));
    let descendant_read_write_request = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/var/merry-parent/hello.txt", "access": "rw" }]
        },
        "for_action": { "command": "cat /var/merry-parent/hello.txt", "cwd": null }
    }));
    let descendant_read_only_request = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/var/merry-parent/hello.txt", "access": "ro" }]
        },
        "for_action": { "command": "cat /var/merry-parent/hello.txt", "cwd": null }
    }));
    let network_request = permission_request(json!({
        "requested": { "network": true },
        "for_action": { "command": "curl https://example.invalid", "cwd": null }
    }));

    let _ = factory.runner_for_decision(&parent_request, ApprovalScope::Session);
    assert!(
        factory
            .request_capabilities_are_satisfied(&descendant_read_write_request)
            .expect("descendant write capability query should succeed")
    );
    assert!(
        factory
            .request_capabilities_are_satisfied(&descendant_read_only_request)
            .expect("descendant read capability query should succeed")
    );
    assert!(
        !factory
            .request_capabilities_are_satisfied(&network_request)
            .expect("network capability query should succeed")
    );

    let read_only_factory =
        WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
            .with_session_permissions(ProcessSessionPermissions::new());
    let read_only_parent_request = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/var/merry-parent", "access": "ro" }]
        },
        "for_action": { "command": "cat /var/merry-parent/hello.txt", "cwd": null }
    }));

    let _ =
        read_only_factory.runner_for_decision(&read_only_parent_request, ApprovalScope::Session);
    assert!(
        read_only_factory
            .request_capabilities_are_satisfied(&descendant_read_only_request)
            .expect("read-only descendant capability query should succeed")
    );
    assert!(
        !read_only_factory
            .request_capabilities_are_satisfied(&descendant_read_write_request)
            .expect("read-write upgrade capability query should succeed")
    );
}

#[test]
fn permissioned_factory_caps_requested_write_to_trusted_read_only_rule() {
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_path_rules([PathAccessRule::new(
            PathBuf::from("/opt/merry-readonly"),
            PathAccess::ReadOnly,
            PathAccessRuleSource::TrustedGlobalConfig,
        )]);
    let request = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/opt/merry-readonly", "access": "rw" }]
        },
        "for_action": { "command": "cargo test", "cwd": "." }
    }));

    factory
        .validate_request(&request)
        .expect("read-only policy should cap rather than reject a write request");
    let launch = factory
        .build_runner(&request)
        .plan_for(request_process_intent(&request))
        .expect("capped path launch");

    assert!(contains_path(launch.read_only(), "/opt/merry-readonly"));
    assert!(!contains_path(launch.read_write(), "/opt/merry-readonly"));
}

#[test]
fn permissioned_factory_rejects_requested_path_under_configured_deny() {
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_path_rules([PathAccessRule::new(
            PathBuf::from("/workspace/merry/secrets"),
            PathAccess::Deny,
            PathAccessRuleSource::TrustedGlobalConfig,
        )]);
    let request = permission_request(json!({
        "requested": {
            "paths": [{ "path": "secrets/token", "access": "ro" }]
        },
        "for_action": { "command": "cat secrets/token", "cwd": null }
    }));

    let error = factory
        .validate_request(&request)
        .expect_err("configured deny must be a hard policy boundary");
    assert!(
        error
            .to_string()
            .contains("denied by configured path policy")
    );
}

#[test]
fn permissioned_factory_blocks_parent_bypasses_and_keeps_product_readonly_writes_action_scoped() {
    let state_dir = PathBuf::from("/home/alice/.local/state/merry");
    let providers_dir = PathBuf::from("/home/alice/.local/share/merry/providers");
    let session = ProcessSessionPermissions::new();
    let session_view = session.view();
    let base_rules = [
        PathAccessRule::new(
            state_dir.clone(),
            PathAccess::ReadOnly,
            PathAccessRuleSource::ProductReadOnly,
        ),
        PathAccessRule::new(
            providers_dir.clone(),
            PathAccess::Deny,
            PathAccessRuleSource::ProductPrivate,
        ),
    ];
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_path_rules(base_rules.clone())
        .with_session_permissions(session.clone());
    let base_runner = WorkspaceProcessRunner::new_at_workspace_root("/workspace/merry")
        .with_path_rules(base_rules)
        .with_session_permissions(session);

    // Reading inside ProductReadOnly is already satisfied without review.
    let read_state = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/home/alice/.local/state/merry/sessions", "access": "ro" }]
        },
        "for_action": { "command": "ls /home/alice/.local/state/merry/sessions", "cwd": "." }
    }));
    assert!(
        factory
            .request_capabilities_are_satisfied(&read_state)
            .expect("read-only state query should succeed")
    );

    // Parent-directory write request covering ProductReadOnly must be rejected.
    let parent_state_write = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/home/alice/.local/state", "access": "rw" }]
        },
        "for_action": { "command": "touch /home/alice/.local/state/merry/x", "cwd": "." }
    }));
    let parent_ro_err = factory
        .validate_request(&parent_state_write)
        .expect_err("parent rw request covering ProductReadOnly must be rejected");
    assert!(
        parent_ro_err
            .to_string()
            .contains("covers Merry protected read-only path"),
        "{parent_ro_err}"
    );

    // Parent-directory read or write request covering ProductPrivate (providers/) must be rejected.
    for (parent, access) in [
        ("/home/alice/.local/share", "ro"),
        ("/home/alice/.local/share", "rw"),
        ("/home/alice", "ro"),
        ("/home/alice", "rw"),
    ] {
        let req = permission_request(json!({
            "requested": {
                "paths": [{ "path": parent, "access": access }]
            },
            "for_action": { "command": "ls", "cwd": "." }
        }));
        let err = factory
            .validate_request(&req)
            .expect_err("ancestor of ProductPrivate deny must be rejected");
        assert!(
            err.to_string().contains("covers denied path"),
            "parent={parent} access={access}: {err}"
        );
    }

    // Direct write on ProductReadOnly requires review, works for that ONE action,
    // and is never retained in session permissions.
    let write_logs = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/home/alice/.local/state/merry/logs", "access": "rw" }]
        },
        "for_action": { "command": "touch /home/alice/.local/state/merry/logs/note", "cwd": "." }
    }));
    assert!(
        !factory
            .request_capabilities_are_satisfied(&write_logs)
            .expect("write query on ProductReadOnly must require review")
    );
    factory
        .validate_request(&write_logs)
        .expect("direct write on ProductReadOnly should be reviewable");
    let approved_runner = factory.runner_for(&write_logs);
    let _ = approved_runner;
    assert!(
        session_view
            .snapshot()
            .expect("session snapshot")
            .path_rules()
            .is_empty(),
        "approved write on ProductReadOnly must stay action-scoped and never persist in session"
    );
    assert!(
        !factory
            .request_capabilities_are_satisfied(&write_logs)
            .expect("subsequent write on ProductReadOnly must still require review")
    );
    let resolved_state = merry_core::host_paths::resolve_path_with_existing_ancestor(&state_dir);
    let resolved_state_str = resolved_state.to_str().expect("utf-8 state dir");
    let resolved_logs =
        merry_core::host_paths::resolve_path_with_existing_ancestor(&state_dir.join("logs"));
    let resolved_logs_str = resolved_logs.to_str().expect("utf-8 logs dir");
    let follow_up_launch = base_runner
        .plan_for(request_process_intent(&write_logs))
        .expect("subsequent base launch");
    assert!(contains_path(
        follow_up_launch.read_only(),
        resolved_state_str
    ));
    assert!(!contains_path(
        follow_up_launch.read_write(),
        resolved_state_str
    ));
    assert!(!contains_path(
        follow_up_launch.read_write(),
        resolved_logs_str
    ));

    // Verify the one-shot runner itself actually receives read_write for the approved target.
    let raw_factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_path_rules([PathAccessRule::new(
            state_dir.clone(),
            PathAccess::ReadOnly,
            PathAccessRuleSource::ProductReadOnly,
        )]);
    let direct_state_write = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/home/alice/.local/state/merry", "access": "rw" }]
        },
        "for_action": { "command": "touch /home/alice/.local/state/merry/note", "cwd": "." }
    }));
    let approved_launch = raw_factory
        .build_runner(&direct_state_write)
        .plan_for(request_process_intent(&direct_state_write))
        .expect("approved direct write launch");
    assert!(contains_path(
        approved_launch.read_write(),
        resolved_state_str
    ));

    // Nested built-in ProductPrivate secret inside ProductReadOnly:
    // - Direct request is allowed to enter permission review (built-in rules never hard-deny),
    //   and is tagged ProtectedMetadata so it is never retained in session permissions.
    // - Broad parent write covering the secret is still rejected before review.
    let nested_secret = state_dir.join("external.key");
    let nested_session_permissions = ProcessSessionPermissions::new();
    let nested_factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_path_rules([
            PathAccessRule::new(
                state_dir.clone(),
                PathAccess::ReadOnly,
                PathAccessRuleSource::ProductReadOnly,
            ),
            PathAccessRule::new(
                nested_secret,
                PathAccess::Deny,
                PathAccessRuleSource::ProductPrivate,
            ),
        ])
        .with_session_permissions(nested_session_permissions.clone());
    let read_nested_secret = permission_request(json!({
        "requested": {
            "paths": [{ "path": "/home/alice/.local/state/merry/external.key", "access": "ro" }]
        },
        "for_action": { "command": "cat /home/alice/.local/state/merry/external.key", "cwd": "." }
    }));
    nested_factory
        .validate_request(&read_nested_secret)
        .expect("direct request on built-in ProductPrivate must be reviewable, not hard-denied");
    let _ = nested_factory.runner_for_decision(&read_nested_secret, ApprovalScope::Session);
    assert!(
        nested_session_permissions
            .view()
            .snapshot()
            .expect("snapshot")
            .path_rules()
            .is_empty(),
        "approved built-in ProductPrivate grant must never persist into session permissions"
    );
    let state_write_covering_secret = nested_factory
        .validate_request(&direct_state_write)
        .expect_err("writing state_dir when it contains a protected secret must be rejected");
    assert!(
        state_write_covering_secret
            .to_string()
            .contains("covers denied path")
    );

    // Explicit user config.toml `readwrite_paths` overrides default ProductReadOnly.
    let user_rw_factory = WorkspaceProcessRunnerFactory::new_at_workspace_root("/workspace/merry")
        .with_path_rules([
            PathAccessRule::new(
                state_dir.clone(),
                PathAccess::ReadOnly,
                PathAccessRuleSource::ProductReadOnly,
            ),
            PathAccessRule::new(
                state_dir,
                PathAccess::ReadWrite,
                PathAccessRuleSource::TrustedGlobalConfig,
            ),
        ]);
    assert!(
        user_rw_factory
            .request_capabilities_are_satisfied(&direct_state_write)
            .expect("explicit config.toml readwrite_paths should override default ProductReadOnly")
    );
}

#[test]
fn infer_missing_path_capabilities_handles_external_paths_and_filters_false_positives() {
    use PathAccess::{Deny, ReadOnly as Ro, ReadWrite as Rw};
    use PathAccessRuleSource as Src;
    use std::path::Path;

    let temp = tempfile::tempdir_in(super::super::sandbox_execution::fixture_root()).unwrap();
    let root = merry_core::host_paths::resolve_path_with_existing_ancestor(temp.path());
    let (ws, home) = (root.join("w"), root.join("h"));
    let (app, denied, priv_d) = (home.join(".c/a"), home.join(".deny"), home.join(".priv"));
    let (cfg, sib, deny_f, priv_f, cargo) = (
        app.join("c"),
        root.join("o/r"),
        denied.join("t"),
        priv_d.join("k"),
        home.join(".cargo/c"),
    );
    for f in [&ws.join("C"), &cfg, &sib, &deny_f, &priv_f, &cargo] {
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "x\n").unwrap();
    }

    let env = crate::WorkspaceProcessEnvironment::new("/usr/bin", &home, "/tmp").unwrap();
    let fac = WorkspaceProcessRunnerFactory::new_at_workspace_root(&ws)
        .with_environment(env)
        .with_path_rules([
            PathAccessRule::new(cargo.clone(), Ro, Src::DefaultDevelopmentBaseline),
            PathAccessRule::new(denied, Deny, Src::TrustedGlobalConfig),
            PathAccessRule::new(priv_d, Deny, Src::ProductPrivate),
        ])
        .with_session_permissions(ProcessSessionPermissions::new());
    assert!(fac.enforces_filesystem_sandbox());

    let infer = |xs: &[(&Path, PathAccess)]| {
        let refs: Vec<_> = xs
            .iter()
            .map(|(p, a)| merry_runtime::ShellPathReference {
                path: p.into(),
                access: *a,
            })
            .collect();
        fac.backend()
            .missing_external_path_capabilities(&refs)
            .unwrap()
    };

    let got = infer(&[(&cfg, Ro), (&sib, Ro)]);
    assert_eq!(
        got.iter()
            .map(|c| (c.path(), c.access()))
            .collect::<Vec<_>>(),
        vec![(cfg.to_str().unwrap(), Ro), (sib.to_str().unwrap(), Ro)]
    );
    for (p, a) in [
        (Path::new("/api/v1"), Ro),
        (Path::new("/tmp/x"), Rw),
        (Path::new("/dev/null"), Rw),
        (Path::new("/etc/hosts"), Ro),
        (Path::new("/usr/bin/env"), Ro),
        (&ws.join("C"), Ro),
        (&cargo, Ro),
        (&deny_f, Ro),
    ] {
        assert!(infer(&[(p, a)]).is_empty(), "{p:?}");
    }
    let p_caps = infer(&[(&priv_f, Ro)]);
    assert_eq!(
        (p_caps.len(), p_caps[0].path()),
        (1, priv_f.to_str().unwrap())
    );

    let n_caps = infer(&[(&app.join("n"), Rw)]);
    assert_eq!((n_caps.len(), n_caps[0].access()), (1, Rw));
    #[cfg(target_os = "linux")]
    {
        assert_eq!(n_caps[0].path(), app.to_str().unwrap());
        assert!(infer(&[(&home.join("top"), Rw)]).is_empty());
    }
    #[cfg(not(target_os = "linux"))]
    assert_eq!(n_caps[0].path(), app.join("n").to_str().unwrap());

    let req = permission_request(json!({
        "requested": { "paths": [{ "path": cfg.to_str().unwrap(), "access": "ro" }] },
        "for_action": { "command": "cat ~/.c/a/c", "cwd": "." }
    }));
    let _ = fac.runner_for_decision(&req, ApprovalScope::Session);
    assert!(infer(&[(&cfg, Ro)]).is_empty());
}

#[test]
fn infer_missing_path_capabilities_uses_default_working_dir_for_relative_shell_paths() {
    let temp = tempfile::tempdir_in(super::super::sandbox_execution::fixture_root())
        .expect("fixture tempdir");
    let root = merry_core::host_paths::resolve_path_with_existing_ancestor(temp.path());
    let (workspace, home) = (root.join("workspace"), root.join("home"));
    let foo_dir = workspace.join("crates/foo");
    let bar_dir = workspace.join("crates/bar");
    let outside_dir = root.join("outside");
    let outside_secret = outside_dir.join("secret.txt");
    for dir in [&foo_dir, &bar_dir, &home, &outside_dir] {
        std::fs::create_dir_all(dir).expect("create fixture dir");
    }
    std::fs::write(bar_dir.join("lib.rs"), "pub fn ok() {}\n").expect("seed sibling");
    std::fs::write(&outside_secret, "top-secret\n").expect("seed outside secret");

    let env =
        crate::WorkspaceProcessEnvironment::new("/usr/bin", &home, "/tmp").expect("sandbox env");
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root(&workspace)
        .with_default_working_dir(Some(std::path::PathBuf::from("crates/foo")))
        .with_environment(env)
        .with_session_permissions(ProcessSessionPermissions::new());
    let default_base = factory.backend().default_cwd_base();
    assert_eq!(default_base, foo_dir);

    let in_ws_ref = merry_runtime::ShellPathReference {
        path: bar_dir.join("lib.rs"),
        access: PathAccess::ReadOnly,
    };
    let in_ws_caps = factory
        .backend()
        .missing_external_path_capabilities(&[in_ws_ref])
        .expect("infer in-workspace paths");
    assert!(
        in_ws_caps.is_empty(),
        "sibling workspace path must not infer external capabilities: {in_ws_caps:?}"
    );

    let escape_ref = merry_runtime::ShellPathReference {
        path: outside_secret.clone(),
        access: PathAccess::ReadOnly,
    };
    let escape_caps = factory
        .backend()
        .missing_external_path_capabilities(&[escape_ref])
        .expect("infer external path");
    assert_eq!(
        escape_caps
            .iter()
            .map(|cap| (cap.path(), cap.access()))
            .collect::<Vec<_>>(),
        vec![(
            outside_secret.to_str().expect("utf8 path"),
            PathAccess::ReadOnly
        )]
    );
}

#[test]
fn read_only_workspace_rejects_workspace_git_and_ancestor_write_requests() {
    let temp = tempfile::tempdir_in(super::super::sandbox_execution::fixture_root())
        .expect("fixture tempdir");
    let root = merry_core::host_paths::resolve_path_with_existing_ancestor(temp.path());
    let workspace = root.join("workspace");
    let git_dir = workspace.join(".git");
    let outside = root.join("outside");
    std::fs::create_dir_all(workspace.join("src")).expect("workspace src");
    std::fs::create_dir_all(&git_dir).expect("git dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(workspace.join("src/lib.rs"), "pub fn ok() {}\n").expect("seed file");
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("seed HEAD");

    let session = ProcessSessionPermissions::new();
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root(&workspace)
        .read_only_workspace()
        .with_session_permissions(session.clone());

    let mut blocked_targets = vec![
        ("src/lib.rs".to_owned(), "workspace relative file"),
        (
            workspace.join("src/lib.rs").to_string_lossy().into_owned(),
            "workspace absolute file",
        ),
        (".".to_owned(), "workspace root relative"),
        (workspace.to_string_lossy().into_owned(), "workspace root"),
        (".git/HEAD".to_owned(), "workspace git metadata"),
        (git_dir.to_string_lossy().into_owned(), "workspace .git dir"),
        (root.to_string_lossy().into_owned(), "workspace ancestor"),
    ];
    #[cfg(unix)]
    {
        let external_link = outside.join("ws-link");
        std::os::unix::fs::symlink(workspace.join("src/lib.rs"), &external_link)
            .expect("external symlink into workspace");
        blocked_targets.push((
            external_link.to_string_lossy().into_owned(),
            "external symlink to workspace file",
        ));
    }
    for (target, label) in blocked_targets {
        let req = permission_request(json!({
            "requested": { "paths": [{ "path": target, "access": "rw" }] },
            "for_action": { "command": "touch x", "cwd": "." }
        }));
        let val_err = factory
            .validate_request(&req)
            .expect_err(&format!("{label} rw request must fail validate_request"));
        assert!(
            val_err.to_string().contains("read-only"),
            "{label}: {val_err}"
        );
        let prep_err = factory
            .backend()
            .prepare_approved_request(&req)
            .err()
            .unwrap_or_else(|| panic!("{label} rw request must fail prepare_approved_request"));
        assert!(
            prep_err.to_string().contains("read-only"),
            "{label}: {prep_err}"
        );
        let _ = factory.runner_for_decision(&req, ApprovalScope::Session);
        assert!(
            session
                .view()
                .snapshot()
                .expect("snapshot")
                .path_rules()
                .is_empty(),
            "{label} rejection must not pollute session permissions"
        );
    }

    // Read-only workspace reads remain satisfied without review, and external
    // sibling write requests remain reviewable and retainable.
    let read_ws = permission_request(json!({
        "requested": { "paths": [{ "path": "src/lib.rs", "access": "ro" }] },
        "for_action": { "command": "cat src/lib.rs", "cwd": "." }
    }));
    assert!(
        factory
            .request_capabilities_are_satisfied(&read_ws)
            .expect("ro workspace read query")
    );
    factory
        .validate_request(&read_ws)
        .expect("ro workspace read should validate");

    let write_outside = permission_request(json!({
        "requested": {
            "paths": [{ "path": outside.to_str().expect("utf-8 outside"), "access": "rw" }]
        },
        "for_action": { "command": "touch out.txt", "cwd": "." }
    }));
    factory
        .validate_request(&write_outside)
        .expect("external sibling rw request should remain reviewable");
    let _ = factory.runner_for_decision(&write_outside, ApprovalScope::Session);
    assert!(
        factory
            .request_capabilities_are_satisfied(&write_outside)
            .expect("retained external sibling rw grant")
    );

    // Capability inference must not infer rw grants on an existing workspace
    // ancestor or widen a missing sibling path to the workspace's parent.
    let ancestor_refs = [merry_runtime::ShellPathReference {
        path: root.clone(),
        access: PathAccess::ReadWrite,
    }];
    assert!(
        factory
            .backend()
            .missing_external_path_capabilities(&ancestor_refs)
            .expect("infer existing ancestor rw")
            .is_empty(),
        "existing workspace ancestor rw reference must not be inferred for review"
    );
    #[cfg(target_os = "linux")]
    {
        let missing_sibling_refs = [merry_runtime::ShellPathReference {
            path: root.join("missing-sibling/file.txt"),
            access: PathAccess::ReadWrite,
        }];
        assert!(
            factory
                .backend()
                .missing_external_path_capabilities(&missing_sibling_refs)
                .expect("infer missing sibling rw")
                .is_empty(),
            "missing sibling path must not widen Landlock parent suggestion to read-only workspace ancestor"
        );
    }
}
