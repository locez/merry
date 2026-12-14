use super::{
    LaunchMode,
    api_tests::{VirtualScreenCapture, final_text_step},
    config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
    run_with_config,
    terminal::TerminalSession,
    virtual_terminal::{VirtualTerminalConfig, VirtualTerminalHandle},
};
use crate::{
    cli_error::CliError,
    coding::PermissionMode,
    testing::{ScriptedProvider, model_name, workspace_tool_call},
    workspace_trust::{self, TrustWorkspace},
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::task::JoinHandle;

const IDLE_OSC: &str = "\x1b]7501;state=idle:app=merry\x1b\\";
const DONE_OSC: &str = "\x1b]7501;state=done:app=merry\x1b\\";
const BLOCKED_PERMISSION_PREFIX: &str = "\x1b]7501;state=blocked:kind=permission:app=merry";
const TRUST_DIALOG_TITLE: &str = "Trust this directory?";

struct VirtualTuiRun {
    capture: VirtualScreenCapture,
    handle: VirtualTerminalHandle,
    task: JoinHandle<Result<(), CliError>>,
}

impl VirtualTuiRun {
    fn spawn(config: TuiConfig) -> Self {
        let capture = VirtualScreenCapture::default();
        let (mut terminal, handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(100, 30), capture.sink())
                .expect("enter virtual terminal");
        let task = tokio::spawn(async move {
            let result = run_with_config(&mut terminal, config).await;
            drop(terminal);
            result
        });
        Self {
            capture,
            handle,
            task,
        }
    }

    async fn finish(self) -> Result<(), CliError> {
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .expect("TUI exit must not hang")
            .expect("TUI task join")
    }

    async fn shutdown(self) -> String {
        self.handle.shutdown();
        let capture = self.capture.clone();
        self.finish().await.expect("TUI clean exit");
        capture.snapshot()
    }
}

fn write_probe_provider(file_name: &str, done_marker: &str) -> ScriptedProvider {
    let patch =
        format!("*** Begin Patch\n*** Add File: {file_name}\n+probe-content\n*** End Patch\n");
    ScriptedProvider::new(vec![
        vec![Ok(workspace_tool_call(
            "call-patch-probe",
            "apply_patch",
            [("patch", serde_json::json!(patch))],
        )
        .expect("apply_patch tool call"))],
        final_text_step(done_marker),
    ])
}

fn build_config(
    workspace_root: &Path,
    state_dir: &Path,
    provider: ScriptedProvider,
    initial_writable: bool,
    skip_workspace_trust: bool,
) -> TuiConfig {
    TuiConfig::new(
        workspace_root,
        state_dir,
        TuiProviderConfig::from_provider(Arc::new(provider), model_name()),
    )
    .with_launch_mode(LaunchMode::New)
    .with_permission_mode(PermissionMode::AlwaysApprove)
    .with_process(TuiProcessConfig::disabled())
    .with_workspace_writable(initial_writable)
    .with_skip_workspace_trust(skip_workspace_trust)
    .without_durable_memory()
}

async fn run_write_probe(run: &VirtualTuiRun, done_marker: &str) {
    run.handle
        .send_input(b"write probe\r".to_vec())
        .expect("send write probe");
    run.capture.wait_until_contains(DONE_OSC).await;
    run.capture.wait_until_contains(done_marker).await;
}

#[tokio::test]
async fn remembered_read_write_persists_across_git_subdirectories_without_reprompting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo_root = temp.path().join("repo");
    let sub_a = repo_root.join("sub-a");
    let sub_b = repo_root.join("sub-b");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(repo_root.join(".git")).expect("git dir");
    std::fs::create_dir_all(&sub_a).expect("sub-a");
    std::fs::create_dir_all(&sub_b).expect("sub-b");

    // 1. First launch inside a Git subdirectory prompts with repo-root scope.
    let first = VirtualTuiRun::spawn(build_config(
        &sub_a,
        &state_dir,
        write_probe_provider("probe-a.txt", "first-rw-done"),
        false,
        false,
    ));
    first
        .capture
        .wait_until_contains(BLOCKED_PERMISSION_PREFIX)
        .await;
    first.capture.wait_until_contains(TRUST_DIALOG_TITLE).await;
    first
        .capture
        .wait_until_contains("Git repository root. This choice covers the whole repository.")
        .await;

    // Initial selection is Read-only (row 1); toggle Don't ask again (row 2), then select Read-write (row 0).
    first
        .handle
        .send_input(b"\x1b[B \x1b[A\x1b[A\r".to_vec())
        .expect("confirm read-write + remember");
    first.capture.wait_until_contains(IDLE_OSC).await;
    run_write_probe(&first, "first-rw-done").await;
    first.shutdown().await;

    assert!(
        sub_a.join("probe-a.txt").is_file(),
        "read-write trust choice must enable writes inside the host-supplied subdirectory"
    );
    assert!(
        !repo_root.join("probe-a.txt").exists(),
        "run_with_config must not silently rewrite config.workspace_root() to the Git root"
    );

    let trust_file = state_dir.join("workspace-trust.json");
    assert!(trust_file.is_file(), "trust file must be persisted");
    let (stored_root, stored_choice) =
        workspace_trust::lookup_stored_trust_async(sub_b.clone(), state_dir.clone())
            .await
            .expect("lookup stored trust");
    assert_eq!(
        stored_root,
        repo_root.canonicalize().expect("canonical repo root")
    );
    assert_eq!(stored_choice, Some(TrustWorkspace::Yes));

    // 2. Second launch in a sibling Git subdirectory reuses the stored rw decision with no dialog.
    let second = VirtualTuiRun::spawn(build_config(
        &sub_b,
        &state_dir,
        write_probe_provider("probe-b.txt", "second-rw-done"),
        false,
        false,
    ));
    second.capture.wait_until_contains(IDLE_OSC).await;
    run_write_probe(&second, "second-rw-done").await;
    let second_output = second.shutdown().await;

    assert!(
        !second_output.contains(TRUST_DIALOG_TITLE),
        "remembered trust must skip trust dialog on subsequent launch"
    );
    assert!(
        !second_output.contains(BLOCKED_PERMISSION_PREFIX),
        "remembered trust must not emit blocked permission status"
    );
    assert!(
        sub_b.join("probe-b.txt").is_file(),
        "remembered read-write choice must override initial workspace_writable=false"
    );
}

