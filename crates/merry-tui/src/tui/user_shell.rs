//! Unsandboxed local user-shell (`!`) execution, bounded output capture, and model formatting.

use crate::tui::config::TuiProcessConfig;
use merry::events::ToolCallId;
use merry::process::{
    LocalProcessBackend, ProcessActionIntent, ProcessBackend, ProcessBackendError,
    ProcessBackendOptions, ProcessEnvIsolation, ProcessEnvPolicy, ProcessExitStatus,
    ProcessOutputSink, ProcessRunnerContext, ProcessRunnerError, ProcessRunnerOutput,
    ProcessSession, process_output_head_tail_split,
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

const USER_SHELL_STREAM_LIMIT_BYTES: usize = 64 * 1024;
const USER_SHELL_TIMEOUT_SECS: u64 = 3600;
const MODEL_CONTEXT_BUDGET_BYTES: usize = 6 * 1024;
const SHORT_LABEL_MAX_CHARS: usize = 28;

/// Monotonic identifier for a single user-initiated `!` shell command within a TUI session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct UserShellId(pub(crate) u64);

/// Allocates the next unique [`UserShellId`].
pub(crate) fn next_user_shell_id() -> UserShellId {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    UserShellId(NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

/// Lifecycle state of a completed `!` command relative to the model conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserShellContextState {
    Staged,
    Local,
    Sent,
}

/// Distinguishes AI tool-call command output from locally captured `!` user shell output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommandOutputSource {
    RuntimeToolCall(ToolCallId),
    LocalCaptured(Arc<LocalShellCapture>),
}

/// Bounded in-memory capture of one completed user `!` shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalShellCapture {
    pub(crate) id: UserShellId,
    pub(crate) command: String,
    pub(crate) cwd: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) cancelled: bool,
    pub(crate) elapsed_ms: u64,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
    pub(crate) log_path: Option<PathBuf>,
}

impl LocalShellCapture {
    /// Compact human-readable status label (`exit 0`, `exit 101`, `cancelled`, `failed`).
    pub(crate) fn status_label(&self) -> String {
        if self.cancelled {
            "cancelled".to_owned()
        } else if let Some(code) = self.exit_code {
            format!("exit {code}")
        } else {
            "failed".to_owned()
        }
    }

    /// Formats bounded XML context capped to ~6 KiB head+tail for injection into a `UserMessage`.
    pub(crate) fn render_model_context(&self) -> String {
        let mut out = format!(
            "<user_shell_output command=\"{}\" cwd=\"{}\" status=\"{}\">\n",
            escape_xml_attr(&self.command),
            escape_xml_attr(&self.cwd),
            escape_xml_attr(&self.status_label()),
        );
        let (stdout_budget, stderr_budget) =
            split_stream_budgets(self.stdout.len(), self.stderr.len());
        let mut push_line = |section: &str| {
            let trimmed = section.trim_end_matches('\n');
            if !trimmed.is_empty() {
                out.push_str(trimmed);
                out.push('\n');
            }
        };
        if !self.stdout.is_empty() {
            push_line(&truncate_head_tail(
                &self.stdout,
                stdout_budget,
                self.stdout_truncated,
            ));
        }
        if !self.stderr.is_empty() {
            push_line("[stderr]");
            push_line(&truncate_head_tail(
                &self.stderr,
                stderr_budget,
                self.stderr_truncated,
            ));
        }
        if let Some(path) = &self.log_path {
            push_line(&format!("Full log: {}", path.display()));
        }
        out.push_str("</user_shell_output>");
        out
    }

    /// Concise inline composer chip label such as `"[! cargo test]"` (capped to 28 chars).
    pub(crate) fn short_label(&self) -> String {
        let normalized = self
            .command
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if normalized.is_empty() {
            return "[! shell]".to_owned();
        }
        const MAX_BODY_CHARS: usize = SHORT_LABEL_MAX_CHARS - 4;
        if normalized.chars().count() <= MAX_BODY_CHARS {
            format!("[! {normalized}]")
        } else {
            let prefix: String = normalized.chars().take(MAX_BODY_CHARS - 1).collect();
            format!("[! {prefix}…]")
        }
    }

