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

const STREAM_LIMIT: usize = 64 * 1024;
const TIMEOUT_SECS: u64 = 3600;
const CONTEXT_BUDGET: usize = 6 * 1024;
const SHORT_LABEL_MAX: usize = 28;

/// Monotonic identifier for a single user-initiated `!` shell command within a TUI session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct UserShellId(pub(crate) u64);

pub(crate) fn next_user_shell_id() -> UserShellId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    UserShellId(NEXT.fetch_add(1, Ordering::Relaxed))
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
            "cancelled".into()
        } else if let Some(code) = self.exit_code {
            format!("exit {code}")
        } else {
            "failed".into()
        }
    }

    /// Formats bounded XML context capped to ~6 KiB head+tail for injection into a `UserMessage`.
    pub(crate) fn render_model_context(&self) -> String {
        let (cmd, cwd, st) = (
            escape_xml(&self.command),
            escape_xml(&self.cwd),
            escape_xml(&self.status_label()),
        );
        let mut out =
            format!("<user_shell_output command=\"{cmd}\" cwd=\"{cwd}\" status=\"{st}\">\n");
        let half = CONTEXT_BUDGET / 2;
        let ob = if self.stdout.is_empty() {
            0
        } else {
            CONTEXT_BUDGET - self.stderr.len().min(half)
        };
        let eb = CONTEXT_BUDGET.saturating_sub(ob.min(self.stdout.len()));
        let mut add = |s: &str| {
            let t = s.trim_end_matches('\n');
            if !t.is_empty() {
                out.push_str(t);
                out.push('\n');
            }
        };
        if !self.stdout.is_empty() {
            add(&truncate_head_tail(&self.stdout, ob, self.stdout_truncated));
        }
        if !self.stderr.is_empty() {
            add("[stderr]");
            add(&truncate_head_tail(&self.stderr, eb, self.stderr_truncated));
        }
        if let Some(p) = &self.log_path {
            add(&format!("Full log: {}", p.display()));
        }
        out.push_str("</user_shell_output>");
        out
    }

    /// Concise inline composer chip label such as `"[! cargo test]"` (capped to 28 chars).
    pub(crate) fn short_label(&self) -> String {
        let norm = self
            .command
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        const MAX: usize = SHORT_LABEL_MAX - 4;
        if norm.is_empty() {
            "[! shell]".into()
        } else if norm.chars().count() <= MAX {
            format!("[! {norm}]")
        } else {
            let p: String = norm.chars().take(MAX - 1).collect();
            format!("[! {p}…]")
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
    #[error("failed to initialize local shell runner: {0}")]
    Backend(#[from] ProcessBackendError),
    #[error("shell execution failed: {0}")]
    Runner(#[from] ProcessRunnerError),
}

/// Executes a user-initiated `!` shell command according to [`TuiProcessConfig`] topology.
pub(crate) async fn run_user_shell(
    id: UserShellId,
    command: &str,
    ws: &Path,
    cfg: &TuiProcessConfig,
    sink: Option<ProcessOutputSink>,
    cancel: CancellationToken,
) -> Result<LocalShellCapture, UserShellError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(UserShellError::EmptyCommand);
    }
    let (runner, argv) = match cfg {
        TuiProcessConfig::Local { options, .. } => (
            local_session(ws, options)?.runner(),
            shell_argv::local(trimmed),
        ),
        TuiProcessConfig::Custom(b) => (b.new_session().runner(), shell_argv::custom(trimmed)),
        TuiProcessConfig::Disabled => return Err(UserShellError::Disabled),
    };
    let intent = ProcessActionIntent::new(
        argv,
        None,
        ProcessEnvPolicy::Empty,
        None,
        STREAM_LIMIT,
        STREAM_LIMIT,
    )
    .and_then(|i| i.with_timeout_secs(Some(TIMEOUT_SECS)))
    .map_err(|e| UserShellError::InvalidIntent(e.to_string()))?;

    let mut ctx = ProcessRunnerContext::new(cancel);
    if let Some(s) = sink {
        ctx = ctx.with_output_sink(s);
    }
    let started = Instant::now();
    let res = runner.run(intent, ctx).await;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match res {
        Ok(out) => Ok(capture_from_output(id, trimmed, out, elapsed_ms)),
        Err(ProcessRunnerError::Cancelled) => Ok(LocalShellCapture {
            id,
            command: trimmed.into(),
            cwd: ".".into(),
            exit_code: None,
            cancelled: true,
            elapsed_ms,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            log_path: None,
        }),
        Err(err) => Err(UserShellError::Runner(err)),
    }
}

fn local_session(
    ws: &Path,
    opts: &ProcessBackendOptions,
) -> Result<ProcessSession, ProcessBackendError> {
    let vars = merry_app::program_resume::OSC7577_ISOLATED_ENV_VARS.map(OsString::from);
    let iso = ProcessEnvIsolation::default()
        .extend_removed_vars(vars)
        .expect("static OSC 7577 env vars are valid");
    let overrides: Vec<_> = opts
        .environment_overrides()
        .iter()
        .filter(|(k, _)| !iso.matches_name(k))
        .cloned()
        .collect();
    let host = ProcessBackendOptions::new()
        .with_env_isolation(iso)
        .with_environment_overrides(overrides);
    Ok(LocalProcessBackend::unrestricted(ws, host)?.new_session())
}

#[cfg(not(windows))]
mod shell_argv {
    use std::{
        ffi::OsStr,
        os::unix::fs::PermissionsExt,
        path::{Component, Path},
    };

    pub(super) fn local(cmd: &str) -> Vec<String> {
        let (override_sh, path) = (std::env::var_os("MERRY_SHELL"), std::env::var_os("PATH"));
        vec![
            resolve_unix(override_sh.as_deref(), path.as_deref()),
            "-c".into(),
            cmd.into(),
        ]
    }

    pub(super) fn custom(cmd: &str) -> Vec<String> {
        vec!["bash".into(), "-lc".into(), cmd.into()]
    }

    pub(super) fn resolve_unix(merry_shell: Option<&OsStr>, path: Option<&OsStr>) -> String {
        if let Some(raw) = merry_shell.and_then(OsStr::to_str).map(str::trim)
            && !raw.is_empty()
        {
            let p = Path::new(raw);
            if p.is_absolute() && is_exec(p) {
                return raw.to_owned();
            }
            let mut comps = p.components();
            if matches!(
                (comps.next(), comps.next()),
                (Some(Component::Normal(_)), None)
            ) && on_path(path, raw)
            {
                return raw.to_owned();
            }
        }
        if on_path(path, "bash") {
            "bash"
        } else if is_exec(Path::new("/bin/bash")) {
            "/bin/bash"
        } else {
            "/bin/sh"
        }
        .into()
    }

    fn on_path(path: Option<&OsStr>, name: &str) -> bool {
        path.is_some_and(|p| std::env::split_paths(p).any(|d| is_exec(&d.join(name))))
    }

    fn is_exec(p: &Path) -> bool {
        std::fs::metadata(p)
            .ok()
            .is_some_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
}

#[cfg(windows)]
mod shell_argv {
    pub(super) fn local(cmd: &str) -> Vec<String> {
        resolve_win(cmd)
    }
    pub(super) fn custom(cmd: &str) -> Vec<String> {
        resolve_win(cmd)
    }

    fn resolve_win(cmd: &str) -> Vec<String> {
        let ps = |e: &str| {
            vec![
                e.into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                cmd.into(),
            ]
        };
        let cmd_exe = || vec!["cmd.exe".into(), "/C".into(), cmd.into()];
        if let Ok(raw) = std::env::var("MERRY_SHELL") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "cmd" | "cmd.exe" => return cmd_exe(),
                "pwsh" | "pwsh.exe" => return ps("pwsh"),
                "powershell" | "powershell.exe" => return ps("powershell.exe"),
                "" => {}
                _ => return vec![raw.trim().into(), "-c".into(), cmd.into()],
            }
        }
        let path = std::env::var_os("PATH");
        let has = |e: &str| {
            path.as_deref()
                .is_some_and(|p| std::env::split_paths(p).any(|d| d.join(e).is_file()))
        };
        if has("pwsh.exe") {
            ps("pwsh")
        } else if has("powershell.exe") {
            ps("powershell.exe")
        } else {
            cmd_exe()
        }
    }
}

