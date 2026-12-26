//! Session-scoped handles for processes that outlive one `run_process` call.
//!
//! The process backend owns the live child. This module is the typed view the
//! runtime, the model tools, and `/tasks` share.

use std::{fmt, future::Future, path::PathBuf, pin::Pin, time::Duration};
use tokio_util::sync::CancellationToken;

/// Boxed async future returned by object-safe [`BackgroundProcessControl`] reads.
pub type BackgroundProcessFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Identifier returned to the model when a background process is retained.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BackgroundProcessId(String);

impl BackgroundProcessId {
    /// Accepts one model-supplied id.
    pub fn new(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= 64
            && value
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-');
        if !valid {
            return Err(
                "background process id must be 1-64 ASCII letters, digits, or hyphens".to_owned(),
            );
        }
        Ok(Self(value))
    }

    /// Borrows the id text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BackgroundProcessId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Lifecycle of one retained background process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundProcessState {
    /// The process group is still running.
    Running {
        /// Operating-system pid of the retained process.
        pid: u32,
    },
    /// The process exited on its own.
    Exited {
        /// Exit code, or `-1` when the platform did not report one.
        code: i32,
    },
    /// `stop_background_process` or session teardown killed the process group.
    Killed,
}

impl BackgroundProcessState {
    /// Returns the short status used in tool results and `/tasks`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Running { pid } => format!("running pid {pid}"),
            Self::Exited { code } => format!("exited {code}"),
            Self::Killed => "killed".to_owned(),
        }
    }
}

/// Compact row for a retained background process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundProcessSummary {
    id: BackgroundProcessId,
    display_name: Option<String>,
    command: String,
    cwd: Option<String>,
    state: BackgroundProcessState,
    stdout_bytes: u64,
    stderr_bytes: u64,
}

impl BackgroundProcessSummary {
    /// Creates one list row.
    #[must_use]
    pub fn new(
        id: BackgroundProcessId,
        command: impl Into<String>,
        cwd: Option<String>,
        state: BackgroundProcessState,
    ) -> Self {
        Self {
            id,
            display_name: None,
            command: command.into(),
            cwd,
            state,
            stdout_bytes: 0,
            stderr_bytes: 0,
        }
    }

    /// Attaches an optional short human-readable display name.
    #[must_use]
    pub fn with_display_name(mut self, display_name: Option<String>) -> Self {
        self.display_name = display_name
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        self
    }

    /// Records the observed stdout and stderr byte totals for this process.
    #[must_use]
    pub fn with_output_bytes(mut self, stdout_bytes: u64, stderr_bytes: u64) -> Self {
        self.stdout_bytes = stdout_bytes;
        self.stderr_bytes = stderr_bytes;
        self
    }

    /// Returns the process id.
    #[must_use]
    pub fn id(&self) -> &BackgroundProcessId {
        &self.id
    }

    /// Returns the optional human-readable display name.
    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    /// Returns the preferred human-facing label (`display_name` when present,
    /// otherwise the process id).
    #[must_use]
    pub fn display_label(&self) -> &str {
        self.display_name.as_deref().unwrap_or(self.id.as_str())
    }

    /// Returns the command text shown to the model.
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Returns the workspace-relative cwd, when the call set one.
    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// Returns the current lifecycle state.
    #[must_use]
    pub fn state(&self) -> &BackgroundProcessState {
        &self.state
    }

    /// Returns total stdout bytes observed for this process so far.
    #[must_use]
    pub const fn stdout_bytes(&self) -> u64 {
        self.stdout_bytes
    }

    /// Returns total stderr bytes observed for this process so far.
    #[must_use]
    pub const fn stderr_bytes(&self) -> u64 {
        self.stderr_bytes
    }
}

/// Which output stream(s) to read from a retained background process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BackgroundReadStream {
    /// Read both stdout and stderr.
    #[default]
    Both,
    /// Read stdout only.
    Stdout,
    /// Read stderr only.
    Stderr,
}

/// Byte range selection for an async background process window read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundReadRange {
    /// Read incrementally from per-stream byte offsets.
    FromOffsets {
        /// Byte offset in stdout to resume from.
        stdout_offset: u64,
        /// Byte offset in stderr to resume from.
        stderr_offset: u64,
        /// When unread bytes exceed the budget, jump to the latest tail window
        /// instead of reading sequentially from the requested offset.
        prefer_tail_on_overflow: bool,
    },
    /// Read the latest bounded tail window of the selected stream(s).
    Tail,
}

/// Parameters for an async bounded window read of a retained background process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundReadQuery {
    /// Which stream(s) to include in the read and wait condition.
    pub stream: BackgroundReadStream,
    /// Offset-based incremental read or latest-tail snapshot.
    pub range: BackgroundReadRange,
    /// Maximum combined byte budget across the selected stream(s).
    pub max_bytes: usize,
    /// Maximum duration to wait for new output or process exit (`Duration::ZERO` returns immediately).
    pub wait_timeout: Duration,
    /// Wait until the process exits (or `wait_timeout` expires) instead of returning on first new output.
    pub wait_for_exit: bool,
    /// Short grace window after first output arrival to coalesce bursty chunks.
    pub coalesce_window: Duration,
}