    /// Combined stdout and stderr line count for dock summaries.
    pub(crate) fn line_count(&self) -> usize {
        self.stdout.lines().count() + self.stderr.lines().count()
    }
}

/// Typed errors returned when preparing or executing a user `!` shell command.
#[derive(Debug, Error)]
pub(crate) enum UserShellError {
    #[error("shell process execution is disabled in this session")]
    Disabled,
    #[error("shell command cannot be empty")]
    EmptyCommand,
    #[error("invalid shell command: {0}")]
    InvalidIntent(String),
    #[error("failed to initialize local shell runner: {source}")]
    Backend {
        #[from]
        source: ProcessBackendError,
    },
    #[error("shell execution failed: {source}")]
    Runner {
        #[from]
        source: ProcessRunnerError,
    },
}

/// Executes a user-initiated `!` shell command according to [`TuiProcessConfig`] topology.
///
/// Local sessions always run unsandboxed via [`LocalProcessBackend::unrestricted`] (bypassing AI
/// `SandboxMode` and read-only workspace blocks) while stripping `MERRY_*` and `OSC7577_TOKEN`.
/// Custom backends execute on the host-supplied runner, and disabled sessions fail closed.
pub(crate) async fn run_user_shell(
    id: UserShellId,
    command: &str,
    workspace_root: &Path,
    process_config: &TuiProcessConfig,
    output_sink: Option<ProcessOutputSink>,
    cancel: CancellationToken,
) -> Result<LocalShellCapture, UserShellError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(UserShellError::EmptyCommand);
    }
    let (runner, argv) = match process_config {
        TuiProcessConfig::Local { options, .. } => (
            build_local_user_shell_session(workspace_root, options)?.runner(),
            shell_argv::local(trimmed),
        ),
        TuiProcessConfig::Custom(backend) => {
            (backend.new_session().runner(), shell_argv::custom(trimmed))
        }
        TuiProcessConfig::Disabled => return Err(UserShellError::Disabled),
    };
    let intent = ProcessActionIntent::new(
        argv,
        None,
        ProcessEnvPolicy::Empty,
        None,
        USER_SHELL_STREAM_LIMIT_BYTES,
        USER_SHELL_STREAM_LIMIT_BYTES,
    )
    .and_then(|intent| intent.with_timeout_secs(Some(USER_SHELL_TIMEOUT_SECS)))
    .map_err(|error| UserShellError::InvalidIntent(error.to_string()))?;

    let mut context = ProcessRunnerContext::new(cancel);
    if let Some(sink) = output_sink {
        context = context.with_output_sink(sink);
    }

    let started = Instant::now();
    let outcome = runner.run(intent, context).await;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match outcome {
        Ok(output) => Ok(capture_from_runner_output(id, trimmed, output, elapsed_ms)),
        Err(ProcessRunnerError::Cancelled) => Ok(LocalShellCapture {
            id,
            command: trimmed.to_owned(),
            cwd: ".".to_owned(),
            exit_code: None,
            cancelled: true,
            elapsed_ms,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            log_path: None,
        }),
        Err(source) => Err(UserShellError::Runner { source }),
    }
}

fn build_local_user_shell_session(
    workspace_root: &Path,
    options: &ProcessBackendOptions,
) -> Result<ProcessSession, ProcessBackendError> {
    let isolation = ProcessEnvIsolation::default()
        .extend_removed_vars(
            merry_app::program_resume::OSC7577_ISOLATED_ENV_VARS
                .into_iter()
                .map(OsString::from),
        )
        .expect("static OSC 7577 environment variable names are valid");
    let overrides: Vec<_> = options
        .environment_overrides()
        .iter()
        .filter(|(name, _)| !isolation.matches_name(name))
        .cloned()
        .collect();
    let host_options = ProcessBackendOptions::new()
        .with_env_isolation(isolation)
        .with_environment_overrides(overrides);
    Ok(LocalProcessBackend::unrestricted(workspace_root, host_options)?.new_session())
}