#[tokio::test]
async fn remembered_read_only_persists_and_blocks_writes_on_relaunch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace).expect("workspace");

    // 1. First launch chooses Read-only + Don't ask again.
    let first = VirtualTuiRun::spawn(build_config(
        &workspace,
        &state_dir,
        write_probe_provider("ro-1.txt", "first-ro-done"),
        true,
        false,
    ));
    first.capture.wait_until_contains(TRUST_DIALOG_TITLE).await;
    first
        .capture
        .wait_until_contains("This directory is not inside a Git repository.")
        .await;
    // Toggle Don't ask again (row 2), return to Read-only (row 1), confirm.
    first
        .handle
        .send_input(b"\x1b[B \x1b[A\r".to_vec())
        .expect("confirm read-only + remember");
    first.capture.wait_until_contains(IDLE_OSC).await;
    run_write_probe(&first, "first-ro-done").await;
    first.shutdown().await;

    assert!(
        !workspace.join("ro-1.txt").exists(),
        "read-only choice must block workspace file writes"
    );
    let (_, stored_choice) =
        workspace_trust::lookup_stored_trust_async(workspace.clone(), state_dir.clone())
            .await
            .expect("lookup stored trust");
    assert_eq!(stored_choice, Some(TrustWorkspace::No));

    // 2. Second launch skips dialog and preserves read-only even when config starts writable=true.
    let second = VirtualTuiRun::spawn(build_config(
        &workspace,
        &state_dir,
        write_probe_provider("ro-2.txt", "second-ro-done"),
        true,
        false,
    ));
    second.capture.wait_until_contains(IDLE_OSC).await;
    run_write_probe(&second, "second-ro-done").await;
    let second_output = second.shutdown().await;

    assert!(!second_output.contains(TRUST_DIALOG_TITLE));
    assert!(!second_output.contains(BLOCKED_PERMISSION_PREFIX));
    assert!(
        !workspace.join("ro-2.txt").exists(),
        "remembered read-only choice must override initial workspace_writable=true"
    );
}

