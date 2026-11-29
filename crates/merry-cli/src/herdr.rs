//! Optional Herdr terminal multiplexer lifecycle integration.
//!
//! When Merry runs inside a Herdr pane (`HERDR_ENV=1`, `HERDR_PANE_ID`, and
//! `HERDR_BIN_PATH` present), this module reports semantic agent state
//! (`idle`, `working`, `blocked`), session identity/resume commands, and pane
//! release on exit without blocking interactive rendering or headless runs.
//! Outside Herdr, all operations are zero-cost no-ops.

use crate::cli::ExplicitCliFlags;
use clap::ValueEnum;
use merry::events::SessionId;
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Environment variables injected by Herdr into processes running inside a pane.
///
/// Merry's CLI strips these from workspace child processes so nested commands
/// or inner `merry run` invocations cannot overwrite or release the outer pane.
pub(crate) const HERDR_ISOLATED_ENV_VARS: [&str; 4] = [
    HERDR_ENV_VAR,
    HERDR_PANE_ID_VAR,
    HERDR_BIN_PATH_VAR,
    HERDR_SOCKET_PATH_VAR,
];

const HERDR_ENV_VAR: &str = "HERDR_ENV";
const HERDR_PANE_ID_VAR: &str = "HERDR_PANE_ID";
const HERDR_BIN_PATH_VAR: &str = "HERDR_BIN_PATH";
const HERDR_SOCKET_PATH_VAR: &str = "HERDR_SOCKET_PATH";

const HERDR_SOURCE: &str = "merry";
const HERDR_AGENT: &str = "merry";

const DEFAULT_REPORT_TIMEOUT: Duration = Duration::from_millis(1500);
const DEFAULT_RELEASE_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_MESSAGE_CHARS: usize = 120;

/// Detected Herdr pane environment for reporting through `$HERDR_BIN_PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HerdrEnv {
    pane_id: String,
    bin_path: PathBuf,
}

impl HerdrEnv {
    /// Detects an active Herdr pane from the current process environment.
    pub(crate) fn from_env() -> Option<Self> {
        Self::from_vars(
            env::var_os(HERDR_ENV_VAR).as_deref(),
            env::var_os(HERDR_PANE_ID_VAR).as_deref(),
            env::var_os(HERDR_BIN_PATH_VAR).as_deref(),
        )
    }

    /// Detects an active Herdr pane from explicit environment values.
    pub(crate) fn from_vars(
        herdr_env: Option<&OsStr>,
        pane_id: Option<&OsStr>,
        bin_path: Option<&OsStr>,
    ) -> Option<Self> {
        if herdr_env != Some(OsStr::new("1")) {
            return None;
        }
        let pane_id = pane_id
            .and_then(OsStr::to_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())?
            .to_owned();
        let bin_path = bin_path.filter(|value| !value.is_empty())?;
        Some(Self {
            pane_id,
            bin_path: PathBuf::from(bin_path),
        })
    }
}

/// Semantic lifecycle state reported to Herdr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HerdrState {
    Idle,
    Working,
    Blocked,
}

impl HerdrState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
        }
    }
}

/// How the reported agent session started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HerdrSessionStartSource {
    Startup,
    Resume,
}

impl HerdrSessionStartSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Resume => "resume",
        }
    }
}

/// Session metadata and optional restart resume command reported to Herdr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HerdrSessionInfo {
    session_id: String,
    session_path: PathBuf,
    start_source: HerdrSessionStartSource,
    resume_argv: Vec<String>,
}

impl HerdrSessionInfo {
    /// Creates session metadata for an interactive TUI session with a restart
    /// resume command.
    pub(crate) fn for_tui(
        session_id: &SessionId,
        session_path: PathBuf,
        start_source: HerdrSessionStartSource,
        explicit_flags: ExplicitCliFlags,
    ) -> Self {
        Self {
            session_id: session_id.as_str().to_owned(),
            session_path,
            start_source,
            resume_argv: build_tui_resume_argv(explicit_flags, session_id),
        }
    }