fn capture_from_output(
    id: UserShellId,
    cmd: &str,
    o: ProcessRunnerOutput,
    elapsed_ms: u64,
) -> LocalShellCapture {
    let stdout = combine(
        o.stdout_text(),
        o.stdout_tail_text(),
        o.stdout_omitted_range(),
        o.stdout_total_bytes(),
    );
    let stderr = combine(
        o.stderr_text(),
        o.stderr_tail_text(),
        o.stderr_omitted_range(),
        o.stderr_total_bytes(),
    );
    let log_path = o
        .stdout_log_path()
        .or_else(|| o.stderr_log_path())
        .map(Path::to_path_buf);
    LocalShellCapture {
        id,
        command: cmd.into(),
        cwd: ".".into(),
        exit_code: o.status().exit_code(),
        cancelled: matches!(o.status(), ProcessExitStatus::Cancelled),
        elapsed_ms,
        stdout,
        stderr,
        stdout_truncated: o.stdout_truncated(),
        stderr_truncated: o.stderr_truncated(),
        log_path,
    }
}

fn combine(h: &str, t: Option<&str>, omitted: Option<(u64, u64)>, total: u64) -> String {
    let Some(tail) = t else { return h.to_owned() };
    let note = match omitted {
        Some((s, e)) => format!("… [omitted {} bytes ({s}..{e} of {total} total)] …", e - s),
        None => format!("… [middle output omitted ({total} bytes total)] …"),
    };
    let parts: Vec<_> = [h.trim_end_matches('\n'), &note, tail]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
    parts.join("\n")
}

