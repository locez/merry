//! Terminal-native OSC 7501 Program Status Protocol reporting.
//!
//! Emits standard `ESC ] 7501 ; ... ESC \` status updates (`idle`, `working`,
//! `done`, `blocked`, `error`, and `clear`) so terminals and workspace managers
//! such as Ghostty and RootShell's Agent Inbox can track Merry's live state
//! across local shells, SSH, and containers without screen scraping.
//!
//! Terminals that do not recognize OSC 7501 ignore unknown OSC sequences
//! safely. Reporting is disabled automatically when `TERM=dumb` or, for
//! headless runs, when `stderr` is not attached to a terminal.

use base64::Engine as _;
use std::env;
use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Mutex, PoisonError};

const APP_NAME: &str = "merry";
const MAX_MESSAGE_BYTES: usize = 240;

/// What kind of user input a `blocked` program status is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramStatusKind {
    /// Approval to run an action, trust a workspace, or accept a plan.
    Permission,
    /// Credentials, API keys, or initial provider setup.
    Auth,
}

impl ProgramStatusKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Auth => "auth",
        }
    }
}

/// Semantic lifecycle state defined by OSC 7501.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgramStatusState {
    Idle,
    Working,
    Done,
    Blocked { kind: ProgramStatusKind },
    Error,
}

impl ProgramStatusState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Done => "done",
            Self::Blocked { .. } => "blocked",
            Self::Error => "error",
        }
    }

    const fn blocked_kind(self) -> Option<ProgramStatusKind> {
        match self {
            Self::Blocked { kind } => Some(kind),
            Self::Idle | Self::Working | Self::Done | Self::Error => None,
        }
    }
}

/// Normalized OSC 7501 status report for Merry's root pane record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatusReport {
    state: ProgramStatusState,
    message: Option<String>,
}

impl ProgramStatusReport {
    /// Creates an `idle` report indicating Merry is ready for the next input.
    #[must_use]
    pub fn idle() -> Self {
        Self {
            state: ProgramStatusState::Idle,
            message: None,
        }
    }

    /// Creates a `working` report indicating Merry is actively running a turn.
    #[must_use]
    pub fn working() -> Self {
        Self {
            state: ProgramStatusState::Working,
            message: None,
        }
    }

    /// Creates a `done` report indicating a turn completed cleanly.
    #[must_use]
    pub fn done() -> Self {
        Self {
            state: ProgramStatusState::Done,
            message: None,
        }
    }

    /// Creates a `blocked` report indicating Merry is waiting on user action.
    #[must_use]
    pub fn blocked(kind: ProgramStatusKind, message: &str) -> Self {
        Self {
            state: ProgramStatusState::Blocked { kind },
            message: sanitize_message(message),
        }
    }

    /// Creates an `error` report indicating the active run failed.
    #[must_use]
    pub fn error(message: &str) -> Self {
        Self {
            state: ProgramStatusState::Error,
            message: sanitize_message(message),
        }
    }
}

/// Formats a single OSC 7501 status report terminated with ST (`ESC \`).
fn format_osc7501_report(report: &ProgramStatusReport) -> String {
    let mut out = String::with_capacity(64);
    out.push_str("\x1b]7501;state=");
    out.push_str(report.state.as_str());
    if let Some(kind) = report.state.blocked_kind() {
        out.push_str(":kind=");
        out.push_str(kind.as_str());
    }
    out.push_str(":app=");
    out.push_str(APP_NAME);
    if let Some(message) = &report.message {
        out.push_str(":msg=");
        base64::engine::general_purpose::STANDARD.encode_string(message.as_bytes(), &mut out);
    }
    out.push_str("\x1b\\");
    out
}

/// Formats an OSC 7501 `clear` command that removes active pane records.
const fn format_osc7501_clear() -> &'static str {
    "\x1b]7501;state=clear\x1b\\"
}

/// Returns whether the current `TERM` environment variable supports OSC
/// sequences (disabled for `TERM=dumb`).
pub(crate) fn is_terminal_env_supported() -> bool {
    is_term_supported(env::var("TERM").ok().as_deref())
}

pub(crate) fn is_term_supported(term: Option<&str>) -> bool {
    !term.is_some_and(|value| value.trim().eq_ignore_ascii_case("dumb"))
}

/// Formats a concise single-line permission approval summary for OSC 7501
/// `blocked` status messages.
#[must_use]
pub fn format_permission_blocked_message(command: &str) -> String {
    let Some(compact) = sanitize_message(command) else {
        return "Waiting for permission approval".to_owned();
    };
    sanitize_message(&format!("Approval needed: {compact}"))
        .unwrap_or_else(|| "Waiting for permission approval".to_owned())
}