#[cfg(not(windows))]
mod shell_argv {
    use std::{ffi::OsStr, os::unix::fs::PermissionsExt, path::Path};

    pub(super) fn local(command: &str) -> Vec<String> {
        let shell = resolve_unix_shell(
            std::env::var_os("SHELL").as_deref(),
            std::env::var_os("PATH").as_deref(),
        );
        vec![shell, "-c".to_owned(), command.to_owned()]
    }

    pub(super) fn custom(command: &str) -> Vec<String> {
        vec!["bash".to_owned(), "-lc".to_owned(), command.to_owned()]
    }

    pub(super) fn resolve_unix_shell(
        shell_env: Option<&OsStr>,
        path_env: Option<&OsStr>,
    ) -> String {
        if let Some(raw) = shell_env
            && Path::new(raw).is_absolute()
            && is_executable(Path::new(raw))
            && let Some(utf8) = raw.to_str()
        {
            return utf8.to_owned();
        }
        if path_env
            .is_some_and(|p| std::env::split_paths(p).any(|d| is_executable(&d.join("bash"))))
        {
            return "bash".to_owned();
        }
        if is_executable(Path::new("/bin/bash")) {
            "/bin/bash".to_owned()
        } else {
            "/bin/sh".to_owned()
        }
    }

    fn is_executable(path: &Path) -> bool {
        std::fs::metadata(path)
            .ok()
            .is_some_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
    }
}

#[cfg(windows)]
mod shell_argv {
    pub(super) fn local(command: &str) -> Vec<String> {
        resolve_windows(command)
    }

    pub(super) fn custom(command: &str) -> Vec<String> {
        resolve_windows(command)
    }

    fn resolve_windows(command: &str) -> Vec<String> {
        let ps = |exe: &str| {
            vec![
                exe.to_owned(),
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                command.to_owned(),
            ]
        };
        if let Ok(raw) = std::env::var("MERRY_SHELL") {
            let trimmed = raw.trim();
            match trimmed.to_ascii_lowercase().as_str() {
                "cmd" | "cmd.exe" => {
                    return vec!["cmd.exe".to_owned(), "/C".to_owned(), command.to_owned()];
                }
                "pwsh" | "pwsh.exe" => return ps("pwsh"),
                "powershell" | "powershell.exe" => return ps("powershell.exe"),
                "" => {}
                _ => return vec![trimmed.to_owned(), "-c".to_owned(), command.to_owned()],
            }
        }
        let path_env = std::env::var_os("PATH");
        let on_path = |exe: &str| {
            path_env
                .as_deref()
                .is_some_and(|p| std::env::split_paths(p).any(|d| d.join(exe).is_file()))
        };
        if on_path("pwsh.exe") {
            ps("pwsh")
        } else if on_path("powershell.exe") {
            ps("powershell.exe")
        } else {
            vec!["cmd.exe".to_owned(), "/C".to_owned(), command.to_owned()]
        }
    }
}

fn capture_from_runner_output(
    id: UserShellId,
    command: &str,
    output: ProcessRunnerOutput,
    elapsed_ms: u64,
) -> LocalShellCapture {
    LocalShellCapture {
        id,
        command: command.to_owned(),
        cwd: ".".to_owned(),
        exit_code: output.status().exit_code(),
        cancelled: matches!(output.status(), ProcessExitStatus::Cancelled),
        elapsed_ms,
        stdout: combine_stream(
            output.stdout_text(),
            output.stdout_tail_text(),
            output.stdout_omitted_range(),
            output.stdout_total_bytes(),
        ),
        stderr: combine_stream(
            output.stderr_text(),
            output.stderr_tail_text(),
            output.stderr_omitted_range(),
            output.stderr_total_bytes(),
        ),
        stdout_truncated: output.stdout_truncated(),
        stderr_truncated: output.stderr_truncated(),
        log_path: output
            .stdout_log_path()
            .or_else(|| output.stderr_log_path())
            .map(Path::to_path_buf),
    }
}