/// Bounded decoded window returned for one stream of a background process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackgroundStreamWindow {
    /// Starting byte offset of `text` in the full logical stream.
    pub start_offset: u64,
    /// Next byte offset to request for a subsequent incremental read.
    pub next_offset: u64,
    /// Total bytes observed on this stream so far.
    pub total_bytes: u64,
    /// Unread bytes skipped before `start_offset` (e.g., tail overflow or eviction).
    pub skipped_bytes: u64,
    /// Path to the session log file on disk if this stream has spooled.
    pub log_path: Option<PathBuf>,
    /// Whether the session log file rotated into `<log_path>.prev`.
    pub log_rotated: bool,
    /// Decoded UTF-8 (or lossy UTF-8) text for this window.
    pub text: String,
    /// Whether this stream pipe has reached EOF.
    pub eof: bool,
    /// Whether any bytes in this window were lossily decoded as non-UTF-8.
    pub non_utf8: bool,
}

/// Result of an async bounded window read of one retained background process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundReadResult {
    /// Current process metadata and lifecycle snapshot.
    pub summary: BackgroundProcessSummary,
    /// Returned stdout window (default/empty when only stderr was requested).
    pub stdout: BackgroundStreamWindow,
    /// Returned stderr window (default/empty when only stdout was requested).
    pub stderr: BackgroundStreamWindow,
    /// Wall-clock milliseconds spent waiting before producing this snapshot.
    pub waited_ms: u64,
}

/// Result of asking a retained process to stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundProcessStop {
    summary: BackgroundProcessSummary,
    changed: bool,
}

impl BackgroundProcessStop {
    /// Creates a stop result.
    ///
    /// `changed` is true only when this call moved a running process to killed.
    #[must_use]
    pub fn new(summary: BackgroundProcessSummary, changed: bool) -> Self {
        Self { summary, changed }
    }

    /// Returns the process row after the stop attempt.
    #[must_use]
    pub fn summary(&self) -> &BackgroundProcessSummary {
        &self.summary
    }

    /// Returns whether this call killed a process that was still running.
    #[must_use]
    pub const fn changed(&self) -> bool {
        self.changed
    }
}

/// A model-supplied id did not match a retained process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundProcessLookupError {
    id: BackgroundProcessId,
    known: Vec<BackgroundProcessId>,
}

impl BackgroundProcessLookupError {
    /// Creates a lookup miss that names the id and the ids still retained.
    #[must_use]
    pub fn new(id: BackgroundProcessId, known: Vec<BackgroundProcessId>) -> Self {
        Self { id, known }
    }

    /// Returns the text the model should see.
    #[must_use]
    pub fn message(&self) -> String {
        if self.known.is_empty() {
            format!(
                "No background process `{}`. No background processes are retained.",
                self.id
            )
        } else {
            let known = self
                .known
                .iter()
                .map(BackgroundProcessId::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            format!("No background process `{}`. Known: {known}.", self.id)
        }
    }
}

/// Session-owned control surface for retained background processes.
///
/// Implementations live with the process backend that holds the child.
pub trait BackgroundProcessControl: Send + Sync {
    /// Lists retained processes, refreshing exit state first.
    fn list(&self) -> Vec<BackgroundProcessSummary>;

    /// Reads a bounded output window from one retained process, optionally
    /// waiting for new output or process exit until `cancel` triggers.
    fn read_window<'a>(
        &'a self,
        id: &'a BackgroundProcessId,
        query: BackgroundReadQuery,
        cancel: CancellationToken,
    ) -> BackgroundProcessFuture<'a, Result<BackgroundReadResult, BackgroundProcessLookupError>>;

    /// Kills one retained process group.
    ///
    /// A process that has already exited or been killed returns that state
    /// with `changed == false`.
    fn stop(
        &self,
        id: &BackgroundProcessId,
    ) -> Result<BackgroundProcessStop, BackgroundProcessLookupError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_defaults_and_updates_output_bytes() {
        let id = BackgroundProcessId::new("bg-1").expect("valid id");
        let summary = BackgroundProcessSummary::new(
            id,
            "cargo test",
            None,
            BackgroundProcessState::Running { pid: 7 },
        );
        assert_eq!(summary.stdout_bytes(), 0);
        assert_eq!(summary.stderr_bytes(), 0);

        let updated = summary.with_output_bytes(1024, 512);
        assert_eq!(updated.stdout_bytes(), 1024);
        assert_eq!(updated.stderr_bytes(), 512);
    }
}
