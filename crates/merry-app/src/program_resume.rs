//! Terminal-native OSC 7577 Program Resume Protocol reporting.
//!
//! When a supporting terminal or multiplexer (such as Herdr or Rex) provides a
//! per-PTY secret in `OSC7577_TOKEN`, Merry emits signed `ESC ] 7577 ; ... ESC \`
//! resume records (`pid`, `time`, base64-encoded `argv` and optional `cwd`, plus
//! `mac = sha256(body + ":" + token)`) so server restarts or reboots can reopen
//! Merry into the active workspace and session.
//!
//! Outside OSC 7577 terminals (or when `TERM=dumb`), all operations are
//! zero-cost no-ops. Per the specification, `clear=1` is emitted only on
//! voluntary session clears or user-initiated exits—never on `SIGTERM`,
//! `SIGHUP`, or terminal disconnect—and `OSC7577_TOKEN` is stripped from
//! workspace child processes so tool commands cannot spoof Merry's resume state.

use crate::coding::TuiFlagOverrides;
use crate::program_status::{is_term_supported, is_terminal_env_supported};
use base64::Engine as _;
use merry::events::SessionId;
use sha2::{Digest, Sha256};
use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Per-PTY authentication token injected by OSC 7577-capable terminals.
pub const OSC7577_TOKEN_ENV_VAR: &str = "OSC7577_TOKEN";

/// Environment variables stripped from workspace child processes so tool
/// commands cannot spoof or overwrite Merry's OSC 7577 resume record.
pub const OSC7577_ISOLATED_ENV_VARS: [&str; 1] = [OSC7577_TOKEN_ENV_VAR];

const MAX_ARGV_LEN: usize = 64;
const MAX_TOKEN_BYTES: usize = 512;
const MAX_OSC_PAYLOAD_BYTES: usize = 8192;

/// Builds the base `merry` command line preserving explicit TUI flags
/// (`--sandbox`, `--permission-mode`, `--auto-fallback`).
#[must_use]
pub fn build_tui_launch_argv(explicit_flags: TuiFlagOverrides) -> Vec<String> {
    let mut argv = vec!["merry".to_owned()];
    push_flag_value(
        &mut argv,
        "--sandbox",
        explicit_flags
            .sandbox
            .map(crate::coding::SandboxMode::as_str),
    );
    push_flag_value(
        &mut argv,
        "--permission-mode",
        explicit_flags
            .permission_mode
            .map(crate::coding::PermissionMode::as_str),
    );
    push_flag_value(
        &mut argv,
        "--auto-fallback",
        explicit_flags
            .auto_fallback
            .map(crate::coding::AutoFallback::as_str),
    );
    argv
}

/// Builds the restart command line terminals use via OSC 7577 to reopen a
/// saved Merry TUI session in the same pane.
#[must_use]
pub fn build_tui_resume_argv(
    explicit_flags: TuiFlagOverrides,
    session_id: &SessionId,
) -> Vec<String> {
    let mut argv = build_tui_launch_argv(explicit_flags);
    argv.push("resume".to_owned());
    argv.push(session_id.as_str().to_owned());
    argv
}

fn push_flag_value(argv: &mut Vec<String>, flag: &str, value: Option<&str>) {
    if let Some(value) = value {
        argv.push(flag.to_owned());
        argv.push(value.to_owned());
    }
}

/// Normalized OSC 7577 resume record describing how to restore Merry's active
/// interactive session after a terminal server restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramResumeReport {
    argv: Vec<String>,
    cwd: Option<PathBuf>,
}

impl ProgramResumeReport {
    /// Creates a resume report for a fresh, unsaved Merry TUI session in
    /// `workspace_root`.
    #[must_use]
    pub fn for_tui_new(explicit_flags: TuiFlagOverrides, workspace_root: &Path) -> Self {
        Self {
            argv: build_tui_launch_argv(explicit_flags),
            cwd: normalized_cwd(workspace_root),
        }
    }

    /// Creates a resume report for a persisted Merry TUI session in
    /// `workspace_root`.
    #[must_use]
    pub fn for_tui_session(
        explicit_flags: TuiFlagOverrides,
        session_id: &SessionId,
        workspace_root: &Path,
    ) -> Self {
        Self {
            argv: build_tui_resume_argv(explicit_flags, session_id),
            cwd: normalized_cwd(workspace_root),
        }
    }

    /// Returns the restart argument vector.
    #[must_use]
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    /// Returns the optional absolute working directory.
    #[must_use]
    pub fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }
}

fn normalized_cwd(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let text = path.to_str()?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    Some(path.to_path_buf())
}

fn parse_token(raw: Option<&OsStr>) -> Option<String> {
    let token = raw?.to_str()?;
    if token.is_empty()
        || token.len() > MAX_TOKEN_BYTES
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b':')
    {
        return None;
    }
    Some(token.to_owned())
}