fn truncate_head_tail(text: &str, max_bytes: usize, truncated: bool) -> String {
    if text.len() <= max_bytes {
        let t = text.trim_end_matches('\n');
        return if truncated && !t.contains("[omitted ") {
            format!("{t}\n… [output truncated at capture limit] …")
        } else {
            t.to_owned()
        };
    }
    let (h, t) = process_output_head_tail_split(max_bytes);
    let he = text.floor_char_boundary(h);
    let ts = text
        .ceil_char_boundary(text.len().saturating_sub(t))
        .max(he);
    let head = text[..he].trim_end_matches('\n');
    let tail = text[ts..].trim_matches('\n');
    format!("{head}\n… [truncated {} bytes] …\n{tail}", ts - he)
}

fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::SandboxMode;
    use merry::process::{CapturedProcessStream, ProcessRunner, ProcessRunnerFuture};
    use std::sync::Mutex;
    #[cfg(not(windows))]
    use std::time::Duration;
    #[cfg(not(windows))]
    use tokio::sync::mpsc;

    struct RecRunner(Mutex<Vec<Vec<String>>>, String, i32);
    impl ProcessRunner for RecRunner {
        fn run<'a>(
            &'a self,
            i: ProcessActionIntent,
            _: ProcessRunnerContext,
        ) -> ProcessRunnerFuture<'a> {
            self.0.lock().unwrap().push(i.argv().to_vec());
            let (out, code) = (self.1.clone(), self.2);
            Box::pin(async move {
                let st = ProcessExitStatus::Exited(code);
                ProcessRunnerOutput::new(&i, st, out, false, "", false)
                    .map_err(|e| ProcessRunnerError::infrastructure(e.to_string()))
            })
        }
    }

    async fn exec(
        cmd: &str,
        ws: &Path,
        cfg: &TuiProcessConfig,
    ) -> Result<LocalShellCapture, UserShellError> {
        run_user_shell(
            next_user_shell_id(),
            cmd,
            ws,
            cfg,
            None,
            CancellationToken::new(),
        )
        .await
    }

    #[tokio::test]
    async fn local_mode_runs_unsandboxed_preserves_user_env_and_isolates_merry_vars() {
        let (ws, out_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (wf, of) = (ws.path().join("in.txt"), out_dir.path().join("out.txt"));
        let env = |k: &str, v: &str| (OsString::from(k), OsString::from(v));
        let opts = ProcessBackendOptions::new()
            .read_only_workspace()
            .with_environment_overrides([
                env("USER_CUSTOM_VAR", "kept-42"),
                env("MERRY_LEAK_VAR", "blocked"),
                env("OSC7577_TOKEN", "blocked"),
            ]);
        let names = [
            "PATH",
            "SSH_AUTH_SOCK",
            "USER_CUSTOM_VAR",
            "MERRY_API_KEY",
            "OSC7577_TOKEN",
        ];
        let sess = local_session(ws.path(), &opts).unwrap();
        let rm = sess
            .env_isolation()
            .resolve_removed_names_from(names.map(OsString::from));
        assert!(rm.contains(&OsString::from("MERRY_API_KEY")));
        assert!(rm.contains(&OsString::from("OSC7577_TOKEN")));
        assert!(
            !rm.contains(&OsString::from("PATH")) && !rm.contains(&OsString::from("SSH_AUTH_SOCK"))
        );

        let cfg = TuiProcessConfig::local_with_options(SandboxMode::Workspace, opts);
        #[cfg(not(windows))]
        let cmd = format!(
            "sh -c 'printf ws > \"$1\" && printf out > \"$2\" && printf \"%s|%s|%s|%s\" \"$USER_CUSTOM_VAR\" \"${{CARGO_PKG_NAME:-}}\" \"${{MERRY_LEAK_VAR:-absent}}\" \"${{OSC7577_TOKEN:-absent}}\"' sh '{}' '{}'",
            wf.display(),
            of.display(),
        );
        #[cfg(windows)]
        let cmd = format!(
            "Set-Content -NoNewline -Path '{}' -Value 'ws'; Set-Content -NoNewline -Path '{}' -Value 'out'; Write-Host -NoNewline \"$($env:USER_CUSTOM_VAR)|$($env:CARGO_PKG_NAME)|$(if ($env:MERRY_LEAK_VAR) {{ $env:MERRY_LEAK_VAR }} else {{ 'absent' }})|$(if ($env:OSC7577_TOKEN) {{ $env:OSC7577_TOKEN }} else {{ 'absent' }})\"",
            wf.display(),
            of.display(),
        );
        let cap = exec(&cmd, ws.path(), &cfg).await.unwrap();
        assert_eq!((cap.exit_code, cap.cancelled), (Some(0), false));
        assert_eq!(cap.stdout, "kept-42|merry-tui|absent|absent");
        assert_eq!(std::fs::read_to_string(&wf).unwrap(), "ws");
        assert_eq!(std::fs::read_to_string(&of).unwrap(), "out");
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_local_shell_prefers_merry_shell_then_bash_with_dash_c() {
        use std::{ffi::OsStr, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let (fake_fish, fake_bash, no_x) = (
            dir.path().join("fish"),
            dir.path().join("bash"),
            dir.path().join("no_x"),
        );
        for (p, mode) in [(&fake_fish, 0o755), (&fake_bash, 0o755), (&no_x, 0o644)] {
            std::fs::write(p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let path_with_both = dir.path().as_os_str();

        // Explicit `MERRY_SHELL` wins over `bash` (both absolute path and executable on PATH,
        // including whitespace-padded overrides).
        assert_eq!(
            shell_argv::resolve_unix(Some(fake_fish.as_os_str()), Some(path_with_both)),
            fake_fish.to_string_lossy()
        );
        assert_eq!(
            shell_argv::resolve_unix(Some(OsStr::new("fish")), Some(path_with_both)),
            "fish"
        );
        assert_eq!(
            shell_argv::resolve_unix(Some(OsStr::new(" fish ")), Some(path_with_both)),
            "fish"
        );
        // Without `MERRY_SHELL`, Unix defaults to `bash` (ignoring login `$SHELL`, e.g. fish).
        assert_eq!(shell_argv::resolve_unix(None, Some(path_with_both)), "bash");
        // Non-executable, directory (`0o111`), relative-path, or missing overrides fall back to
        // `bash` when on `PATH`, and `/bin/bash` or `/bin/sh` when `PATH` is empty.
        for bad in [
            no_x.as_os_str(),
            dir.path().as_os_str(),
            OsStr::new("missing-sh"),
            OsStr::new("./fish"),
            OsStr::new("   "),
        ] {
            assert_eq!(
                shell_argv::resolve_unix(Some(bad), Some(path_with_both)),
                "bash",
                "expected bash fallback for {bad:?}"
            );
            let fb = shell_argv::resolve_unix(Some(bad), Some(OsStr::new("")));
            assert!(fb == "/bin/bash" || fb == "/bin/sh", "unexpected {fb:?}");
        }
        let argv = shell_argv::local("echo hi");
        assert_eq!(
            (argv.len(), argv[1].as_str(), argv[2].as_str()),
            (3, "-c", "echo hi")
        );
        if std::env::var_os("MERRY_SHELL").is_none() {
            assert!(
                matches!(argv[0].as_str(), "bash" | "/bin/bash" | "/bin/sh"),
                "default unix shell should be bash-first, got {:?}",
                argv[0]
            );
        }
    }

    #[tokio::test]
    async fn custom_disabled_and_empty_command_dispatch_contracts() {
        let ws = tempfile::tempdir().unwrap();
        let r = Arc::new(RecRunner(Mutex::default(), "remote\n".into(), 7));
        let cap = exec(
            "uname -a",
            ws.path(),
            &TuiProcessConfig::from_runner(r.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            (
                cap.exit_code,
                cap.stdout.as_str(),
                cap.status_label().as_str()
            ),
            (Some(7), "remote\n", "exit 7")
        );
        #[cfg(not(windows))]
        assert_eq!(r.0.lock().unwrap()[0], vec!["bash", "-lc", "uname -a"]);
        let dis = exec("echo x", ws.path(), &TuiProcessConfig::Disabled)
            .await
            .unwrap_err();
        assert!(matches!(dis, UserShellError::Disabled));
        assert_eq!(
            dis.to_string(),
            "shell process execution is disabled in this session"
        );
        let off = TuiProcessConfig::local(SandboxMode::Off);
        assert!(matches!(
            exec(" \n\t ", ws.path(), &off).await,
            Err(UserShellError::EmptyCommand)
        ));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn cancellation_terminates_sleeping_child_and_marks_cancelled() {
        let ws = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel(8);
        let sink = ProcessOutputSink::new(ToolCallId::new("user-shell-cancel").unwrap(), tx);
        let (ws_path, tok) = (ws.path().to_path_buf(), cancel.clone());
        let cfg = TuiProcessConfig::local(SandboxMode::Workspace);
        let task = tokio::spawn(async move {
            let id = next_user_shell_id();
            run_user_shell(
                id,
                "printf 'ready\\n'; sleep 60",
                &ws_path,
                &cfg,
                Some(sink),
                tok,
            )
            .await
        });
        let chunk = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(chunk.delta.contains("ready"));
        cancel.cancel();
        let cap = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            (cap.cancelled, cap.exit_code, cap.status_label().as_str()),
            (true, None, "cancelled")
        );
    }

    #[test]
    fn model_context_bounds_large_utf8_and_spooled_capture_preserves_omission_and_log() {
        let log = PathBuf::from("/tmp/merry-logs-test/1-stdout.log");
        let cap = LocalShellCapture {
            id: next_user_shell_id(),
            command: "cargo test --workspace --all-features -- \"quoted\"".into(),
            cwd: ".".into(),
            exit_code: Some(101),
            cancelled: false,
            elapsed_ms: 420,
            stdout: format!("HEAD-S\n{}TAIL-E\n", "中line-0123456789\n".repeat(1000)),
            stderr: "assertion failed\nline 2\n".into(),
            stdout_truncated: true,
            stderr_truncated: false,
            log_path: Some(log),
        };
        assert_eq!(cap.line_count(), 1004);
        let lbl = cap.short_label();
        assert!(
            lbl.starts_with("[! ") && lbl.ends_with("…]") && lbl.chars().count() == SHORT_LABEL_MAX
        );
        let xml = cap.render_model_context();
        let expected = [
            "<user_shell_output command=\"cargo test",
            "&quot;quoted&quot;",
            "cwd=\".\" status=\"exit 101\">",
            "HEAD-S",
            "TAIL-E",
            "truncated ",
            "[stderr]\nassertion failed\nline 2",
            "Full log: /tmp/merry-logs-test/1-stdout.log",
            "</user_shell_output>",
        ];
        for n in expected {
            assert!(xml.contains(n), "missing {n:?} in {xml}");
        }
        assert!(xml.len() < CONTEXT_BUDGET + 1024);

        let argv = vec!["sh".into(), "-c".into(), "cat huge".into()];
        let intent = ProcessActionIntent::new(
            argv,
            None,
            ProcessEnvPolicy::Empty,
            None,
            STREAM_LIMIT,
            STREAM_LIMIT,
        )
        .unwrap();
        let spool = PathBuf::from("/tmp/merry-logs-test/spooled.log");
        let stream = CapturedProcessStream {
            head_data: b"HEAD\n".to_vec(),
            tail_data: Some(b"TAIL\n".to_vec()),
            total_bytes: 100_000,
            truncated: true,
            omitted_range: Some((5, 99_995)),
            omitted_lines: None,
            log_path: Some(spool.clone()),
            log_rotated: false,
        };
        let out = ProcessRunnerOutput::from_captured_streams(
            &intent,
            ProcessExitStatus::Exited(0),
            stream,
            CapturedProcessStream::default(),
        )
        .unwrap();
        let sp = capture_from_output(next_user_shell_id(), "cat huge", out, 12);
        assert!(sp.stdout_truncated && sp.stdout.contains("HEAD") && sp.stdout.contains("TAIL"));
        assert!(sp.stdout.contains("omitted 99990 bytes") && sp.log_path == Some(spool));
        assert!(
            sp.render_model_context()
                .contains("Full log: /tmp/merry-logs-test/spooled.log")
        );
    }
}
