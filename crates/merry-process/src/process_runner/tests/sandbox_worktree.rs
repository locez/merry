use super::{fixture_root, permission_request, sandbox_execution::run_shell};
use crate::{
    LocalProcessBackend, ProcessBackend, ProcessBackendOptions, ProcessSessionRequest,
    WorkspaceProcessRunnerFactory,
};
use merry_core::host_paths::canonicalize_clean;
use merry_runtime::{PathAccess, PathAccessDecision, ProcessRunnerContext, ShellPathReference};
use serde_json::json;
use std::{ffi::OsString, fs, path::PathBuf, process::Command};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct LinkedWorktreeFixture {
    _root: TempDir,
    main_repo: PathBuf,
    common_dir: PathBuf,
    worktree: PathBuf,
}

fn git_isolated_options() -> ProcessBackendOptions {
    ProcessBackendOptions::new().with_environment_overrides([
        (
            OsString::from("GIT_CONFIG_GLOBAL"),
            OsString::from("/dev/null"),
        ),
        (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
    ])
}

fn create_linked_worktree_fixture() -> LinkedWorktreeFixture {
    let root = tempfile::tempdir_in(fixture_root()).expect("fixture root");
    let main_repo = root.path().join("main-repo");
    let worktree = root.path().join("linked-wt");
    fs::create_dir_all(&main_repo).expect("main repo");

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&main_repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git executes");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_git(&["init"]);
    fs::write(main_repo.join("tracked.txt"), "initial\n").expect("tracked");
    fs::write(main_repo.join("secret.txt"), "main-tree-secret\n").expect("secret");
    run_git(&["add", "tracked.txt"]);
    run_git(&[
        "-c",
        "user.name=MerryTest",
        "-c",
        "user.email=test@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-m",
        "initial commit",
    ]);
    run_git(&[
        "worktree",
        "add",
        "-b",
        "wt-branch",
        worktree.to_str().expect("utf-8"),
    ]);

    LinkedWorktreeFixture {
        _root: root,
        common_dir: canonicalize_clean(&main_repo.join(".git")).expect("canonical common_dir"),
        main_repo,
        worktree,
    }
}

#[tokio::test]
async fn sandboxed_linked_worktree_supports_git_while_isolating_main_tree_and_ro_child() {
    if crate::probe_workspace_sandbox().is_err() {
        return;
    }

    let fixture = create_linked_worktree_fixture();
    let backend = LocalProcessBackend::sandboxed(&fixture.worktree, git_isolated_options())
        .expect("sandboxed backend");
    let session = backend.new_session();
    let runner = session.runner();
    let ctx = ProcessRunnerContext::new(CancellationToken::new());

    // 1. Writable session runs local Git workflows without extra grants.
    let status = run_shell(runner.as_ref(), "git status --short --branch", &ctx).await;
    assert!(
        status.ok() && status.stdout_text().contains("wt-branch"),
        "{}",
        status.stderr_text()
    );

    fs::write(fixture.worktree.join("tracked.txt"), "updated-in-wt\n").expect("modify");
    let diff = run_shell(runner.as_ref(), "git diff", &ctx).await;
    assert!(
        diff.ok() && diff.stdout_text().contains("updated-in-wt"),
        "{}",
        diff.stderr_text()
    );

    let commit = run_shell(
        runner.as_ref(),
        "git add tracked.txt && git -c user.name=MerryTest -c user.email=test@example.com -c commit.gpgsign=false commit -m 'wt commit' && git log --oneline -n 2",
        &ctx,
    )
    .await;
    assert!(
        commit.ok() && commit.stdout_text().contains("wt commit"),
        "{}",
        commit.stderr_text()
    );

    // Main repository working tree files stay isolated (read and write denied).
    let read_main = run_shell(
        runner.as_ref(),
        &format!("cat '{}'", fixture.main_repo.join("secret.txt").display()),
        &ctx,
    )
    .await;
    assert!(!read_main.ok() && !read_main.stdout_text().contains("main-tree-secret"));
    let main_escape = fixture.main_repo.join("escaped.txt");
    let write_main = run_shell(
        runner.as_ref(),
        &format!("printf escaped > '{}'", main_escape.display()),
        &ctx,
    )
    .await;
    assert!(!write_main.ok() && !main_escape.exists());

    // WorkspaceAccessPolicy and explicit shell preflight are not widened for external `.git`.
    let hook_path = fixture.common_dir.join("hooks/pre-commit");
    let policy = session.workspace_access_policy(&fixture.worktree, true);
    assert_eq!(
        policy
            .evaluate_path(&hook_path, PathAccess::ReadWrite, None, &[])
            .decision,
        PathAccessDecision::RequireReview
    );
    let inferred = WorkspaceProcessRunnerFactory::new_at_workspace_root(&fixture.worktree)
        .missing_external_path_capabilities(&[ShellPathReference {
            path: hook_path,
            access: PathAccess::ReadWrite,
        }])
        .expect("preflight");
    assert!(
        inferred
            .iter()
            .any(|cap| cap.access() == PathAccess::ReadWrite),
        "explicit shell write to external .git must still require review: {inferred:?}"
    );

    // 2. Permissioned factory keeps linked worktree Git working.
    let perm_runner = session
        .permissioned_factory()
        .runner_for(&permission_request(json!({
            "requested": { "network": true },
            "for_action": { "command": "git status --short --branch", "cwd": null }
        })));
    let perm_status = run_shell(perm_runner.as_ref(), "git status --short --branch", &ctx).await;
    assert!(
        perm_status.ok() && perm_status.stdout_text().contains("wt-branch"),
        "{}",
        perm_status.stderr_text()
    );

    // 3. Read-only child session allows Git inspection and blocks writes.
    fs::write(fixture.worktree.join("tracked.txt"), "dirty-for-ro\n").expect("dirty");
    let ro_child = backend
        .new_session_with(ProcessSessionRequest::new().read_only_workspace())
        .expect("ro child session");
    let ro_runner = ro_child.runner();
    for cmd in [
        "git status --short --branch",
        "git diff",
        "git log --oneline -n 1",
    ] {
        let out = run_shell(ro_runner.as_ref(), cmd, &ctx).await;
        assert!(out.ok(), "`{cmd}` failed: {}", out.stderr_text());
    }
    assert!(
        !run_shell(ro_runner.as_ref(), "git add tracked.txt", &ctx)
            .await
            .ok()
    );

    let common_escape = fixture.common_dir.join("escaped-ro");
    assert!(
        !run_shell(
            ro_runner.as_ref(),
            &format!("touch '{}'", common_escape.display()),
            &ctx,
        )
        .await
        .ok()
    );
    assert!(!common_escape.exists());
}

#[tokio::test]
async fn vanished_common_dir_does_not_break_unrelated_sandboxed_commands() {
    if crate::probe_workspace_sandbox().is_err() {
        return;
    }

    let fixture = create_linked_worktree_fixture();
    let backend = LocalProcessBackend::sandboxed(&fixture.worktree, git_isolated_options())
        .expect("sandboxed backend");
    let runner = backend.new_session().runner();
    let ctx = ProcessRunnerContext::new(CancellationToken::new());

    fs::remove_dir_all(&fixture.common_dir).expect("delete common_dir");
    let out = run_shell(runner.as_ref(), "printf ok", &ctx).await;
    assert!(
        out.ok() && out.stdout_text() == "ok",
        "{}",
        out.stderr_text()
    );
}
