use super::{
    execution::{background_intent, process_alive, wait_until_dead},
    permission_request, request_process_intent,
};
use crate::process_runner::{
    WorkspaceProcessEnvironment, WorkspaceProcessRunner, WorkspaceProcessRunnerFactory,
};
use merry_runtime::{
    PathAccess, PathAccessRule, PathAccessRuleSource, PermissionedProcessRunnerFactory,
    ProcessActionIntent, ProcessEnvPolicy, ProcessExitStatus, ProcessRunner, ProcessRunnerContext,
    ProcessRunnerOutput,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn permissioned_factory_runner_for_invalid_request_fails_closed() {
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

    let runner = factory.runner_for(&request);
    let error = runner
        .run(
            request_process_intent(&request).clone(),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect_err("invalid path request must not reach the process backend");
    assert!(
        error
            .to_string()
            .contains("denied by configured path policy")
    );
}

#[tokio::test]
async fn background_process_outlives_the_permissioned_runner() {
    let workspace = tempfile::tempdir().expect("workspace");
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root(workspace.path());
    let request = permission_request(json!({
        "requested": { "network": true },
        "for_action": { "command": "sleep 30", "cwd": null }
    }));
    let runner = factory.runner_for(&request);
    let started = std::time::Instant::now();
    let output = runner
        .run(
            background_intent(vec![crate::tests::unix_bin("sleep"), "30".to_owned()]),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("sandboxed background sleep should be retained");

    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(output.status(), ProcessExitStatus::Running);
    let pid = output.running_pid().expect("sandboxed pid");
    assert!(process_alive(pid));
    drop(runner);
    assert!(
        process_alive(pid),
        "dropping the per-request runner must not kill a background process"
    );
    drop(factory);
    wait_until_dead(pid).await;
}

#[tokio::test]
async fn workspace_process_runner_reuses_tmp_and_writes_workspace() {
    let workspace = tempfile::tempdir().expect("workspace tempdir should be created");
    let marker = format!("merry-process-runner-{}", std::process::id());
    let runner = WorkspaceProcessRunner::new_at_workspace_root(workspace.path()).allow_network();

    let write_tmp = ProcessActionIntent::new(
        vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!("printf 'tmp-ok' > /tmp/{marker}"),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        1024,
        1024,
    )
    .expect("temporary write intent should be valid");
    let first = runner
        .run(
            write_tmp,
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("first workspace action should run");
    assert!(first.ok(), "first workspace action failed: {first:?}");

    let read_tmp = ProcessActionIntent::new(
        vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!("cat /tmp/{marker}"),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        1024,
        1024,
    )
    .expect("temporary read intent should be valid");
    let second = runner
        .run(
            read_tmp,
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("second workspace action should run");
    assert!(second.ok(), "second workspace action failed: {second:?}");
    assert_eq!(second.stdout_text(), "tmp-ok");

    let write_workspace = ProcessActionIntent::new(
        vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "printf 'workspace-ok' > workspace-write.txt".to_owned(),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        1024,
        1024,
    )
    .expect("workspace write intent should be valid");
    let third = runner
        .run(
            write_workspace,
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("workspace write action should run");
    assert!(third.ok(), "workspace write action failed: {third:?}");
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("workspace-write.txt"))
            .expect("workspace write should persist"),
        "workspace-ok"
    );

    let _ = std::fs::remove_file(Path::new("/tmp").join(marker));
}

#[tokio::test]
async fn workspace_git_init_and_local_config_need_no_extra_grant() {
    let workspace = tempfile::tempdir().expect("workspace tempdir should be created");
    let runner = WorkspaceProcessRunner::new_at_workspace_root(workspace.path()).allow_network();
    let init_intent = ProcessActionIntent::new(
        vec!["git".to_owned(), "init".to_owned(), ".".to_owned()],
        None,
        ProcessEnvPolicy::empty(),
        None,
        4096,
        4096,
    )
    .expect("git init intent should be valid");

    let initialized = runner
        .run(
            init_intent,
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("git init should return process output");
    assert!(initialized.ok(), "git init should succeed: {initialized:?}");
    assert!(workspace.path().join(".git").is_dir());

    let modify_intent = ProcessActionIntent::new(
        vec![
            "git".to_owned(),
            "config".to_owned(),
            "--local".to_owned(),
            "user.name".to_owned(),
            "Merry".to_owned(),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        4096,
        4096,
    )
    .expect("git config intent should be valid");
    let configured = runner
        .run(
            modify_intent,
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("git config should return process output");
    assert!(
        configured.ok(),
        "workspace git metadata should stay writable: {configured:?}"
    );
}

#[tokio::test]
async fn read_only_workspace_can_read_and_cannot_write() {
    let workspace =
        tempfile::tempdir_in(fixture_root()).expect("workspace outside baseline writes");
    std::fs::write(workspace.path().join("note.txt"), "hello").expect("note");
    let runner =
        WorkspaceProcessRunner::new_at_workspace_root(workspace.path()).read_only_workspace();
    let context = ProcessRunnerContext::new(CancellationToken::new());

    let read = run_shell(&runner, "cat note.txt", &context).await;
    assert!(read.ok(), "read should succeed: {}", read.stderr_text());
    assert_eq!(read.stdout_text(), "hello");

    let write = run_shell(&runner, "touch denied.txt", &context).await;
    assert!(
        !write.ok(),
        "a read-only workspace must reject writes: {}",
        write.stderr_text()
    );
    assert!(!workspace.path().join("denied.txt").exists());

    let temporary = run_shell(
        &runner,
        "touch /tmp/merry-readonly-workspace-marker",
        &context,
    )
    .await;
    assert!(
        temporary.ok(),
        "/tmp stays writable: {}",
        temporary.stderr_text()
    );
    let _ = std::fs::remove_file("/tmp/merry-readonly-workspace-marker");
}

#[tokio::test]
async fn sandboxed_git_status_reads_the_user_ignore_file() {
    let root = tempfile::tempdir_in(fixture_root()).expect("fixture root");
    let home = root.path().join("home");
    let workspace = root.path().join("repo");
    std::fs::create_dir_all(home.join(".config/git")).expect("git config dir");
    std::fs::write(home.join(".config/git/ignore"), "*.log\n").expect("ignore");
    std::fs::write(home.join(".git-credentials"), "secret\n").expect("credentials");
    std::fs::create_dir_all(&workspace).expect("repo");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&workspace)
        .env("HOME", &home)
        .status()
        .expect("git init");
    assert!(init.success(), "host git init failed");

    let environment = WorkspaceProcessEnvironment::new(crate::action_process_path(), &home, "/tmp")
        .expect("environment");
    let runner =
        WorkspaceProcessRunner::new_at_workspace_root(&workspace).with_environment(environment);
    let context = ProcessRunnerContext::new(CancellationToken::new());
    let status = run_shell(&runner, "git status --short --branch", &context).await;
    assert!(
        status.ok(),
        "git status should read the user ignore file: {}",
        status.stderr_text()
    );

    let secret = run_shell(&runner, "cat \"$HOME/.git-credentials\"", &context).await;
    assert!(
        !secret.ok(),
        "git credentials stay unreadable: {}",
        secret.stdout_text()
    );
    assert!(
        !matches!(secret.status(), ProcessExitStatus::Exited(126 | 127)),
        "cat must execute so the denial comes from sandbox confinement (status={:?}): {}",
        secret.status(),
        secret.stderr_text()
    );
}

#[tokio::test]
async fn sandboxed_command_can_read_and_write_only_the_memory_tree() {
    let root = tempfile::tempdir_in(fixture_root()).expect("fixture root");
    let workspace = root.path().join("workspace");
    let memory = root.path().join("data/merry/memory");
    let secret = root.path().join("data/merry/secret.txt");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(memory.join("topics")).expect("memory topics");
    std::fs::write(memory.join("topics/hello.md"), "# 你好\n").expect("note");
    std::fs::write(&secret, "secret\n").expect("secret");

    let runner = WorkspaceProcessRunner::new_at_workspace_root(&workspace)
        .read_only_workspace()
        .with_path_rules([PathAccessRule::new(
            memory.clone(),
            PathAccess::ReadWrite,
            PathAccessRuleSource::DurableMemory,
        )]);
    let context = ProcessRunnerContext::new(CancellationToken::new());
    let memory_display = memory.display();
    let listed = run_shell(
        &runner,
        &format!("ls '{memory_display}/topics' && cat '{memory_display}/topics/hello.md'"),
        &context,
    )
    .await;
    assert!(
        listed.ok(),
        "memory should be readable: {}",
        listed.stderr_text()
    );
    assert!(listed.stdout_text().contains("你好"));

    let write = run_shell(
        &runner,
        &format!("printf 'x\\n' > '{memory_display}/topics/written.md'"),
        &context,
    )
    .await;
    assert!(
        write.ok(),
        "memory should be writable: {}",
        write.stderr_text()
    );
    assert_eq!(
        std::fs::read_to_string(memory.join("topics/written.md")).expect("written note"),
        "x\n"
    );

    let workspace_write = run_shell(&runner, "touch denied.txt", &context).await;
    assert!(
        !workspace_write.ok(),
        "a read-only workspace stays read-only"
    );

    let denied = run_shell(&runner, &format!("cat '{}'", secret.display()), &context).await;
    assert!(!denied.ok(), "a sibling outside memory stays unreadable");
    assert!(!denied.stdout_text().contains("secret"));
}

#[tokio::test]
async fn read_only_workspace_blocks_writes_with_stale_session_workspace_grants() {
    let workspace_parent = tempfile::tempdir_in(fixture_root()).expect("workspace parent");
    let workspace = workspace_parent.path().join("workspace");
    let git_dir = workspace.join(".git");
    let outside = tempfile::tempdir_in(fixture_root()).expect("disjoint external dir");
    std::fs::create_dir_all(&git_dir).expect("git dir");
    std::fs::write(workspace.join("note.txt"), "readonly\n").expect("seed note");
    #[cfg(unix)]
    let outside_ws_link = {
        let link = outside.path().join("ws-note-link");
        std::os::unix::fs::symlink(workspace.join("note.txt"), &link)
            .expect("symlink from external writable dir into read-only workspace");
        link
    };

    let make_grant = |path: &Path| {
        merry_runtime::ProcessPathGrant::new(
            PathAccessRule::new(
                path,
                PathAccess::ReadWrite,
                PathAccessRuleSource::PermissionReview,
            ),
            merry_runtime::ProcessPathGrantConstraint::Ordinary,
        )
    };

    // Test both direct workspace/.git stale grants and ancestor stale grants separately
    // so session grant normalization does not collapse one into the other.
    let scenarios: [(&str, Vec<&Path>); 2] = [
        (
            "direct workspace/.git grants",
            vec![workspace.as_path(), git_dir.as_path(), outside.path()],
        ),
        (
            "workspace ancestor grant",
            vec![workspace_parent.path(), outside.path()],
        ),
    ];

    let context = ProcessRunnerContext::new(CancellationToken::new());
    for (label, grants) in scenarios {
        let session = merry_runtime::ProcessSessionPermissions::new();
        session
            .retain_path_grants(grants.into_iter().map(make_grant).collect())
            .expect("retain stale session grants");

        let runner = WorkspaceProcessRunner::new_at_workspace_root(&workspace)
            .read_only_workspace()
            .with_session_permissions(session);

        let ws_write = run_shell(&runner, "touch escaped.txt", &context).await;
        assert!(
            !ws_write.ok(),
            "{label}: stale session grants must not make a read-only workspace writable: {}",
            ws_write.stderr_text()
        );
        assert!(!workspace.join("escaped.txt").exists());

        let git_write = run_shell(&runner, "touch .git/escaped", &context).await;
        assert!(
            !git_write.ok(),
            "{label}: stale session grants must not make read-only workspace .git writable: {}",
            git_write.stderr_text()
        );
        assert!(!git_dir.join("escaped").exists());

        let outside_file = outside.path().join("ok.txt");
        let outside_write = run_shell(
            &runner,
            &format!("printf 'ok' > '{}'", outside_file.display()),
            &context,
        )
        .await;
        assert!(
            outside_write.ok(),
            "{label}: disjoint authorized external dir must stay writable: {}",
            outside_write.stderr_text()
        );
        assert_eq!(
            std::fs::read_to_string(&outside_file).expect("outside file"),
            "ok"
        );

        #[cfg(unix)]
        {
            let link_write = run_shell(
                &runner,
                &format!("printf 'escaped' > '{}'", outside_ws_link.display()),
                &context,
            )
            .await;
            assert!(
                !link_write.ok(),
                "{label}: symlink in writable external dir must not write read-only workspace: {}",
                link_write.stderr_text()
            );
            assert_eq!(
                std::fs::read_to_string(workspace.join("note.txt")).expect("note unchanged"),
                "readonly\n"
            );
        }

        let marker = format!("/tmp/merry-ro-stale-session-marker-{}", std::process::id());
        let tmp_write = run_shell(&runner, &format!("touch '{marker}'"), &context).await;
        assert!(
            tmp_write.ok(),
            "{label}: /tmp must stay writable: {}",
            tmp_write.stderr_text()
        );
        let _ = std::fs::remove_file(&marker);
    }
}

#[tokio::test]
async fn network_denied_sandbox_allows_granted_unix_sockets_and_blocks_inet_and_ungranted_sockets()
{
    let root = tempfile::tempdir_in(fixture_root()).expect("fixture root");
    let workspace = root.path().join("workspace");
    let granted_dir = root.path().join("granted");
    let denied_dir = root.path().join("denied");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&granted_dir).expect("granted");
    std::fs::create_dir_all(&denied_dir).expect("denied");

    let granted_sock = granted_dir.join("agent.sock");
    let denied_sock = denied_dir.join("secret.sock");
    let _granted_listener = std::os::unix::net::UnixListener::bind(&granted_sock)
        .expect("granted unix listener should bind");
    let _denied_listener = std::os::unix::net::UnixListener::bind(&denied_sock)
        .expect("denied unix listener should bind");

    let runner = WorkspaceProcessRunner::new_at_workspace_root(&workspace).with_path_rules([
        PathAccessRule::new(
            granted_sock.clone(),
            PathAccess::ReadWrite,
            PathAccessRuleSource::PermissionReview,
        ),
    ]);
    let context = ProcessRunnerContext::new(CancellationToken::new());
    let script = format!(
        r#"python3 -c '
import os, socket, sys

try:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    s.close()
    print("INET=ALLOWED")
except OSError:
    print("INET=DENIED")

local = os.path.join(sys.argv[1], "local.sock")
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(local)
srv.listen(1)
cli = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
cli.connect(local)
cli.close()
srv.close()
print("LOCAL_UNIX=ALLOWED")

cli = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
cli.connect(sys.argv[2])
cli.close()
print("GRANTED_UNIX=ALLOWED")

try:
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(os.path.join(os.path.dirname(sys.argv[3]), "ungranted-bind.sock"))
    srv.close()
    print("DENIED_BIND=ALLOWED")
except OSError:
    print("DENIED_BIND=DENIED")

try:
    cli = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    cli.connect(sys.argv[3])
    cli.close()
    print("DENIED_UNIX=ALLOWED")
except OSError:
    print("DENIED_UNIX=DENIED")
' '{}' '{}' '{}'"#,
        workspace.display(),
        granted_sock.display(),
        denied_sock.display(),
    );

    let output = run_shell(&runner, &script, &context).await;
    assert!(
        output.ok(),
        "unix socket sandbox probe failed: stderr={}",
        output.stderr_text()
    );
    let stdout = output.stdout_text();
    assert!(stdout.contains("INET=DENIED"), "{stdout}");
    assert!(stdout.contains("LOCAL_UNIX=ALLOWED"), "{stdout}");
    assert!(stdout.contains("GRANTED_UNIX=ALLOWED"), "{stdout}");
    assert!(stdout.contains("DENIED_BIND=DENIED"), "{stdout}");
    // macOS Seatbelt scopes `remote unix-socket` to granted writable paths and
    // blocks connecting to ungranted sockets; Linux Landlock AccessFs mediates
    // socket creation (`MakeSock`, checked via DENIED_BIND above) rather than
    // `connect()` on already-bound pathname sockets.
    #[cfg(target_os = "macos")]
    assert!(stdout.contains("DENIED_UNIX=DENIED"), "{stdout}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn permission_review_never_creates_placeholder_directory_and_deleted_grant_does_not_brick_session()
 {
    use crate::process_runner::ProcessSessionPermissions;

    let root = tempfile::tempdir_in(fixture_root()).expect("fixture root outside /tmp");
    let workspace = root.path().join("workspace");
    let outside_dir = root.path().join("outside");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&outside_dir).expect("outside dir");
    let nonexistent_file = outside_dir.join("merry-test.txt");
    let existing_file = outside_dir.join("existing.txt");
    let sibling_file = outside_dir.join("sibling.txt");
    std::fs::write(&existing_file, "before\n").expect("seed existing file");
    std::fs::write(&sibling_file, "untouched\n").expect("seed sibling file");

    let session_permissions = ProcessSessionPermissions::new();
    let ordinary_runner = WorkspaceProcessRunner::new_at_workspace_root(&workspace)
        .with_session_permissions(session_permissions.clone());
    let factory = WorkspaceProcessRunnerFactory::new_at_workspace_root(&workspace)
        .with_session_permissions(session_permissions);
    let context = ProcessRunnerContext::new(CancellationToken::new());

    // 1. Non-existent PermissionReview file path must fail fast during
    //    `validate_request` (before prompting the user), must NEVER be turned
    //    into a stray placeholder directory on disk, and must suggest the safe
    //    existing parent directory.
    let nonexistent_request = permission_request(json!({
        "requested": { "paths": [{ "path": nonexistent_file, "access": "rw" }] },
        "for_action": { "command": format!("printf 'hello' > '{}'", nonexistent_file.display()), "cwd": null }
    }));
    let preflight_err = factory
        .validate_request(&nonexistent_request)
        .expect_err("non-existent Landlock path must fail fast before approval review");
    assert!(
        preflight_err.to_string().contains("non-existent path")
            && preflight_err
                .to_string()
                .contains(&outside_dir.display().to_string()),
        "expected actionable pre-review Landlock error with parent hint, got: {preflight_err}"
    );
    let err = factory
        .runner_for(&nonexistent_request)
        .run(
            request_process_intent(&nonexistent_request).clone(),
            context.clone(),
        )
        .await
        .expect_err("non-existent Landlock PermissionReview path must fail cleanly");
    assert!(
        err.to_string().contains("non-existent path"),
        "expected actionable Landlock error, got: {err}"
    );
    assert!(
        !nonexistent_file.exists(),
        "sandbox setup must never create a placeholder directory at `{}`",
        nonexistent_file.display()
    );

    // 2. Existing PermissionReview file path grants write access to that exact
    //    file inode without exposing sibling files, and is retained in session
    //    when explicitly approved with ApprovalScope::Session.
    let existing_request = permission_request(json!({
        "requested": { "paths": [{ "path": existing_file, "access": "rw" }] },
        "for_action": { "command": format!("printf 'after\\n' > '{}'", existing_file.display()), "cwd": null }
    }));
    let write_existing = factory
        .runner_for_decision(&existing_request, merry_core::ApprovalScope::Session)
        .run(
            request_process_intent(&existing_request).clone(),
            context.clone(),
        )
        .await
        .expect("approved existing file write should run");
    assert_eq!(
        write_existing.status(),
        ProcessExitStatus::Exited(0),
        "stderr={}",
        write_existing.stderr_text()
    );
    assert_eq!(
        std::fs::read_to_string(&existing_file).expect("read updated file"),
        "after\n"
    );

    let touch_sibling = run_shell(
        &ordinary_runner,
        &format!("printf 'bad\\n' > '{}'", sibling_file.display()),
        &context,
    )
    .await;
    assert_ne!(touch_sibling.status(), ProcessExitStatus::Exited(0));
    assert_eq!(
        std::fs::read_to_string(&sibling_file).expect("sibling must stay untouched"),
        "untouched\n"
    );

    // 3. Deleting a previously approved file must NEVER brick subsequent
    //    unrelated commands in the same session, while explicitly re-requesting
    //    that deleted path still reports the actionable Landlock error.
    std::fs::remove_file(&existing_file).expect("delete previously approved file");
    let unrelated = run_shell(&ordinary_runner, "printf 'still-alive'", &context).await;
    assert_eq!(unrelated.status(), ProcessExitStatus::Exited(0));
    assert_eq!(unrelated.stdout_text(), "still-alive");

    let stale_err = factory
        .runner_for(&existing_request)
        .run(request_process_intent(&existing_request).clone(), context)
        .await
        .expect_err("explicitly re-requesting a deleted path must fail cleanly");
    assert!(
        stale_err.to_string().contains("non-existent path"),
        "{stale_err}"
    );
    assert!(!existing_file.exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_landlock_blocks_ungranted_elf_execution_cwd_escape_and_hides_policy_stdin() {
    use std::os::unix::fs::symlink;

    if crate::probe_workspace_sandbox().is_err() {
        return;
    }

    let root = tempfile::tempdir_in(fixture_root()).expect("fixture root");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&outside).expect("outside");
    std::fs::write(outside.join("secret.txt"), "top-secret\n").expect("secret");
    symlink(&outside, workspace.join("escape")).expect("symlink escape");

    let sh_source = std::fs::canonicalize("/bin/sh").expect("canonical /bin/sh");
    let outside_bin = outside.join("ungranted-sh");
    std::fs::copy(&sh_source, &outside_bin).expect("copy sh outside workspace");

    let runner = WorkspaceProcessRunner::new_at_workspace_root(&workspace);
    let context = ProcessRunnerContext::new(CancellationToken::new());

    // 1. Stdin policy pipe must be replaced with /dev/null before exec, so the
    //    sandboxed command never observes the serialized SandboxLaunch JSON.
    let stdin_check = run_shell(&runner, "cat", &context).await;
    assert_eq!(stdin_check.status(), ProcessExitStatus::Exited(0));
    assert!(
        stdin_check.stdout_text().is_empty(),
        "sandboxed command stdin must be /dev/null, got: {}",
        stdin_check.stdout_text()
    );

    // 2. Executing an ELF binary outside allowed directories must be denied by
    //    Landlock (proving `/` no longer carries `AccessFs::Execute`).
    let exec_outside = run_shell(
        &runner,
        &format!("'{}' -c 'echo escaped'", outside_bin.display()),
        &context,
    )
    .await;
    assert_ne!(
        exec_outside.status(),
        ProcessExitStatus::Exited(0),
        "ungranted ELF binary must not be executable: stdout={:?} stderr={:?}",
        exec_outside.stdout_text(),
        exec_outside.stderr_text()
    );
    assert!(!exec_outside.stdout_text().contains("escaped"));

    // 3. A symlink inside the workspace used as `cwd` must be rejected before
    //    launch instead of granting its target directory outside the workspace.
    let escape_intent = ProcessActionIntent::new(
        vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "cat secret.txt".to_owned(),
        ],
        Some("escape".to_owned()),
        ProcessEnvPolicy::empty(),
        None,
        4096,
        4096,
    )
    .expect("escape intent");
    let escape_error = runner
        .run(escape_intent, context)
        .await
        .expect_err("cwd symlink escape must fail closed");
    assert!(
        escape_error
            .to_string()
            .contains("resolves outside the workspace root"),
        "{escape_error}"
    );
}

pub(super) async fn run_shell(
    runner: &dyn ProcessRunner,
    command: &str,
    context: &ProcessRunnerContext,
) -> ProcessRunnerOutput {
    let intent = ProcessActionIntent::new(
        vec!["/bin/sh".to_owned(), "-c".to_owned(), command.to_owned()],
        None,
        ProcessEnvPolicy::empty(),
        None,
        8192,
        8192,
    )
    .expect("shell intent");
    runner
        .run(intent, context.clone())
        .await
        .expect("sandboxed command should return output")
}

pub(crate) fn fixture_root() -> PathBuf {
    for candidate in [
        std::env::var_os("XDG_RUNTIME_DIR"),
        std::env::var_os("HOME"),
    ] {
        let Some(value) = candidate else {
            continue;
        };
        let path = PathBuf::from(value);
        let baseline = [
            "/tmp",
            "/private/tmp",
            "/var/tmp",
            "/private/var/tmp",
            "/var/folders",
            "/private/var/folders",
            "/dev",
            "/dev/shm",
            "/dev/pts",
        ]
        .iter()
        .any(|root| path == Path::new(root) || path.starts_with(root));
        if path.is_dir() && !baseline {
            return path;
        }
    }
    panic!("need a directory outside /tmp, /var/tmp, and /dev");
}