/// Strips control characters, collapses whitespace into single spaces, and
/// truncates on a UTF-8 boundary so decoded `msg` text stays safe and compact.
fn sanitize_message(raw: &str) -> Option<String> {
    let mut cleaned = String::new();
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            pending_space = !cleaned.is_empty();
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if pending_space {
            cleaned.push(' ');
            pending_space = false;
        }
        cleaned.push(ch);
    }
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.len() <= MAX_MESSAGE_BYTES {
        return Some(cleaned);
    }
    let ellipsis = "...";
    let limit = MAX_MESSAGE_BYTES.saturating_sub(ellipsis.len());
    let mut end = 0;
    for (idx, ch) in cleaned.char_indices() {
        let next = idx + ch.len_utf8();
        if next > limit {
            break;
        }
        end = next;
    }
    cleaned.truncate(end);
    cleaned.push_str(ellipsis);
    Some(cleaned)
}

/// Stateful OSC 7501 emitter owned by a single terminal writer (such as the
/// interactive TUI terminal session).
///
/// Deduplicates consecutive identical reports and tracks whether anything was
/// emitted so teardown only sends `state=clear` when needed.
pub struct ProgramStatusTracker {
    enabled: bool,
    last_report: Option<ProgramStatusReport>,
    any_emitted: bool,
}

impl ProgramStatusTracker {
    /// Creates a tracker enabled according to the explicit flag.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last_report: None,
            any_emitted: false,
        }
    }

    /// Creates a tracker for an interactive TUI session from process env.
    pub fn for_tui_from_env() -> Self {
        Self::new(is_terminal_env_supported())
    }

    /// Emits `report` if enabled and different from the previous report.
    pub fn report(&mut self, writer: &mut impl Write, report: ProgramStatusReport) {
        if !self.enabled || self.last_report.as_ref() == Some(&report) {
            return;
        }
        let sequence = format_osc7501_report(&report);
        if write_sequence(writer, sequence.as_bytes()).is_ok() {
            self.last_report = Some(report);
            self.any_emitted = true;
        }
    }

    /// Emits `state=clear` if any report was previously emitted.
    pub fn clear(&mut self, writer: &mut impl Write) {
        if !self.enabled || !self.any_emitted {
            return;
        }
        let _ = write_sequence(writer, format_osc7501_clear().as_bytes());
        self.last_report = None;
        self.any_emitted = false;
    }

    /// Returns whether at least one report was emitted since creation or clear.
    const fn has_emitted(&self) -> bool {
        self.any_emitted
    }
}

fn write_sequence(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes)?;
    writer.flush()
}

struct SharedStatusSink {
    tracker: ProgramStatusTracker,
    writer: Box<dyn Write + Send>,
}

/// Cheap clonable OSC 7501 handle for headless runs where status updates come
/// from both the main task and background permission-review prompts.
#[derive(Clone, Default)]
pub struct ProgramStatusHandle {
    shared: Option<Arc<Mutex<SharedStatusSink>>>,
}

impl ProgramStatusHandle {
    /// Returns a no-op handle for non-TTY runs and tests.
    pub fn disabled() -> Self {
        Self { shared: None }
    }

    /// Creates a handle writing OSC 7501 to `stderr` only when `stderr` is a
    /// live terminal and `TERM` is not `dumb`.
    pub fn for_stderr_tty() -> Self {
        if !io::stderr().is_terminal() || !is_terminal_env_supported() {
            return Self::disabled();
        }
        Self::from_writer(io::stderr())
    }

    /// Creates a handle writing OSC 7501 sequences to a caller-provided writer.
    pub fn from_writer<W: Write + Send + 'static>(writer: W) -> Self {
        Self {
            shared: Some(Arc::new(Mutex::new(SharedStatusSink {
                tracker: ProgramStatusTracker::new(true),
                writer: Box::new(writer),
            }))),
        }
    }

    /// Creates an enabled handle and a shared capture buffer for tests.
    #[cfg(test)]
    pub fn for_test_capture() -> (Self, CaptureBuffer) {
        let buffer = CaptureBuffer::default();
        (Self::from_writer(buffer.clone()), buffer)
    }

    /// Emits a deduplicated OSC 7501 status report.
    pub fn report(&self, report: ProgramStatusReport) {
        let Some(shared) = &self.shared else {
            return;
        };
        let mut sink = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let SharedStatusSink { tracker, writer } = &mut *sink;
        tracker.report(writer, report);
    }

    /// Clears active pane status if any report was previously emitted.
    pub fn clear(&self) {
        let Some(shared) = &self.shared else {
            return;
        };
        let mut sink = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let SharedStatusSink { tracker, writer } = &mut *sink;
        tracker.clear(writer);
    }

    /// Returns whether this handle has emitted at least one status report.
    pub fn has_emitted(&self) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tracker
            .has_emitted()
    }
}

/// Thread-safe in-memory sink capturing emitted OSC 7501 bytes in tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub struct CaptureBuffer(Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl CaptureBuffer {
    pub fn snapshot(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone()).expect("OSC 7501 output must be UTF-8")
    }
}