fn combine_stream(
    head: &str,
    tail: Option<&str>,
    omitted_range: Option<(u64, u64)>,
    total_bytes: u64,
) -> String {
    let Some(tail) = tail else {
        return head.to_owned();
    };
    let notice = match omitted_range {
        Some((s, e)) => {
            format!(
                "… [omitted {} bytes ({s}..{e} of {total_bytes} total)] …",
                e.saturating_sub(s)
            )
        }
        None => format!("… [middle output omitted ({total_bytes} bytes total)] …"),
    };
    let mut text = head.trim_end_matches('\n').to_owned();
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&notice);
    if !tail.is_empty() {
        text.push('\n');
        text.push_str(tail);
    }
    text
}

fn split_stream_budgets(stdout_len: usize, stderr_len: usize) -> (usize, usize) {
    if stderr_len == 0 {
        return (MODEL_CONTEXT_BUDGET_BYTES, 0);
    }
    if stdout_len == 0 {
        return (0, MODEL_CONTEXT_BUDGET_BYTES);
    }
    let half = MODEL_CONTEXT_BUDGET_BYTES / 2;
    let out = if stderr_len < half {
        MODEL_CONTEXT_BUDGET_BYTES - stderr_len
    } else {
        half
    };
    let err = if stdout_len < half {
        MODEL_CONTEXT_BUDGET_BYTES - stdout_len
    } else {
        MODEL_CONTEXT_BUDGET_BYTES - out
    };
    (out, err)
}

fn truncate_head_tail(text: &str, max_bytes: usize, runner_truncated: bool) -> String {
    if text.len() <= max_bytes {
        let trimmed = text.trim_end_matches('\n');
        return if runner_truncated && !trimmed.contains("[omitted ") {
            format!("{trimmed}\n… [output truncated at capture limit] …")
        } else {
            trimmed.to_owned()
        };
    }
    let (head_limit, tail_limit) = process_output_head_tail_split(max_bytes);
    let head_end = text.floor_char_boundary(head_limit);
    let tail_start = text
        .ceil_char_boundary(text.len().saturating_sub(tail_limit))
        .max(head_end);
    format!(
        "{}\n… [truncated {} bytes] …\n{}",
        text[..head_end].trim_end_matches('\n'),
        tail_start.saturating_sub(head_end),
        text[tail_start..].trim_matches('\n'),
    )
}