    /// Creates session metadata without a restart resume command (used for
    /// one-shot `merry run` executions so server restarts do not replay tasks).
    pub(crate) fn without_resume(
        session_id: &SessionId,
        session_path: PathBuf,
        start_source: HerdrSessionStartSource,
    ) -> Self {
        Self {
            session_id: session_id.as_str().to_owned(),
            session_path,
            start_source,
            resume_argv: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StatePayload {
    state: HerdrState,
    message: Option<String>,
}

#[derive(Debug, Default)]
struct PendingReports {
    last_requested_state: Option<StatePayload>,
    pending_state: Option<StatePayload>,
    pending_session: Option<HerdrSessionInfo>,
    current_session: Option<HerdrSessionInfo>,
    any_reported: bool,
    closed: bool,
}

struct HerdrShared {
    env: HerdrEnv,
    report_timeout: Duration,
    release_timeout: Duration,
    seq: AtomicU64,
    pending: Mutex<PendingReports>,
    notify: Notify,
}

impl HerdrShared {
    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    fn lock_pending(&self) -> MutexGuard<'_, PendingReports> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn report_state(&self, state: HerdrState, message: Option<String>) {
        let payload = StatePayload {
            state,
            message: message.and_then(sanitize_message),
        };
        let mut pending = self.lock_pending();
        if pending.closed || pending.last_requested_state.as_ref() == Some(&payload) {
            return;
        }
        pending.last_requested_state = Some(payload.clone());
        pending.pending_state = Some(payload);
        pending.any_reported = true;
        drop(pending);
        self.notify.notify_one();
    }

    fn report_session(&self, session: HerdrSessionInfo) {
        let mut pending = self.lock_pending();
        if pending.closed {
            return;
        }
        pending.current_session = Some(session.clone());
        pending.pending_session = Some(session);
        pending.any_reported = true;
        drop(pending);
        self.notify.notify_one();
    }

    fn clear_session(&self) {
        let mut pending = self.lock_pending();
        if pending.closed {
            return;
        }
        pending.current_session = None;
        pending.pending_session = None;
    }
}

/// Cheap clonable handle for submitting non-blocking Herdr status updates.
#[derive(Clone, Default)]
pub(crate) struct HerdrHandle {
    shared: Option<Arc<HerdrShared>>,
}

impl HerdrHandle {
    /// Returns a no-op handle for callers outside Herdr or tests.
    pub(crate) fn disabled() -> Self {
        Self { shared: None }
    }

    /// Queues the latest lifecycle state for asynchronous delivery.
    ///
    /// Duplicate consecutive `(state, message)` pairs are ignored, and rapid
    /// transitions while a prior report is in flight coalesce so only the
    /// newest state is delivered.
    pub(crate) fn report_state(&self, state: HerdrState, message: Option<String>) {
        if let Some(shared) = &self.shared {
            shared.report_state(state, message);
        }
    }

    /// Queues session identity and optional resume command metadata.
    pub(crate) fn report_session(&self, session: HerdrSessionInfo) {
        if let Some(shared) = &self.shared {
            shared.report_session(session);
        }
    }

    /// Clears cached session metadata (for example when switching to a fresh
    /// unsaved session or returning to the session picker).
    pub(crate) fn clear_session(&self) {
        if let Some(shared) = &self.shared {
            shared.clear_session();
        }
    }
}

struct HerdrWorker {
    shared: Arc<HerdrShared>,
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

/// Owns the background Herdr reporting task and releases the pane on exit.
pub(crate) struct HerdrReporter {
    worker: Option<HerdrWorker>,
}

impl HerdrReporter {
    /// Creates a reporter enabled when Merry is running inside a Herdr pane.
    pub(crate) fn from_env() -> Self {
        Self::with_env(
            HerdrEnv::from_env(),
            DEFAULT_REPORT_TIMEOUT,
            DEFAULT_RELEASE_TIMEOUT,
        )
    }

    /// Creates a reporter with explicit Herdr environment and timeouts.
    pub(crate) fn with_env(
        env: Option<HerdrEnv>,
        report_timeout: Duration,
        release_timeout: Duration,
    ) -> Self {
        let Some(env) = env else {
            return Self { worker: None };
        };
        let shared = Arc::new(HerdrShared {
            env,
            report_timeout,
            release_timeout,
            seq: AtomicU64::new(1),
            pending: Mutex::new(PendingReports::default()),
            notify: Notify::new(),
        });
        let cancel = CancellationToken::new();
        let worker_shared = Arc::clone(&shared);
        let worker_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            run_worker(worker_shared, worker_cancel).await;
        });
        Self {
            worker: Some(HerdrWorker {
                shared,
                cancel,
                handle,
            }),
        }
    }

    /// Returns a clonable handle to enqueue state and session updates.
    pub(crate) fn handle(&self) -> HerdrHandle {
        HerdrHandle {
            shared: self
                .worker
                .as_ref()
                .map(|worker| Arc::clone(&worker.shared)),
        }
    }

    /// Queues a lifecycle state update.
    pub(crate) fn report_state(&self, state: HerdrState, message: Option<String>) {
        if let Some(worker) = &self.worker {
            worker.shared.report_state(state, message);
        }
    }

    /// Queues a session metadata / resume-command update.
    pub(crate) fn report_session(&self, session: HerdrSessionInfo) {
        if let Some(worker) = &self.worker {
            worker.shared.report_session(session);
        }
    }

    /// Clears cached session metadata.
    pub(crate) fn clear_session(&self) {
        if let Some(worker) = &self.worker {
            worker.shared.clear_session();
        }
    }

    /// Stops background reporting and releases the Herdr pane before exit.
    ///
    /// Bounded by short timeouts so shutdown never hangs if Herdr is slow or
    /// unreachable. Skips invoking `release-agent` if no state or session was
    /// ever reported during this process lifetime.
    pub(crate) async fn release(mut self) {
        let Some(worker) = self.worker.take() else {
            return;
        };
        let should_release = {
            let mut pending = worker.shared.lock_pending();
            pending.closed = true;
            pending.pending_state = None;
            pending.pending_session = None;
            pending.any_reported
        };
        worker.cancel.cancel();
        worker.shared.notify.notify_one();
        let _ = tokio::time::timeout(worker.shared.release_timeout, worker.handle).await;

        if !should_release {
            return;
        }
        let seq = worker.shared.next_seq();
        let argv = build_release_agent_argv(&worker.shared.env.pane_id, seq);
        let release_cancel = CancellationToken::new();
        run_herdr_command(
            &worker.shared.env,
            &argv,
            worker.shared.release_timeout,
            &release_cancel,
        )
        .await;
    }
}

impl Drop for HerdrReporter {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.shared.lock_pending().closed = true;
            worker.cancel.cancel();
            worker.shared.notify.notify_one();
        }
    }
}