#[cfg(test)]
impl Write for CaptureBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_states_kinds_and_base64_messages_per_osc7501_spec() {
        assert_eq!(
            format_osc7501_report(&ProgramStatusReport::idle()),
            "\x1b]7501;state=idle:app=merry\x1b\\"
        );
        assert_eq!(
            format_osc7501_report(&ProgramStatusReport::working()),
            "\x1b]7501;state=working:app=merry\x1b\\"
        );
        assert_eq!(
            format_osc7501_report(&ProgramStatusReport::done()),
            "\x1b]7501;state=done:app=merry\x1b\\"
        );

        let blocked = ProgramStatusReport::blocked(
            ProgramStatusKind::Permission,
            "Approval needed:\ncargo\ttest\x07\x1b",
        );
        let expected_msg =
            base64::engine::general_purpose::STANDARD.encode("Approval needed: cargo test");
        assert_eq!(
            format_osc7501_report(&blocked),
            format!("\x1b]7501;state=blocked:kind=permission:app=merry:msg={expected_msg}\x1b\\")
        );

        let auth =
            ProgramStatusReport::blocked(ProgramStatusKind::Auth, "Waiting for provider setup");
        let expected_auth =
            base64::engine::general_purpose::STANDARD.encode("Waiting for provider setup");
        assert_eq!(
            format_osc7501_report(&auth),
            format!("\x1b]7501;state=blocked:kind=auth:app=merry:msg={expected_auth}\x1b\\")
        );

        assert_eq!(format_osc7501_clear(), "\x1b]7501;state=clear\x1b\\");
    }

    #[test]
    fn message_sanitization_truncates_utf8_safely_within_spec_limits() {
        let long_cjk = "测试状态消息".repeat(40);
        let report = ProgramStatusReport::error(&long_cjk);
        let formatted = format_osc7501_report(&report);
        assert!(formatted.len() <= 4096);
        let msg_b64 = formatted
            .strip_prefix("\x1b]7501;state=error:app=merry:msg=")
            .and_then(|rest| rest.strip_suffix("\x1b\\"))
            .expect("error report should include base64 msg");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(msg_b64)
            .expect("valid base64");
        let text = String::from_utf8(decoded).expect("valid utf8");
        assert!(text.len() <= MAX_MESSAGE_BYTES);
        assert!(text.ends_with("..."));
        assert!(!text.chars().any(char::is_control));

        // Whitespace/control-only messages are omitted entirely.
        let empty = ProgramStatusReport::error(" \n\t\x1b\x07 ");
        assert_eq!(
            format_osc7501_report(&empty),
            "\x1b]7501;state=error:app=merry\x1b\\"
        );
    }

    #[test]
    fn tracker_deduplicates_reports_and_clears_only_after_emitting() {
        let mut out = Vec::new();
        let mut tracker = ProgramStatusTracker::new(true);

        // Clearing before anything was emitted is a no-op.
        tracker.clear(&mut out);
        assert!(out.is_empty());

        tracker.report(&mut out, ProgramStatusReport::working());
        tracker.report(&mut out, ProgramStatusReport::working());
        tracker.report(&mut out, ProgramStatusReport::done());
        tracker.clear(&mut out);
        tracker.clear(&mut out);

        let emitted = String::from_utf8(out).expect("utf8");
        assert_eq!(
            emitted,
            concat!(
                "\x1b]7501;state=working:app=merry\x1b\\",
                "\x1b]7501;state=done:app=merry\x1b\\",
                "\x1b]7501;state=clear\x1b\\",
            )
        );
    }

    #[test]
    fn dumb_terminal_and_disabled_tracker_suppress_output() {
        assert!(!is_term_supported(Some("dumb")));
        assert!(!is_term_supported(Some(" DUMB ")));
        assert!(is_term_supported(Some("xterm-ghostty")));
        assert!(is_term_supported(None));

        let mut out = Vec::new();
        let mut tracker = ProgramStatusTracker::new(false);
        tracker.report(&mut out, ProgramStatusReport::working());
        tracker.clear(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn handle_shares_deduplication_across_clones() {
        let (handle, buffer) = ProgramStatusHandle::for_test_capture();
        let cloned = handle.clone();

        assert!(!handle.has_emitted());
        handle.report(ProgramStatusReport::working());
        cloned.report(ProgramStatusReport::working());
        cloned.report(ProgramStatusReport::blocked(
            ProgramStatusKind::Permission,
            "Approval needed: git push",
        ));
        assert!(handle.has_emitted());
        handle.clear();
        assert!(!handle.has_emitted());

        let expected_blocked =
            base64::engine::general_purpose::STANDARD.encode("Approval needed: git push");
        assert_eq!(
            buffer.snapshot(),
            format!(
                "\x1b]7501;state=working:app=merry\x1b\\\x1b]7501;state=blocked:kind=permission:app=merry:msg={expected_blocked}\x1b\\\x1b]7501;state=clear\x1b\\"
            )
        );
    }
}