fn compute_mac_hex(body: &str, token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn format_osc7577_report(
    pid: u32,
    unix_secs: u64,
    report: &ProgramResumeReport,
    token: &str,
) -> Option<String> {
    if report.argv.is_empty()
        || report.argv.len() > MAX_ARGV_LEN
        || report.argv[0].is_empty()
        || report
            .argv
            .iter()
            .any(|arg| arg.chars().any(char::is_control))
    {
        return None;
    }
    let mut body = format!("pid={pid}:time={unix_secs}:argv=");
    for (idx, arg) in report.argv.iter().enumerate() {
        if idx > 0 {
            body.push(',');
        }
        base64::engine::general_purpose::STANDARD.encode_string(arg.as_bytes(), &mut body);
    }
    if let Some(cwd) = report.cwd.as_deref().and_then(normalized_cwd)
        && let Some(cwd_str) = cwd.to_str()
    {
        body.push_str(":cwd=");
        base64::engine::general_purpose::STANDARD.encode_string(cwd_str.as_bytes(), &mut body);
    }
    let mac = compute_mac_hex(&body, token);
    let sequence = format!("\x1b]7577;{body}:mac={mac}\x1b\\");
    (sequence.len() <= MAX_OSC_PAYLOAD_BYTES).then_some(sequence)
}

fn format_osc7577_clear(pid: u32, unix_secs: u64, token: &str) -> String {
    let body = format!("pid={pid}:time={unix_secs}:clear=1");
    let mac = compute_mac_hex(&body, token);
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn write_sequence(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes)?;
    writer.flush()
}

/// Stateful OSC 7577 emitter owned by a single interactive terminal session.
///
/// Deduplicates consecutive identical resume records and tracks whether any
/// record was emitted so voluntary clears only emit `clear=1` when needed.
pub struct ProgramResumeTracker {
    token: Option<String>,
    last_report: Option<ProgramResumeReport>,
    any_emitted: bool,
}

impl ProgramResumeTracker {
    /// Creates a disabled tracker that emits nothing (used by virtual terminal
    /// sessions and headless tests).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            token: None,
            last_report: None,
            any_emitted: false,
        }
    }

    /// Creates a tracker for an interactive stdio TUI session from process
    /// environment variables (`TERM` and `OSC7577_TOKEN`).
    #[must_use]
    pub fn for_tui_from_env() -> Self {
        if !is_terminal_env_supported() {
            return Self::disabled();
        }
        Self::from_vars(None, env::var_os(OSC7577_TOKEN_ENV_VAR).as_deref())
    }

    /// Creates a tracker from explicit `TERM` and `OSC7577_TOKEN` values.
    #[must_use]
    pub fn from_vars(term: Option<&str>, token: Option<&OsStr>) -> Self {
        if !is_term_supported(term) {
            return Self::disabled();
        }
        Self {
            token: parse_token(token),
            last_report: None,
            any_emitted: false,
        }
    }

    /// Emits a signed OSC 7577 resume record if enabled and different from the
    /// previously emitted record.
    pub fn report(&mut self, writer: &mut impl Write, report: ProgramResumeReport) {
        self.report_at(writer, report, std::process::id(), current_unix_secs());
    }

    /// Emits a signed OSC 7577 `clear=1` record if a resume record was
    /// previously emitted.
    ///
    /// Call only on voluntary user exit or when transitioning out of a
    /// resumable session—never on `SIGTERM`, `SIGHUP`, or terminal disconnect.
    pub fn clear(&mut self, writer: &mut impl Write) {
        self.clear_at(writer, std::process::id(), current_unix_secs());
    }

    fn report_at(
        &mut self,
        writer: &mut impl Write,
        report: ProgramResumeReport,
        pid: u32,
        unix_secs: u64,
    ) {
        let Some(token) = self.token.as_deref() else {
            return;
        };
        if self.last_report.as_ref() == Some(&report) {
            return;
        }
        let Some(sequence) = format_osc7577_report(pid, unix_secs, &report, token) else {
            return;
        };
        if write_sequence(writer, sequence.as_bytes()).is_ok() {
            self.last_report = Some(report);
            self.any_emitted = true;
        }
    }

    fn clear_at(&mut self, writer: &mut impl Write, pid: u32, unix_secs: u64) {
        let Some(token) = self.token.as_deref() else {
            return;
        };
        if !self.any_emitted {
            return;
        }
        let sequence = format_osc7577_clear(pid, unix_secs, token);
        let _ = write_sequence(writer, sequence.as_bytes());
        self.last_report = None;
        self.any_emitted = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::{AutoFallback, PermissionMode, SandboxMode};

    fn abs_test_path(suffix: &str) -> PathBuf {
        #[cfg(windows)]
        {
            PathBuf::from(format!(r"C:\{suffix}"))
        }
        #[cfg(not(windows))]
        {
            PathBuf::from(format!("/{suffix}"))
        }
    }

    #[test]
    fn formats_signed_report_and_clear_per_osc7577_spec() {
        let token = "deadbeef0123456789abcdef";
        let session_id = SessionId::new("sess-42").expect("valid session id");
        let workspace = abs_test_path("repo");
        let flags = TuiFlagOverrides {
            sandbox: Some(SandboxMode::Off),
            permission_mode: Some(PermissionMode::Auto),
            auto_fallback: Some(AutoFallback::Ask),
        };
        let report = ProgramResumeReport::for_tui_session(flags, &session_id, &workspace);
        let seq = format_osc7577_report(1234, 1_700_000_000, &report, token)
            .expect("valid report should format");

        let expected_argv = [
            "merry",
            "--sandbox",
            "off",
            "--permission-mode",
            "auto",
            "--auto-fallback",
            "ask",
            "resume",
            "sess-42",
        ]
        .into_iter()
        .map(|arg| base64::engine::general_purpose::STANDARD.encode(arg))
        .collect::<Vec<_>>()
        .join(",");
        let expected_cwd = base64::engine::general_purpose::STANDARD
            .encode(workspace.to_str().expect("utf8 path"));
        let expected_body =
            format!("pid=1234:time=1700000000:argv={expected_argv}:cwd={expected_cwd}");
        let expected_mac = compute_mac_hex(&expected_body, token);
        assert_eq!(expected_mac.len(), 64);
        assert!(
            expected_mac
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        assert_eq!(
            seq,
            format!("\x1b]7577;{expected_body}:mac={expected_mac}\x1b\\")
        );

        let clear = format_osc7577_clear(1234, 1_700_000_005, token);
        let clear_body = "pid=1234:time=1700000005:clear=1";
        let clear_mac = compute_mac_hex(clear_body, token);
        assert_eq!(
            clear,
            format!("\x1b]7577;{clear_body}:mac={clear_mac}\x1b\\")
        );
    }

    #[test]
    fn tracker_deduplicates_reports_upgrades_new_to_session_and_clears_once() {
        let mut out = Vec::new();
        let mut tracker =
            ProgramResumeTracker::from_vars(Some("xterm-ghostty"), Some(OsStr::new("tok123")));

        // Clearing before any report is a no-op.
        tracker.clear_at(&mut out, 100, 10);
        assert!(out.is_empty());

        let workspace = abs_test_path("work/project");
        let fresh = ProgramResumeReport::for_tui_new(TuiFlagOverrides::default(), &workspace);
        tracker.report_at(&mut out, fresh.clone(), 100, 11);
        // Duplicate report must be suppressed.
        tracker.report_at(&mut out, fresh, 100, 12);

        let session_id = SessionId::new("sess-1").expect("valid session id");
        let saved = ProgramResumeReport::for_tui_session(
            TuiFlagOverrides::default(),
            &session_id,
            &workspace,
        );
        tracker.report_at(&mut out, saved.clone(), 100, 13);
        tracker.report_at(&mut out, saved, 100, 14);

        tracker.clear_at(&mut out, 100, 15);
        // Repeated clear must be suppressed.
        tracker.clear_at(&mut out, 100, 16);

        let emitted = String::from_utf8(out).expect("utf8");
        let records = emitted
            .split("\x1b\\")
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(
            records.len(),
            3,
            "expected fresh + saved + clear, got {records:?}"
        );
        assert!(records[0].starts_with("\x1b]7577;pid=100:time=11:argv="));
        assert!(records[1].starts_with("\x1b]7577;pid=100:time=13:argv="));
        assert!(records[2].starts_with("\x1b]7577;pid=100:time=15:clear=1:mac="));
    }

    #[test]
    fn rejects_invalid_tokens_dumb_term_and_malformed_inputs() {
        let workspace = abs_test_path("work");
        let report = ProgramResumeReport::for_tui_new(TuiFlagOverrides::default(), &workspace);

        for (term, token) in [
            (Some("dumb"), Some("validtoken")),
            (Some("xterm-256color"), None),
            (Some("xterm-256color"), Some("")),
            (Some("xterm-256color"), Some("bad:token")),
            (Some("xterm-256color"), Some("bad token")),
            (Some("xterm-256color"), Some("bad\x1btoken")),
        ] {
            let mut out = Vec::new();
            let mut tracker = ProgramResumeTracker::from_vars(term, token.map(OsStr::new));
            tracker.report_at(&mut out, report.clone(), 1, 1);
            tracker.clear_at(&mut out, 1, 2);
            assert!(
                out.is_empty(),
                "expected no output for ({term:?}, {token:?})"
            );
        }

        // Relative cwd is omitted rather than emitted.
        let relative =
            ProgramResumeReport::for_tui_new(TuiFlagOverrides::default(), Path::new("rel/dir"));
        assert!(relative.cwd().is_none());
        let formatted = format_osc7577_report(1, 1, &relative, "tok").expect("formats without cwd");
        assert!(!formatted.contains(":cwd="));

        // Control chars in argv are rejected.
        let bad_argv = ProgramResumeReport {
            argv: vec!["merry".to_owned(), "bad\narg".to_owned()],
            cwd: None,
        };
        assert!(format_osc7577_report(1, 1, &bad_argv, "tok").is_none());
    }
}
