use crate::process_runner::TokioProcessRunner;
#[cfg(unix)]
use merry_core::ToolCallId;
#[cfg(unix)]
use merry_runtime::{
    BackgroundReadQuery, BackgroundReadRange, BackgroundReadStream, ProcessOutputSink,
    ProcessRunnerError,
};
use merry_runtime::{
    ProcessActionIntent, ProcessEnvPolicy, ProcessExitStatus, ProcessRunner, ProcessRunnerContext,
};
use std::ffi::OsString;
#[cfg(unix)]
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
pub(crate) fn immediate_tail_query(max_bytes: usize) -> BackgroundReadQuery {
    BackgroundReadQuery {
        stream: BackgroundReadStream::Both,
        range: BackgroundReadRange::Tail,
        max_bytes,
        wait_timeout: Duration::ZERO,
        wait_for_exit: false,
        coalesce_window: Duration::ZERO,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn tokio_process_runner_inherits_current_process_environment() {
    let Ok(path) = std::env::var("PATH") else {
        return;
    };
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    let intent = ProcessActionIntent::new(
        vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "printf '%s\n%s' \"${PATH-}\" \"${HOME-}\"".to_owned(),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        64 * 1024,
        1024,
    )
    .expect("process intent should be valid");

    let output = TokioProcessRunner::new()
        .run(intent, ProcessRunnerContext::new(CancellationToken::new()))
        .await
        .expect("process should run");

    assert_eq!(output.status(), ProcessExitStatus::Exited(0));
    assert_eq!(output.stdout_text(), format!("{path}\n{home}"));
}

#[cfg(unix)]
#[tokio::test]
async fn tokio_process_runner_applies_validated_environment_overrides() {
    let intent = ProcessActionIntent::new(
        vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "printf '%s' \"${MERRY_TEST_MODE-}\"".to_owned(),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        64 * 1024,
        1024,
    )
    .expect("process intent should be valid");

    let output = TokioProcessRunner::new()
        .with_environment_overrides([(OsString::from("MERRY_TEST_MODE"), OsString::from("host"))])
        .expect("environment override should validate")
        .run(intent, ProcessRunnerContext::new(CancellationToken::new()))
        .await
        .expect("process should run");

    assert_eq!(output.status(), ProcessExitStatus::Exited(0));
    assert_eq!(output.stdout_text(), "host");
}

#[cfg(windows)]
#[tokio::test]
async fn tokio_process_runner_executes_powershell_and_applies_env_overrides() {
    let intent = ProcessActionIntent::new(
        vec![
            "powershell.exe".to_owned(),
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-Command".to_owned(),
            "Write-Output \"$env:MERRY_TEST_MODE|你好\"".to_owned(),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        64 * 1024,
        1024,
    )
    .expect("process intent should be valid");

    let output = TokioProcessRunner::new()
        .with_environment_overrides([(OsString::from("MERRY_TEST_MODE"), OsString::from("host"))])
        .expect("environment override should validate")
        .run(intent, ProcessRunnerContext::new(CancellationToken::new()))
        .await
        .expect("Windows PowerShell process should run");

    assert_eq!(output.status(), ProcessExitStatus::Exited(0));
    assert_eq!(output.stdout_text().trim(), "host|你好");
}

#[cfg(unix)]
#[tokio::test]
async fn tokio_process_runner_preserves_non_utf8_output() {
    let intent = ProcessActionIntent::new(
        vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "printf '\\377\\000'; printf '\\376\\001' >&2".to_owned(),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        1024,
        1024,
    )
    .expect("process intent should be valid");

    let output = TokioProcessRunner::new()
        .run(intent, ProcessRunnerContext::new(CancellationToken::new()))
        .await
        .expect("binary process output must not fail the runner");

    assert_eq!(output.status(), ProcessExitStatus::Exited(0));
    assert_eq!(output.stdout_data(), &[0xff, 0]);
    assert_eq!(output.stderr_data(), &[0xfe, 1]);
    assert!(!output.stdout_is_utf8());
    assert!(!output.stderr_is_utf8());
    assert!(output.stdout_text().contains('\u{fffd}'));
    assert!(output.stderr_text().contains('\u{fffd}'));
}

#[cfg(unix)]
pub(super) fn background_intent(argv: Vec<String>) -> ProcessActionIntent {
    ProcessActionIntent::new(argv, None, ProcessEnvPolicy::empty(), None, 1024, 1024)
        .expect("process intent should be valid")
        .with_background(true)
}

#[cfg(unix)]
pub(super) fn process_alive(pid: u32) -> bool {
    rustix::process::Pid::from_raw(pid as rustix::process::RawPid)
        .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

#[cfg(unix)]
pub(super) async fn wait_until_dead(pid: u32) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if !process_alive(pid) {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("process {pid} was still alive");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[cfg(unix)]
fn foreground_sh_intent(script: impl Into<String>) -> ProcessActionIntent {
    ProcessActionIntent::new(
        vec!["/bin/sh".to_owned(), "-c".to_owned(), script.into()],
        None,
        ProcessEnvPolicy::empty(),
        None,
        64 * 1024,
        4096,
    )
    .expect("process intent should be valid")
}

#[cfg(unix)]
fn read_pids(path: &std::path::Path) -> Vec<u32> {
    std::fs::read_to_string(path)
        .expect("pid file")
        .split_whitespace()
        .map(|s| s.parse::<u32>().expect("pid"))
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn background_command_returns_while_the_process_stays_alive() {
    let runner = TokioProcessRunner::new();
    let started = std::time::Instant::now();
    let output = runner
        .run(
            background_intent(vec![crate::tests::unix_bin("sleep"), "30".to_owned()]),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("background sleep should be retained");

    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(output.status(), ProcessExitStatus::Running);
    assert!(output.ok());
    let pid = output.running_pid().expect("retained process has a pid");
    assert!(process_alive(pid));
    let id = output
        .background_process_id()
        .expect("retained process has an id");
    assert_eq!(id.as_str(), "bg-1");
    assert_eq!(output.wait_timed_out_secs(), None);
    drop(runner);
    wait_until_dead(pid).await;
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_command_wait_timeout_retains_running_process_without_killing_it() {
    let runner = TokioProcessRunner::new();
    let intent = ProcessActionIntent::new(
        vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "echo started; sleep 30".to_owned(),
        ],
        None,
        ProcessEnvPolicy::empty(),
        None,
        4096,
        4096,
    )
    .expect("valid intent")
    .with_timeout_secs(Some(1))
    .expect("valid timeout_secs");

    let started = std::time::Instant::now();
    let output = runner
        .run(intent, ProcessRunnerContext::new(CancellationToken::new()))
        .await
        .expect("timed-out foreground process should be retained instead of killed");

    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(output.status(), ProcessExitStatus::Running);
    assert!(output.ok());
    assert_eq!(output.wait_timed_out_secs(), Some(1));
    assert!(output.stdout_text().contains("started"));
    let pid = output.running_pid().expect("retained process has a pid");
    assert!(
        process_alive(pid),
        "timed-out foreground command must stay alive for the LLM to inspect or stop"
    );
    let id = output
        .background_process_id()
        .expect("retained process has a background id")
        .clone();
    assert_eq!(id.as_str(), "proc-1");

    let control = runner.background_control().expect("background control");
    let read = control
        .read_window(&id, immediate_tail_query(4096), CancellationToken::new())
        .await
        .expect("read retained output");
    assert!(read.stdout.text.contains("started"));
    assert_eq!(read.summary.display_name(), Some("echo started"));
    let stopped = control.stop(&id).expect("stop retained process");
    assert!(stopped.changed());
    wait_until_dead(pid).await;
}

#[cfg(unix)]
#[tokio::test]
async fn background_command_that_exits_immediately_is_not_retained() {
    let started = std::time::Instant::now();
    let output = TokioProcessRunner::new()
        .run(
            background_intent(vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "echo hi".to_owned(),
            ]),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("fast background command should finish");

    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(output.status(), ProcessExitStatus::Exited(0));
    assert_eq!(output.stdout_text(), "hi\n");
    assert!(output.running_pid().is_none());
    assert!(output.background_process_id().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_the_runner_kills_background_children() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("child.pid");
    let script = format!("sleep 300 & echo $! > '{}'; wait", pidfile.display());
    let runner = TokioProcessRunner::new();
    let output = runner
        .run(
            background_intent(vec!["/bin/sh".to_owned(), "-c".to_owned(), script]),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("background shell should be retained");
    let shell_pid = output.running_pid().expect("shell pid");
    let child_pid = std::fs::read_to_string(&pidfile)
        .expect("grandchild pid file")
        .trim()
        .parse::<u32>()
        .expect("grandchild pid");
    assert!(process_alive(shell_pid));
    assert!(process_alive(child_pid));
    drop(runner);
    wait_until_dead(shell_pid).await;
    wait_until_dead(child_pid).await;
}

#[cfg(unix)]
#[tokio::test]
async fn stop_background_process_kills_the_retained_group() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("child.pid");
    let script = format!(
        "echo ready; sleep 300 & echo $! > '{}'; wait",
        pidfile.display()
    );
    let runner = TokioProcessRunner::new();
    let output = runner
        .run(
            background_intent(vec!["/bin/sh".to_owned(), "-c".to_owned(), script]),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("background shell should be retained");
    let id = output.background_process_id().expect("id").clone();
    let shell_pid = output.running_pid().expect("shell pid");
    let child_pid = std::fs::read_to_string(&pidfile)
        .expect("grandchild pid file")
        .trim()
        .parse::<u32>()
        .expect("grandchild pid");
    let control = runner.background_control().expect("background control");
    let read = control
        .read_window(&id, immediate_tail_query(4096), CancellationToken::new())
        .await
        .expect("read retained output");
    assert!(read.stdout.text.contains("ready"));
    let stopped = control.stop(&id).expect("stop");
    assert!(stopped.changed());
    assert_eq!(stopped.summary().id(), &id);
    wait_until_dead(shell_pid).await;
    wait_until_dead(child_pid).await;
    let again = control.stop(&id).expect("second stop");
    assert!(!again.changed());
    assert!(
        control
            .read_window(
                &merry_runtime::BackgroundProcessId::new("bg-9").expect("id"),
                immediate_tail_query(4096),
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_backgrounded_grandchild_returns_promptly_and_is_reaped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("child.pid");
    let script = format!("sleep 60 & echo $! > '{}'; echo done", pidfile.display());
    let intent = foreground_sh_intent(script)
        .with_timeout_secs(Some(5))
        .expect("valid timeout_secs");

    let started = std::time::Instant::now();
    let output = TokioProcessRunner::new()
        .run(intent, ProcessRunnerContext::new(CancellationToken::new()))
        .await
        .expect("foreground command with backgrounded grandchild should finish promptly");

    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(output.status(), ProcessExitStatus::Exited(0));
    assert_eq!(output.stdout_text(), "done\n");
    assert!(output.background_process_id().is_none());
    wait_until_dead(read_pids(&pidfile)[0]).await;
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_redirected_backgrounded_grandchild_is_reaped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("child.pid");
    let script = format!(
        "sleep 60 >/dev/null 2>&1 & echo $! > '{}'",
        pidfile.display()
    );

    let output = TokioProcessRunner::new()
        .run(
            foreground_sh_intent(script),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("foreground command with redirected grandchild should finish");

    assert_eq!(output.status(), ProcessExitStatus::Exited(0));
    wait_until_dead(read_pids(&pidfile)[0]).await;
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_buffered_stdout_flushes_completely_before_return() {
    let script = "s='0123456789abcdef'; s=\"$s$s$s$s\"; s=\"$s$s$s$s\"; s=\"$s$s$s$s\"; \
        i=0; while [ $i -lt 48 ]; do printf '%02d:%s\\n' \"$i\" \"$s\"; i=$((i + 1)); done";
    let chunk = "0123456789abcdef".repeat(64);
    let expected: String = (0..48).map(|i| format!("{i:02}:{chunk}\n")).collect();

    let output = TokioProcessRunner::new()
        .run(
            foreground_sh_intent(script),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("buffered foreground command should succeed");

    assert_eq!(output.status(), ProcessExitStatus::Exited(0));
    assert_eq!(output.stdout_text(), expected);
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_during_post_exit_drain_kills_group_and_returns_cancelled() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("pids");
    let script = format!(
        "sleep 60 & printf '%d %d\\n' \"$$\" \"$!\" > '{}'; echo ready",
        pidfile.display()
    );
    let cancel = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let sink = ProcessOutputSink::new(ToolCallId::new("call-cancel-drain").expect("call id"), tx);
    let runner = TokioProcessRunner::new();
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            runner
                .run(
                    foreground_sh_intent(script),
                    ProcessRunnerContext::new(cancel).with_output_sink(sink),
                )
                .await
        }
    });

    let chunk = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for live output")
        .expect("live output channel closed");
    assert!(chunk.delta.contains("ready"));
    let [shell_pid, child_pid] = read_pids(&pidfile)[..] else {
        panic!("expected shell and grandchild pids");
    };
    // Waiting for `shell_pid` to vanish proves `child.wait()` already reaped
    // the shell, so cancellation lands strictly inside post-exit drain.
    wait_until_dead(shell_pid).await;
    assert!(process_alive(child_pid));

    cancel.cancel();
    let err = task
        .await
        .expect("runner task should not panic")
        .expect_err("post-exit cancellation should return Cancelled");
    assert!(matches!(err, ProcessRunnerError::Cancelled), "got {err:?}");
    wait_until_dead(child_pid).await;
}