fn escape_xml_attr(value: &str) -> String {
    value
        .chars()
        .fold(String::with_capacity(value.len()), |mut acc, ch| {
            match ch {
                '&' => acc.push_str("&amp;"),
                '"' => acc.push_str("&quot;"),
                '<' => acc.push_str("&lt;"),
                '>' => acc.push_str("&gt;"),
                '\n' | '\r' => acc.push(' '),
                other => acc.push(other),
            }
            acc
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::SandboxMode;
    use merry::process::{ProcessRunner, ProcessRunnerFuture};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::mpsc;

    struct RecordingRunner {
        seen_argvs: Mutex<Vec<Vec<String>>>,
        stdout: String,
        exit_code: i32,
    }

    impl ProcessRunner for RecordingRunner {
        fn run<'a>(
            &'a self,
            intent: ProcessActionIntent,
            _context: ProcessRunnerContext,
        ) -> ProcessRunnerFuture<'a> {
            self.seen_argvs
                .lock()
                .expect("recording mutex")
                .push(intent.argv().to_vec());
            let stdout = self.stdout.clone();
            let exit_code = self.exit_code;
            Box::pin(async move {
                ProcessRunnerOutput::new(
                    &intent,
                    ProcessExitStatus::Exited(exit_code),
                    stdout,
                    false,
                    "",
                    false,
                )
                .map_err(|error| ProcessRunnerError::infrastructure(error.to_string()))
            })
        }
    }

    #[tokio::test]
    async fn local_mode_runs_unsandboxed_preserves_user_env_and_isolates_merry_vars() {
        let workspace = tempfile::tempdir().expect("workspace tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        let outside_file = outside.path().join("outside.txt");
        let workspace_file = workspace.path().join("inside.txt");

        let options = ProcessBackendOptions::new()
            .read_only_workspace()
            .with_environment_overrides([
                (OsString::from("USER_CUSTOM_VAR"), OsString::from("kept-42")),
                (OsString::from("MERRY_LEAK_VAR"), OsString::from("blocked")),
                (OsString::from("OSC7577_TOKEN"), OsString::from("blocked")),
            ]);

        let session = build_local_user_shell_session(workspace.path(), &options)
            .expect("local session builds");
        let removed = session.env_isolation().resolve_removed_names_from([
            OsString::from("PATH"),
            OsString::from("SSH_AUTH_SOCK"),
            OsString::from("USER_CUSTOM_VAR"),
            OsString::from("MERRY_API_KEY"),
            OsString::from("OSC7577_TOKEN"),
        ]);
        assert!(removed.contains(&OsString::from("MERRY_API_KEY")));
        assert!(removed.contains(&OsString::from("OSC7577_TOKEN")));
        assert!(!removed.contains(&OsString::from("PATH")));
        assert!(!removed.contains(&OsString::from("SSH_AUTH_SOCK")));
        assert!(!removed.contains(&OsString::from("USER_CUSTOM_VAR")));

        let config = TuiProcessConfig::local_with_options(SandboxMode::Workspace, options);

        #[cfg(not(windows))]
        let cmd = format!(
            "sh -c 'printf ws > \"$1\" && printf out > \"$2\" && printf \"%s|%s|%s|%s\" \"$USER_CUSTOM_VAR\" \"${{CARGO_PKG_NAME:-}}\" \"${{MERRY_LEAK_VAR:-absent}}\" \"${{OSC7577_TOKEN:-absent}}\"' sh '{}' '{}'",
            workspace_file.display(),
            outside_file.display(),
        );
        #[cfg(windows)]
        let cmd = format!(
            "Set-Content -NoNewline -Path '{}' -Value 'ws'; Set-Content -NoNewline -Path '{}' -Value 'out'; Write-Host -NoNewline \"$($env:USER_CUSTOM_VAR)|$($env:CARGO_PKG_NAME)|$(if ($env:MERRY_LEAK_VAR) {{ $env:MERRY_LEAK_VAR }} else {{ 'absent' }})|$(if ($env:OSC7577_TOKEN) {{ $env:OSC7577_TOKEN }} else {{ 'absent' }})\"",
            workspace_file.display(),
            outside_file.display(),
        );

        let id = next_user_shell_id();
        let capture = run_user_shell(
            id,
            &cmd,
            workspace.path(),
            &config,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("unsandboxed local shell should succeed despite Workspace sandbox + read-only");

        assert_eq!(capture.id, id);
        assert_eq!(capture.exit_code, Some(0));
        assert!(!capture.cancelled);
        assert_eq!(capture.stdout, "kept-42|merry-tui|absent|absent");
        assert_eq!(std::fs::read_to_string(&workspace_file).unwrap(), "ws");
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "out");
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_local_shell_uses_dash_c_not_login_and_validates_shell_env() {
        use std::{ffi::OsStr, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let fake_shell = dir.path().join("mysh");
        std::fs::write(&fake_shell, "#!/bin/sh\n").expect("write shell");
        std::fs::set_permissions(&fake_shell, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");
        assert_eq!(
            shell_argv::resolve_unix_shell(Some(fake_shell.as_os_str()), None),
            fake_shell.to_string_lossy()
        );

        let non_exec = dir.path().join("not_exec");
        std::fs::write(&non_exec, "plain").expect("write non-exec");
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644))
            .expect("chmod -x");
        let fallback =
            shell_argv::resolve_unix_shell(Some(non_exec.as_os_str()), Some(OsStr::new("")));
        assert!(fallback == "/bin/bash" || fallback == "/bin/sh");

        let rel_fallback =
            shell_argv::resolve_unix_shell(Some(OsStr::new("zsh")), Some(OsStr::new("")));
        assert!(rel_fallback == "/bin/bash" || rel_fallback == "/bin/sh");

        let argv = shell_argv::local("echo hi");
        assert_eq!(argv.len(), 3);
        assert_eq!(argv[1], "-c");
        assert_ne!(argv[1], "-lc");
        assert_eq!(argv[2], "echo hi");
    }

    #[tokio::test]
    async fn custom_config_delegates_to_injected_runner() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let runner = Arc::new(RecordingRunner {
            seen_argvs: Mutex::new(Vec::new()),
            stdout: "from-remote\n".to_owned(),
            exit_code: 7,
        });
        let config = TuiProcessConfig::from_runner(Arc::clone(&runner) as Arc<dyn ProcessRunner>);
        let id = next_user_shell_id();
        let capture = run_user_shell(
            id,
            "uname -a",
            workspace.path(),
            &config,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("custom runner succeeds");

        assert_eq!(capture.exit_code, Some(7));
        assert_eq!(capture.stdout, "from-remote\n");
        assert_eq!(capture.status_label(), "exit 7");
        let argvs = runner.seen_argvs.lock().expect("lock");
        assert_eq!(argvs.len(), 1);
        #[cfg(not(windows))]
        assert_eq!(argvs[0], vec!["bash", "-lc", "uname -a"]);
        assert_eq!(argvs[0].last().map(String::as_str), Some("uname -a"));
    }

    #[tokio::test]
    async fn disabled_config_and_empty_command_fail_closed() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let disabled_err = run_user_shell(
            next_user_shell_id(),
            "echo nope",
            workspace.path(),
            &TuiProcessConfig::Disabled,
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("disabled must fail closed");
        assert!(matches!(disabled_err, UserShellError::Disabled));
        assert_eq!(
            disabled_err.to_string(),
            "shell process execution is disabled in this session"
        );

        let empty_err = run_user_shell(
            next_user_shell_id(),
            "   \n\t ",
            workspace.path(),
            &TuiProcessConfig::local(SandboxMode::Off),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("empty command must fail");
        assert!(matches!(empty_err, UserShellError::EmptyCommand));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn cancellation_terminates_sleeping_child_and_marks_cancelled() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel(8);
        let sink = ProcessOutputSink::new(
            ToolCallId::new("user-shell-cancel-test").expect("valid tool call id"),
            tx,
        );
        let config = TuiProcessConfig::local(SandboxMode::Workspace);
        let ws_path = workspace.path().to_path_buf();
        let run_cancel = cancel.clone();
        let id = next_user_shell_id();

        let task = tokio::spawn(async move {
            run_user_shell(
                id,
                "printf 'ready\\n'; sleep 60",
                &ws_path,
                &config,
                Some(sink),
                run_cancel,
            )
            .await
        });

        let chunk = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("child startup timed out")
            .expect("live chunk channel closed before output");
        assert!(chunk.delta.contains("ready"));

        cancel.cancel();

        let capture = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("cancelled child did not exit promptly")
            .expect("join failed")
            .expect("cancelled shell should return LocalShellCapture");
        assert!(capture.cancelled);
        assert_eq!(capture.exit_code, None);
        assert_eq!(capture.status_label(), "cancelled");
    }

    #[test]
    fn render_model_context_bounds_large_utf8_output_includes_log_path_and_metadata() {
        let huge_stdout = format!(
            "HEADER-START\n{}TAIL-END\n",
            "中line-of-output-0123456789\n".repeat(1000)
        );
        let capture = LocalShellCapture {
            id: next_user_shell_id(),
            command: "cargo test --workspace --all-features -- \"quoted\"".to_owned(),
            cwd: ".".to_owned(),
            exit_code: Some(101),
            cancelled: false,
            elapsed_ms: 420,
            stdout: huge_stdout,
            stderr: "assertion failed\nline 2\n".to_owned(),
            stdout_truncated: true,
            stderr_truncated: false,
            log_path: Some(PathBuf::from("/tmp/merry-logs-test/1-stdout.log")),
        };

        assert_eq!(capture.line_count(), 1004);
        let label = capture.short_label();
        assert!(label.starts_with("[! "));
        assert!(label.ends_with("…]"));
        assert_eq!(label.chars().count(), SHORT_LABEL_MAX_CHARS);

        let rendered = capture.render_model_context();
        assert!(rendered.starts_with("<user_shell_output command=\"cargo test"));
        assert!(rendered.contains("&quot;quoted&quot;"));
        assert!(rendered.contains("cwd=\".\" status=\"exit 101\">"));
        assert!(rendered.contains("HEADER-START"));
        assert!(rendered.contains("TAIL-END"));
        assert!(rendered.contains("truncated "));
        assert!(rendered.contains("[stderr]\nassertion failed\nline 2"));
        assert!(rendered.contains("Full log: /tmp/merry-logs-test/1-stdout.log"));
        assert!(rendered.ends_with("</user_shell_output>"));
        assert!(
            rendered.len() < MODEL_CONTEXT_BUDGET_BYTES + 1024,
            "rendered context too large: {} bytes",
            rendered.len()
        );

        let source_local = CommandOutputSource::LocalCaptured(Arc::new(capture));
        let source_tool = CommandOutputSource::RuntimeToolCall(
            ToolCallId::new("call-1").expect("valid tool call id"),
        );
        assert_ne!(source_local, source_tool);
        assert_ne!(UserShellContextState::Staged, UserShellContextState::Local);
        assert_ne!(UserShellContextState::Local, UserShellContextState::Sent);
    }

    #[test]
    fn capture_preserves_spooled_head_tail_omission_and_log_path() {
        let intent = ProcessActionIntent::new(
            vec!["sh".to_owned(), "-c".to_owned(), "cat huge".to_owned()],
            None,
            ProcessEnvPolicy::Empty,
            None,
            USER_SHELL_STREAM_LIMIT_BYTES,
            USER_SHELL_STREAM_LIMIT_BYTES,
        )
        .expect("valid intent");
        let output = ProcessRunnerOutput::from_captured_streams(
            &intent,
            ProcessExitStatus::Exited(0),
            merry::process::CapturedProcessStream {
                head_data: b"HEAD\n".to_vec(),
                tail_data: Some(b"TAIL\n".to_vec()),
                total_bytes: 100_000,
                truncated: true,
                omitted_range: Some((5, 99_995)),
                log_path: Some(PathBuf::from("/tmp/merry-logs-test/spooled.log")),
                log_rotated: false,
            },
            merry::process::CapturedProcessStream::default(),
        )
        .expect("valid runner output");

        let capture = capture_from_runner_output(next_user_shell_id(), "cat huge", output, 12);
        assert!(capture.stdout_truncated);
        assert!(capture.stdout.contains("HEAD"));
        assert!(capture.stdout.contains("omitted 99990 bytes"));
        assert!(capture.stdout.contains("TAIL"));
        assert_eq!(
            capture.log_path,
            Some(PathBuf::from("/tmp/merry-logs-test/spooled.log"))
        );
        assert!(
            capture
                .render_model_context()
                .contains("Full log: /tmp/merry-logs-test/spooled.log")
        );
    }
}