#[tokio::test]
async fn unremembered_choice_and_escape_exit_do_not_persist_trust() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let trust_file = state_dir.join("workspace-trust.json");

    // 1. Pressing Esc exits cleanly without writing workspace-trust.json.
    let escaped = VirtualTuiRun::spawn(build_config(
        &workspace,
        &state_dir,
        ScriptedProvider::new(Vec::new()),
        false,
        false,
    ));
    escaped
        .capture
        .wait_until_contains(TRUST_DIALOG_TITLE)
        .await;
    escaped
        .handle
        .send_input(b"\x1b".to_vec())
        .expect("send Esc");
    escaped.finish().await.expect("Esc exit must return Ok(())");
    assert!(
        !trust_file.exists(),
        "Esc exit must not create workspace-trust.json"
    );

    // 2. Confirming Read-write without toggling Don't ask again applies for this launch only.
    let once = VirtualTuiRun::spawn(build_config(
        &workspace,
        &state_dir,
        write_probe_provider("once.txt", "once-rw-done"),
        false,
        false,
    ));
    once.capture.wait_until_contains(TRUST_DIALOG_TITLE).await;
    once.handle
        .send_input(b"\x1b[A\r".to_vec())
        .expect("confirm read-write once");
    once.capture.wait_until_contains(IDLE_OSC).await;
    run_write_probe(&once, "once-rw-done").await;
    once.shutdown().await;

    assert!(workspace.join("once.txt").is_file());
    assert!(
        !trust_file.exists(),
        "unremembered trust choice must not create workspace-trust.json"
    );

    // 3. Next launch still prompts because no decision was saved.
    let reprompt = VirtualTuiRun::spawn(build_config(
        &workspace,
        &state_dir,
        ScriptedProvider::new(Vec::new()),
        false,
        false,
    ));
    reprompt
        .capture
        .wait_until_contains(TRUST_DIALOG_TITLE)
        .await;
    reprompt
        .handle
        .send_input(b"\x1b".to_vec())
        .expect("send Esc");
    reprompt
        .finish()
        .await
        .expect("reprompt Esc exit must return Ok(())");
    assert!(!trust_file.exists());
}

#[tokio::test]
async fn corrupt_trust_file_returns_error_without_overwriting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let trust_file = state_dir.join("workspace-trust.json");
    let corrupt_contents = "{not valid json";
    std::fs::write(&trust_file, corrupt_contents).expect("seed corrupt trust file");

    let run = VirtualTuiRun::spawn(build_config(
        &workspace,
        &state_dir,
        ScriptedProvider::new(Vec::new()),
        false,
        false,
    ));
    let capture = run.capture.clone();
    let error = run
        .finish()
        .await
        .expect_err("corrupt workspace-trust.json must fail startup");
    assert!(
        error.to_string().contains("workspace trust file"),
        "expected trust-file parse error, got: {error}"
    );
    assert_eq!(
        std::fs::read_to_string(&trust_file).expect("read corrupt trust file"),
        corrupt_contents,
        "corrupt workspace-trust.json must not be overwritten"
    );
    let output = capture.snapshot();
    assert!(!output.contains(TRUST_DIALOG_TITLE));
    assert!(!output.contains(BLOCKED_PERMISSION_PREFIX));
}

#[tokio::test]
async fn skip_workspace_trust_bypasses_reading_writing_and_dialog() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let trust_file = state_dir.join("workspace-trust.json");
    let sentinel = "{must-not-be-read-or-overwritten";
    std::fs::write(&trust_file, sentinel).expect("seed sentinel trust file");

    let run = VirtualTuiRun::spawn(build_config(
        &workspace,
        &state_dir,
        write_probe_provider("skipped.txt", "skip-trust-done"),
        true,
        true,
    ));
    run.capture.wait_until_contains(IDLE_OSC).await;
    run_write_probe(&run, "skip-trust-done").await;
    let output = run.shutdown().await;

    assert!(!output.contains(TRUST_DIALOG_TITLE));
    assert!(!output.contains(BLOCKED_PERMISSION_PREFIX));
    assert!(workspace.join("skipped.txt").is_file());
    assert_eq!(
        std::fs::read_to_string(&trust_file).expect("read sentinel"),
        sentinel,
        "skip_workspace_trust=true must neither fail on nor overwrite workspace-trust.json"
    );
}