async fn run_worker(shared: Arc<HerdrShared>, cancel: CancellationToken) {
    loop {
        let next_session = {
            let mut pending = shared.lock_pending();
            if pending.closed || cancel.is_cancelled() {
                return;
            }
            pending.pending_session.take()
        };
        if let Some(session) = next_session {
            let seq = shared.next_seq();
            let argv = build_report_agent_session_argv(&shared.env.pane_id, seq, &session);
            run_herdr_command(&shared.env, &argv, shared.report_timeout, &cancel).await;
            continue;
        }

        let (next_state, current_session) = {
            let mut pending = shared.lock_pending();
            if pending.closed || cancel.is_cancelled() {
                return;
            }
            (
                pending.pending_state.take(),
                pending.current_session.clone(),
            )
        };
        if let Some(state) = next_state {
            let seq = shared.next_seq();
            let argv =
                build_report_agent_argv(&shared.env.pane_id, seq, &state, current_session.as_ref());
            run_herdr_command(&shared.env, &argv, shared.report_timeout, &cancel).await;
            continue;
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            () = shared.notify.notified() => {}
        }
    }
}

async fn run_herdr_command(
    env: &HerdrEnv,
    argv: &[OsString],
    timeout: Duration,
    cancel: &CancellationToken,
) {
    let mut command = Command::new(&env.bin_path);
    command
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::debug!(
                bin = %env.bin_path.display(),
                error = %error,
                "failed to spawn Herdr binary; ignoring report"
            );
            return;
        }
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        result = tokio::time::timeout(timeout, child.wait()) => {
            match result {
                Ok(Ok(status)) if !status.success() => {
                    tracing::debug!(
                        status = ?status.code(),
                        "Herdr report command exited with non-zero status"
                    );
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::debug!(error = %error, "failed waiting for Herdr report command");
                }
                Err(_) => {
                    tracing::debug!(
                        timeout_ms = timeout.as_millis(),
                        "Herdr report command timed out"
                    );
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                }
            }
        }
    }
}

/// Builds the restart command line Herdr uses to reopen a saved Merry TUI
/// session in the same pane.
fn build_tui_resume_argv(explicit_flags: ExplicitCliFlags, session_id: &SessionId) -> Vec<String> {
    let mut argv = vec!["merry".to_owned()];
    push_value_enum_flag(&mut argv, "--sandbox", explicit_flags.sandbox);
    push_value_enum_flag(
        &mut argv,
        "--permission-mode",
        explicit_flags.permission_mode,
    );
    push_value_enum_flag(&mut argv, "--auto-fallback", explicit_flags.auto_fallback);
    argv.push("resume".to_owned());
    argv.push(session_id.as_str().to_owned());
    argv
}

fn push_value_enum_flag<T: ValueEnum>(argv: &mut Vec<String>, flag: &str, value: Option<T>) {
    if let Some(possible) = value.and_then(|v| v.to_possible_value()) {
        argv.push(flag.to_owned());
        argv.push(possible.get_name().to_owned());
    }
}

/// Formats a concise single-line permission approval summary for Herdr's
/// `--message` flag.
pub(crate) fn format_permission_blocked_message(command: &str) -> String {
    let compact = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return "Waiting for permission approval".to_owned();
    }
    sanitize_message(format!("Approval needed: {compact}"))
        .unwrap_or_else(|| "Waiting for permission approval".to_owned())
}

fn sanitize_message(raw: String) -> Option<String> {
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return None;
    }
    if compact.chars().count() <= MAX_MESSAGE_CHARS {
        return Some(compact);
    }
    let mut truncated = compact
        .chars()
        .take(MAX_MESSAGE_CHARS.saturating_sub(3))
        .collect::<String>();
    truncated.push_str("...");
    Some(truncated)
}

fn base_pane_argv(subcommand: &str, pane_id: &str, seq: u64) -> Vec<OsString> {
    [
        "pane",
        subcommand,
        pane_id,
        "--source",
        HERDR_SOURCE,
        "--agent",
        HERDR_AGENT,
        "--seq",
    ]
    .into_iter()
    .map(OsString::from)
    .chain(std::iter::once(OsString::from(seq.to_string())))
    .collect()
}

fn build_report_agent_argv(
    pane_id: &str,
    seq: u64,
    state: &StatePayload,
    session: Option<&HerdrSessionInfo>,
) -> Vec<OsString> {
    let mut argv = base_pane_argv("report-agent", pane_id, seq);
    argv.push(OsString::from("--state"));
    argv.push(OsString::from(state.state.as_str()));
    if let Some(message) = &state.message {
        argv.push(OsString::from("--message"));
        argv.push(OsString::from(message));
    }
    if let Some(session) = session {
        append_session_args(&mut argv, session);
    }
    argv
}

fn build_report_agent_session_argv(
    pane_id: &str,
    seq: u64,
    session: &HerdrSessionInfo,
) -> Vec<OsString> {
    let mut argv = base_pane_argv("report-agent-session", pane_id, seq);
    argv.push(OsString::from("--session-start-source"));
    argv.push(OsString::from(session.start_source.as_str()));
    append_session_args(&mut argv, session);
    argv
}

fn build_release_agent_argv(pane_id: &str, seq: u64) -> Vec<OsString> {
    base_pane_argv("release-agent", pane_id, seq)
}

fn append_session_args(argv: &mut Vec<OsString>, session: &HerdrSessionInfo) {
    argv.push(OsString::from("--agent-session-id"));
    argv.push(OsString::from(&session.session_id));
    argv.push(OsString::from("--agent-session-path"));
    argv.push(session.session_path.as_os_str().to_os_string());
    if !session.resume_argv.is_empty() {
        argv.push(OsString::from("--"));
        argv.extend(session.resume_argv.iter().map(OsString::from));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, CliCommand};
    use crate::coding::{AutoFallback, PermissionMode, SandboxMode};
    use clap::Parser;
    #[cfg(unix)]
    use std::path::Path;

    #[cfg(unix)]
    fn write_fake_herdr_script(dir: &Path, log_path: &Path, delay_secs: Option<&str>) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let bin_path = dir.join("fake-herdr.sh");
        let sleep_line = delay_secs
            .map(|secs| format!("sleep {secs}\n"))
            .unwrap_or_default();
        let script = format!(
            "#!/bin/sh\n{sleep_line}printf '%s\\n' \"$*\" >> '{}'\n",
            log_path.display()
        );
        std::fs::write(&bin_path, script).expect("write script");
        let mut perms = std::fs::metadata(&bin_path)
            .expect("metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin_path, perms).expect("chmod");
        bin_path
    }

    #[cfg(unix)]
    async fn wait_for_log_match(log_path: &Path, predicate: impl Fn(&str) -> bool) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(content) = std::fs::read_to_string(log_path)
                && predicate(&content)
            {
                return content;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for expected Herdr log in {}",
                log_path.display()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn env_detection_requires_herdr_env_one_pane_id_and_bin_path() {
        assert!(
            HerdrEnv::from_vars(None, Some(OsStr::new("p1")), Some(OsStr::new("/bin/h"))).is_none()
        );
        assert!(
            HerdrEnv::from_vars(
                Some(OsStr::new("0")),
                Some(OsStr::new("p1")),
                Some(OsStr::new("/bin/h"))
            )
            .is_none()
        );
        assert!(
            HerdrEnv::from_vars(
                Some(OsStr::new("1")),
                Some(OsStr::new("   ")),
                Some(OsStr::new("/bin/h"))
            )
            .is_none()
        );
        assert!(
            HerdrEnv::from_vars(
                Some(OsStr::new("1")),
                Some(OsStr::new("p1")),
                Some(OsStr::new(""))
            )
            .is_none()
        );
        let detected = HerdrEnv::from_vars(
            Some(OsStr::new("1")),
            Some(OsStr::new("pane-42")),
            Some(OsStr::new("/usr/local/bin/herdr")),
        )
        .expect("valid env should be detected");
        assert_eq!(detected.pane_id, "pane-42");
        assert_eq!(detected.bin_path, PathBuf::from("/usr/local/bin/herdr"));
    }

    #[test]
    fn tui_resume_argv_preserves_explicit_flags_and_round_trips_cli() {
        let session_id = SessionId::new("sess-123").expect("valid session id");
        let flags = ExplicitCliFlags {
            sandbox: Some(SandboxMode::Off),
            permission_mode: Some(PermissionMode::Auto),
            auto_fallback: Some(AutoFallback::Deny),
        };
        let argv = build_tui_resume_argv(flags, &session_id);
        assert_eq!(
            argv,
            vec![
                "merry",
                "--sandbox",
                "off",
                "--permission-mode",
                "auto",
                "--auto-fallback",
                "deny",
                "resume",
                "sess-123",
            ]
        );
        let parsed = Cli::try_parse_from(&argv).expect("resume argv should parse cleanly");
        assert_eq!(parsed.sandbox_mode(), SandboxMode::Off);
        assert_eq!(parsed.permission_mode(), PermissionMode::Auto);
        assert_eq!(parsed.auto_fallback(), AutoFallback::Deny);
        match parsed.command {
            Some(CliCommand::Resume(args)) => {
                assert_eq!(args.session_id.as_deref(), Some("sess-123"));
            }
            other => panic!("expected Resume subcommand, got {other:?}"),
        }
    }

    #[test]
    fn report_and_release_argv_match_herdr_contract() {
        let session_id = SessionId::new("sess-abc").expect("valid session id");
        let session = HerdrSessionInfo::for_tui(
            &session_id,
            PathBuf::from("/tmp/sessions/sess-abc"),
            HerdrSessionStartSource::Startup,
            ExplicitCliFlags::default(),
        );
        let state_argv = build_report_agent_argv(
            "pane-1",
            7,
            &StatePayload {
                state: HerdrState::Blocked,
                message: Some("Approval needed: cargo test".to_owned()),
            },
            Some(&session),
        )
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
        assert_eq!(
            state_argv,
            vec![
                "pane",
                "report-agent",
                "pane-1",
                "--source",
                "merry",
                "--agent",
                "merry",
                "--seq",
                "7",
                "--state",
                "blocked",
                "--message",
                "Approval needed: cargo test",
                "--agent-session-id",
                "sess-abc",
                "--agent-session-path",
                "/tmp/sessions/sess-abc",
                "--",
                "merry",
                "resume",
                "sess-abc",
            ]
        );

        let session_argv = build_report_agent_session_argv("pane-1", 8, &session)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            session_argv,
            vec![
                "pane",
                "report-agent-session",
                "pane-1",
                "--source",
                "merry",
                "--agent",
                "merry",
                "--seq",
                "8",
                "--session-start-source",
                "startup",
                "--agent-session-id",
                "sess-abc",
                "--agent-session-path",
                "/tmp/sessions/sess-abc",
                "--",
                "merry",
                "resume",
                "sess-abc",
            ]
        );

        let release_argv = build_release_agent_argv("pane-1", 9)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            release_argv,
            vec![
                "pane",
                "release-agent",
                "pane-1",
                "--source",
                "merry",
                "--agent",
                "merry",
                "--seq",
                "9",
            ]
        );
    }

    #[test]
    fn permission_blocked_message_sanitizes_and_truncates() {
        assert_eq!(
            format_permission_blocked_message("   \n\t "),
            "Waiting for permission approval"
        );
        assert_eq!(
            format_permission_blocked_message("git\nstatus   --short"),
            "Approval needed: git status --short"
        );
        let long = "x".repeat(200);
        let formatted = format_permission_blocked_message(&long);
        assert_eq!(formatted.chars().count(), MAX_MESSAGE_CHARS);
        assert!(formatted.ends_with("..."));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reporter_coalesces_intermediate_states_and_releases_on_exit() {
        let temp = tempfile::tempdir().expect("tempdir");
        let log_path = temp.path().join("herdr.log");
        let bin_path = write_fake_herdr_script(temp.path(), &log_path, Some("0.08"));

        let reporter = HerdrReporter::with_env(
            Some(HerdrEnv {
                pane_id: "pane-test".to_owned(),
                bin_path,
            }),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        let session_id = SessionId::new("sess-live").expect("valid session id");
        // While report-agent-session is in flight (80ms), queue Working -> Idle -> Blocked;
        // only the latest state (Blocked) should be delivered after session completes.
        reporter.report_session(HerdrSessionInfo::for_tui(
            &session_id,
            temp.path().join("sess-live"),
            HerdrSessionStartSource::Startup,
            ExplicitCliFlags::default(),
        ));
        reporter.report_state(HerdrState::Working, None);
        reporter.report_state(HerdrState::Idle, None);
        reporter.report_state(
            HerdrState::Blocked,
            Some("Approval needed: rm -rf build".to_owned()),
        );
        wait_for_log_match(&log_path, |log| log.contains("--state blocked")).await;
        reporter.release().await;

        let log = std::fs::read_to_string(&log_path).expect("log file should exist");
        let lines = log.lines().collect::<Vec<_>>();
        assert!(
            lines.iter().any(|line| line.starts_with(
                "pane report-agent-session pane-test --source merry --agent merry --seq "
            )),
            "expected session report in log:\n{log}"
        );
        assert!(
            !log.contains("--state working") && !log.contains("--state idle"),
            "intermediate queued states should coalesce into latest state:\n{log}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("--state blocked") && line.contains("Approval needed:")),
            "expected final blocked state in log:\n{log}"
        );
        assert!(
            lines
                .last()
                .is_some_and(|line| line.starts_with("pane release-agent pane-test --source merry")),
            "expected release-agent as final call in log:\n{log}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn release_skips_spawning_when_nothing_was_reported() {
        let temp = tempfile::tempdir().expect("tempdir");
        let log_path = temp.path().join("herdr-unused.log");
        let bin_path = write_fake_herdr_script(temp.path(), &log_path, None);

        let reporter = HerdrReporter::with_env(
            Some(HerdrEnv {
                pane_id: "pane-unused".to_owned(),
                bin_path,
            }),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        reporter.release().await;

        assert!(
            !log_path.exists(),
            "release should not spawn Herdr when no state or session was reported"
        );
    }
}
