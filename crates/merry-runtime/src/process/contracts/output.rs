use super::{ProcessActionIntent, ProcessPermissionProfileId};
use crate::process::{
    BackgroundProcessId,
    validation::{ProcessActionError, validate_captured_bytes},
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Splits a per-stream byte budget into `(head_limit, tail_limit)` for
/// bounded foreground head+tail capture.
///
/// The head retains `min(limit / 3, 16 KiB)` bytes (33% head up to 48 KiB;
/// 16 KiB [25%] head + 48 KiB [75%] tail at 64 KiB) so initial headers and
/// early diagnostics remain visible while the remaining budget preserves the
/// latest tail where errors, panics, and summaries appear.
#[must_use]
pub const fn process_output_head_tail_split(limit: usize) -> (usize, usize) {
    let third = limit / 3;
    let head = if third < 16 * 1024 { third } else { 16 * 1024 };
    let tail = limit - head;
    (head, tail)
}

/// Raw captured bytes and metadata for one process output stream.
///
/// Small streams that fit within the capture limit populate only `head_data`.
/// Larger streams may populate both `head_data` and `tail_data`, record the
/// omitted byte range and total observed bytes, and point to the spooled
/// session log file on disk (`log_path`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapturedProcessStream {
    /// Captured prefix bytes (or the full captured stream when not split).
    pub head_data: Vec<u8>,
    /// Optional captured suffix bytes when middle output was omitted.
    pub tail_data: Option<Vec<u8>>,
    /// Total bytes observed on this stream before truncation.
    pub total_bytes: u64,
    /// Whether output bytes were truncated relative to the full stream.
    pub truncated: bool,
    /// Half-open byte range `(start, end)` omitted between head and tail, if any.
    pub omitted_range: Option<(u64, u64)>,
    /// Count of newline-terminated lines omitted between head and tail, if known.
    pub omitted_lines: Option<u64>,
    /// Path to the session log file containing spooled output, if written.
    pub log_path: Option<PathBuf>,
    /// Whether the session log file rotated into `<log_path>.prev`.
    pub log_rotated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::process) struct NormalizedStream {
    pub(in crate::process) head_data: Vec<u8>,
    pub(in crate::process) head_text: String,
    pub(in crate::process) head_utf8: bool,
    pub(in crate::process) tail_data: Option<Vec<u8>>,
    pub(in crate::process) tail_text: Option<String>,
    pub(in crate::process) tail_utf8: Option<bool>,
    pub(in crate::process) captured_bytes: usize,
    pub(in crate::process) total_bytes: u64,
    pub(in crate::process) truncated: bool,
    pub(in crate::process) omitted_range: Option<(u64, u64)>,
    pub(in crate::process) omitted_lines: Option<u64>,
    pub(in crate::process) log_path: Option<PathBuf>,
    pub(in crate::process) log_rotated: bool,
}

impl NormalizedStream {
    fn from_captured(
        stream: CapturedProcessStream,
        limit: usize,
        bytes_field: &'static str,
        omitted_range_field: &'static str,
    ) -> Result<Self, ProcessActionError> {
        let captured_bytes = stream
            .head_data
            .len()
            .saturating_add(stream.tail_data.as_ref().map_or(0, Vec::len));
        validate_captured_bytes(bytes_field, captured_bytes, limit)?;

        let captured_bytes_u64 = u64::try_from(captured_bytes).unwrap_or(u64::MAX);
        let total_bytes = stream.total_bytes.max(captured_bytes_u64);
        let truncated = stream.truncated || stream.tail_data.is_some();

        if let Some((start, end)) = stream.omitted_range
            && (start > end || end > total_bytes)
        {
            return Err(ProcessActionError::InvalidExecutionEvidence {
                field: omitted_range_field,
                reason: "must satisfy start <= end <= total_bytes",
            });
        }

        let (head_text, head_utf8) = decode_utf8(&stream.head_data);
        let (tail_text, tail_utf8) = match stream.tail_data.as_deref() {
            Some(tail) => {
                let (text, utf8) = decode_utf8(tail);
                (Some(text), Some(utf8))
            }
            None => (None, None),
        };

        let log_rotated = stream.log_path.is_some() && stream.log_rotated;

        Ok(Self {
            head_data: stream.head_data,
            head_text,
            head_utf8,
            tail_data: stream.tail_data,
            tail_text,
            tail_utf8,
            captured_bytes,
            total_bytes,
            truncated,
            omitted_range: stream.omitted_range,
            omitted_lines: stream.omitted_lines,
            log_path: stream.log_path,
            log_rotated,
        })
    }
}

fn decode_utf8(bytes: &[u8]) -> (String, bool) {
    match std::str::from_utf8(bytes) {
        Ok(text) => (text.to_owned(), true),
        Err(_) => (String::from_utf8_lossy(bytes).into_owned(), false),
    }
}

/// Bounded output returned by a process runner.
///
/// Process output is an opaque byte stream. The runner keeps the exact bounded
/// bytes and a loss-tolerant UTF-8 view separately so binary tools cannot turn a
/// successful process into an infrastructure error merely by writing invalid
/// UTF-8. Internal execution audit evidence stores byte counts and truncation
/// flags, not these payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRunnerOutput {
    status: ProcessExitStatus,
    stdout: NormalizedStream,
    stderr: NormalizedStream,
    running_pid: Option<u32>,
    background_process_id: Option<BackgroundProcessId>,
    wait_timed_out_secs: Option<u64>,
}

impl ProcessRunnerOutput {
    /// Creates validated process runner output for a previously validated intent.
    pub fn new(
        intent: &ProcessActionIntent,
        status: ProcessExitStatus,
        stdout_text: impl Into<String>,
        stdout_truncated: bool,
        stderr_text: impl Into<String>,
        stderr_truncated: bool,
    ) -> Result<Self, ProcessActionError> {
        Self::from_bytes(
            intent,
            status,
            stdout_text.into().into_bytes(),
            stdout_truncated,
            stderr_text.into().into_bytes(),
            stderr_truncated,
        )
    }

    /// Creates output from exact bounded process bytes.
    pub fn from_bytes(
        intent: &ProcessActionIntent,
        status: ProcessExitStatus,
        stdout_data: Vec<u8>,
        stdout_truncated: bool,
        stderr_data: Vec<u8>,
        stderr_truncated: bool,
    ) -> Result<Self, ProcessActionError> {
        let stdout_total = u64::try_from(stdout_data.len()).unwrap_or(u64::MAX);
        let stderr_total = u64::try_from(stderr_data.len()).unwrap_or(u64::MAX);
        Self::from_captured_streams(
            intent,
            status,
            CapturedProcessStream {
                head_data: stdout_data,
                tail_data: None,
                total_bytes: stdout_total,
                truncated: stdout_truncated,
                omitted_range: None,
                omitted_lines: None,
                log_path: None,
                log_rotated: false,
            },
            CapturedProcessStream {
                head_data: stderr_data,
                tail_data: None,
                total_bytes: stderr_total,
                truncated: stderr_truncated,
                omitted_range: None,
                omitted_lines: None,
                log_path: None,
                log_rotated: false,
            },
        )
    }

    /// Creates validated output from structured head/tail captures and spool metadata.
    pub fn from_captured_streams(
        intent: &ProcessActionIntent,
        status: ProcessExitStatus,
        stdout: CapturedProcessStream,
        stderr: CapturedProcessStream,
    ) -> Result<Self, ProcessActionError> {
        let stdout = NormalizedStream::from_captured(
            stdout,
            intent.stdout_limit_bytes(),
            "stdout_bytes",
            "stdout_omitted_range",
        )?;
        let stderr = NormalizedStream::from_captured(
            stderr,
            intent.stderr_limit_bytes(),
            "stderr_bytes",
            "stderr_omitted_range",
        )?;

        Ok(Self {
            status,
            stdout,
            stderr,
            running_pid: None,
            background_process_id: None,
            wait_timed_out_secs: None,
        })
    }

    pub(in crate::process) const fn stdout_stream(&self) -> &NormalizedStream {
        &self.stdout
    }

    pub(in crate::process) const fn stderr_stream(&self) -> &NormalizedStream {
        &self.stderr
    }

    /// Records the pid of a process that is still running.
    #[must_use]
    pub fn with_running_pid(mut self, pid: u32) -> Self {
        self.running_pid = Some(pid);
        self
    }

    /// Records the id of a process retained after this call returns.
    #[must_use]
    pub fn with_background_process_id(mut self, id: BackgroundProcessId) -> Self {
        self.background_process_id = Some(id);
        self
    }

    /// Records that a foreground wait elapsed after `secs` seconds without killing
    /// the still-running process, handing it off to the background supervisor.
    #[must_use]
    pub fn with_wait_timed_out_secs(mut self, secs: u64) -> Self {
        self.wait_timed_out_secs = Some(secs);
        self
    }

    /// Returns the provider-neutral completion status.
    #[must_use]
    pub const fn status(&self) -> ProcessExitStatus {
        self.status
    }

    /// Returns bounded stdout head payload for the result artifact.
    #[must_use]
    pub fn stdout_text(&self) -> &str {
        &self.stdout.head_text
    }

    /// Returns the exact bounded stdout head bytes.
    #[must_use]
    pub fn stdout_data(&self) -> &[u8] {
        &self.stdout.head_data
    }

    /// Returns whether stdout head bytes were valid UTF-8 without replacement.
    #[must_use]
    pub const fn stdout_is_utf8(&self) -> bool {
        self.stdout.head_utf8
    }

    /// Returns total captured stdout bytes (`head + tail`, bounded by the intent limit).
    #[must_use]
    pub const fn stdout_bytes(&self) -> usize {
        self.stdout.captured_bytes
    }

    /// Returns total observed stdout bytes before truncation.
    #[must_use]
    pub const fn stdout_total_bytes(&self) -> u64 {
        self.stdout.total_bytes
    }

    /// Returns whether stdout capture was truncated.
    #[must_use]
    pub const fn stdout_truncated(&self) -> bool {
        self.stdout.truncated
    }

    /// Returns the optional captured stdout tail text when head+tail split occurred.
    #[must_use]
    pub fn stdout_tail_text(&self) -> Option<&str> {
        self.stdout.tail_text.as_deref()
    }

    /// Returns the exact captured stdout tail bytes when head+tail split occurred.
    #[must_use]
    pub fn stdout_tail_data(&self) -> Option<&[u8]> {
        self.stdout.tail_data.as_deref()
    }

    /// Returns whether captured stdout tail bytes were valid UTF-8, if present.
    #[must_use]
    pub const fn stdout_tail_is_utf8(&self) -> Option<bool> {
        self.stdout.tail_utf8
    }

    /// Returns the half-open byte range omitted between stdout head and tail, if any.
    #[must_use]
    pub const fn stdout_omitted_range(&self) -> Option<(u64, u64)> {
        self.stdout.omitted_range
    }

    /// Returns the omitted line count between stdout head and tail, if recorded.
    #[must_use]
    pub const fn stdout_omitted_lines(&self) -> Option<u64> {
        self.stdout.omitted_lines
    }

    /// Returns the session log path for spooled stdout output, if written.
    #[must_use]
    pub fn stdout_log_path(&self) -> Option<&Path> {
        self.stdout.log_path.as_deref()
    }

    /// Returns whether the spooled stdout session log rotated into `.prev`.
    #[must_use]
    pub const fn stdout_log_rotated(&self) -> bool {
        self.stdout.log_rotated
    }

    /// Returns bounded stderr head payload for the result artifact.
    #[must_use]
    pub fn stderr_text(&self) -> &str {
        &self.stderr.head_text
    }

    /// Returns the exact bounded stderr head bytes.
    #[must_use]
    pub fn stderr_data(&self) -> &[u8] {
        &self.stderr.head_data
    }

    /// Returns whether stderr head bytes were valid UTF-8 without replacement.
    #[must_use]
    pub const fn stderr_is_utf8(&self) -> bool {
        self.stderr.head_utf8
    }

    /// Returns total captured stderr bytes (`head + tail`, bounded by the intent limit).
    #[must_use]
    pub const fn stderr_bytes(&self) -> usize {
        self.stderr.captured_bytes
    }

    /// Returns total observed stderr bytes before truncation.
    #[must_use]
    pub const fn stderr_total_bytes(&self) -> u64 {
        self.stderr.total_bytes
    }

    /// Returns whether stderr capture was truncated.
    #[must_use]
    pub const fn stderr_truncated(&self) -> bool {
        self.stderr.truncated
    }

    /// Returns the optional captured stderr tail text when head+tail split occurred.
    #[must_use]
    pub fn stderr_tail_text(&self) -> Option<&str> {
        self.stderr.tail_text.as_deref()
    }

    /// Returns the exact captured stderr tail bytes when head+tail split occurred.
    #[must_use]
    pub fn stderr_tail_data(&self) -> Option<&[u8]> {
        self.stderr.tail_data.as_deref()
    }

    /// Returns whether captured stderr tail bytes were valid UTF-8, if present.
    #[must_use]
    pub const fn stderr_tail_is_utf8(&self) -> Option<bool> {
        self.stderr.tail_utf8
    }

    /// Returns the half-open byte range omitted between stderr head and tail, if any.
    #[must_use]
    pub const fn stderr_omitted_range(&self) -> Option<(u64, u64)> {
        self.stderr.omitted_range
    }

    /// Returns the omitted line count between stderr head and tail, if recorded.
    #[must_use]
    pub const fn stderr_omitted_lines(&self) -> Option<u64> {
        self.stderr.omitted_lines
    }

    /// Returns the session log path for spooled stderr output, if written.
    #[must_use]
    pub fn stderr_log_path(&self) -> Option<&Path> {
        self.stderr.log_path.as_deref()
    }

    /// Returns whether the spooled stderr session log rotated into `.prev`.
    #[must_use]
    pub const fn stderr_log_rotated(&self) -> bool {
        self.stderr.log_rotated
    }

    /// Returns the pid when the process is still running.
    #[must_use]
    pub const fn running_pid(&self) -> Option<u32> {
        self.running_pid
    }

    /// Returns the id of a process retained after this call returns.
    #[must_use]
    pub fn background_process_id(&self) -> Option<&BackgroundProcessId> {
        self.background_process_id.as_ref()
    }

    /// Returns the foreground wait timeout in seconds when the call handed off a
    /// still-running command to the background without killing it.
    #[must_use]
    pub const fn wait_timed_out_secs(&self) -> Option<u64> {
        self.wait_timed_out_secs
    }

    /// Returns whether the process output represents successful completion.
    ///
    /// A process that is still running counts as success so the turn can continue.
    #[must_use]
    pub const fn ok(&self) -> bool {
        matches!(
            self.status,
            ProcessExitStatus::Exited(0) | ProcessExitStatus::Running
        )
    }

    /// Builds payload-free internal execution evidence for the given intent.
    pub fn execution_evidence(
        &self,
        intent: &ProcessActionIntent,
        permission_profile_id: ProcessPermissionProfileId,
    ) -> Result<ProcessExecutionEvidence, ProcessActionError> {
        ProcessExecutionEvidence::new(
            intent,
            permission_profile_id,
            self.status,
            self.stdout.captured_bytes,
            self.stdout.truncated,
            self.stderr.captured_bytes,
            self.stderr.truncated,
        )
    }
}

/// Provider-neutral process completion status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessExitStatus {
    /// The process exited with an integer code.
    Exited(i32),
    /// The process was cancelled before normal completion.
    Cancelled,
    /// The process could not be started by the future process executor.
    FailedToStart,
    /// The process runner reported a domain failure before normal completion.
    DomainFailed,
    /// The process was still running when the tool returned.
    ///
    /// The runner keeps it until the owning session ends.
    Running,
}

impl ProcessExitStatus {
    /// Returns the exit code when the process reached normal exit.
    #[must_use]
    pub const fn exit_code(self) -> Option<i32> {
        match self {
            Self::Exited(code) => Some(code),
            Self::Cancelled | Self::FailedToStart | Self::DomainFailed | Self::Running => None,
        }
    }
}

/// Infrastructure errors returned by a process runner.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProcessRunnerError {
    /// Process runner was cancelled cooperatively before producing output.
    #[error("process runner cancelled")]
    Cancelled,

    /// The runner infrastructure failed before producing durable output.
    #[error("process runner infrastructure error: {message}")]
    Infrastructure {
        /// Actionable infrastructure failure detail.
        message: String,
    },
}

impl ProcessRunnerError {
    /// Creates an infrastructure process runner error.
    #[must_use]
    pub fn infrastructure(message: impl Into<String>) -> Self {
        Self::Infrastructure {
            message: message.into(),
        }
    }
}

/// Provider-neutral evidence recorded after a process action executes.
///
/// This stores bounded metadata only: the validated intent identity, completion
/// status, captured byte counts, and truncation flags. It contains no provider
/// wire data and no stdout/stderr payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessExecutionEvidence {
    intent_summary: String,
    argv: Vec<String>,
    cwd: Option<String>,
    permission_profile_id: ProcessPermissionProfileId,
    status: ProcessExitStatus,
    stdout_bytes: usize,
    stdout_truncated: bool,
    stderr_bytes: usize,
    stderr_truncated: bool,
}

impl ProcessExecutionEvidence {
    /// Creates validated process execution evidence for a previously proposed intent.
    pub fn new(
        intent: &ProcessActionIntent,
        permission_profile_id: ProcessPermissionProfileId,
        status: ProcessExitStatus,
        stdout_bytes: usize,
        stdout_truncated: bool,
        stderr_bytes: usize,
        stderr_truncated: bool,
    ) -> Result<Self, ProcessActionError> {
        validate_captured_bytes("stdout_bytes", stdout_bytes, intent.stdout_limit_bytes())?;
        validate_captured_bytes("stderr_bytes", stderr_bytes, intent.stderr_limit_bytes())?;

        Ok(Self {
            intent_summary: intent.summary().to_owned(),
            argv: intent.argv().to_vec(),
            cwd: intent.cwd().map(str::to_owned),
            permission_profile_id,
            status,
            stdout_bytes,
            stdout_truncated,
            stderr_bytes,
            stderr_truncated,
        })
    }

    /// Returns the compact process intent summary.
    #[must_use]
    pub fn intent_summary(&self) -> &str {
        &self.intent_summary
    }

    /// Returns the exact argv copied from the validated intent.
    #[must_use]
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    /// Returns the workspace-relative cwd copied from the validated intent.
    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// Returns the permission profile used for this process execution.
    #[must_use]
    pub const fn permission_profile_id(&self) -> ProcessPermissionProfileId {
        self.permission_profile_id
    }

    /// Returns the provider-neutral completion status.
    #[must_use]
    pub const fn status(&self) -> ProcessExitStatus {
        self.status
    }

    /// Returns the exit code when the process reached normal exit.
    #[must_use]
    pub const fn exit_code(&self) -> Option<i32> {
        self.status.exit_code()
    }

    /// Returns captured stdout byte count.
    #[must_use]
    pub const fn stdout_bytes(&self) -> usize {
        self.stdout_bytes
    }

    /// Returns whether stdout capture was truncated.
    #[must_use]
    pub const fn stdout_truncated(&self) -> bool {
        self.stdout_truncated
    }

    /// Returns captured stderr byte count.
    #[must_use]
    pub const fn stderr_bytes(&self) -> usize {
        self.stderr_bytes
    }

    /// Returns whether stderr capture was truncated.
    #[must_use]
    pub const fn stderr_truncated(&self) -> bool {
        self.stderr_truncated
    }

    pub(crate) fn matches_intent(&self, intent: &ProcessActionIntent) -> bool {
        self.intent_summary == intent.summary()
            && self.argv == intent.argv()
            && self.cwd.as_deref() == intent.cwd()
            && self.stdout_bytes <= intent.stdout_limit_bytes()
            && self.stderr_bytes <= intent.stderr_limit_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessEnvPolicy;

    fn sample_intent(stdout_limit: usize, stderr_limit: usize) -> ProcessActionIntent {
        ProcessActionIntent::new(
            vec!["cargo".to_owned(), "check".to_owned()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            stdout_limit,
            stderr_limit,
        )
        .expect("valid intent")
    }

    #[test]
    fn head_tail_split_uses_third_up_to_sixteen_kib_and_preserves_total() {
        assert_eq!(process_output_head_tail_split(0), (0, 0));
        assert_eq!(process_output_head_tail_split(2), (0, 2));
        assert_eq!(process_output_head_tail_split(1024), (341, 683));
        assert_eq!(
            process_output_head_tail_split(48 * 1024),
            (16 * 1024, 32 * 1024)
        );
        assert_eq!(
            process_output_head_tail_split(64 * 1024),
            (16 * 1024, 48 * 1024)
        );
        assert_eq!(
            process_output_head_tail_split(1024 * 1024),
            (16 * 1024, 1024 * 1024 - 16 * 1024)
        );
    }

    #[test]
    fn from_captured_streams_normalizes_tail_metadata_and_enforces_bounds() {
        let intent = sample_intent(16, 16);
        let output = ProcessRunnerOutput::from_captured_streams(
            &intent,
            ProcessExitStatus::Exited(1),
            CapturedProcessStream {
                head_data: b"head".to_vec(),
                tail_data: Some(b"tail\xff".to_vec()),
                total_bytes: 2,   // smaller than captured_len (9) -> clamped to 9
                truncated: false, // tail_data present -> forced true
                omitted_range: Some((4, 9)),
                omitted_lines: Some(12),
                log_path: Some(PathBuf::from("/tmp/merry-logs/p1-stdout.log")),
                log_rotated: true,
            },
            CapturedProcessStream {
                head_data: b"err".to_vec(),
                tail_data: None,
                total_bytes: 100,
                truncated: true,
                omitted_range: Some((3, 100)),
                omitted_lines: None,
                log_path: Some(PathBuf::from("/tmp/merry-logs/p1-stderr.log")),
                log_rotated: false,
            },
        )
        .expect("valid captured streams");

        assert_eq!(output.stdout_bytes(), 9);
        assert_eq!(output.stdout_total_bytes(), 9);
        assert!(output.stdout_truncated());
        assert!(output.stdout_is_utf8());
        assert_eq!(output.stdout_tail_data(), Some(&b"tail\xff"[..]));
        assert_eq!(output.stdout_tail_text(), Some("tail\u{fffd}"));
        assert_eq!(output.stdout_tail_is_utf8(), Some(false));
        assert_eq!(output.stdout_omitted_range(), Some((4, 9)));
        assert_eq!(output.stdout_omitted_lines(), Some(12));
        assert_eq!(
            output.stdout_log_path(),
            Some(Path::new("/tmp/merry-logs/p1-stdout.log"))
        );
        assert!(output.stdout_log_rotated());

        assert_eq!(output.stderr_bytes(), 3);
        assert_eq!(output.stderr_total_bytes(), 100);
        assert!(output.stderr_truncated());
        assert_eq!(output.stderr_tail_text(), None);
        assert_eq!(output.stderr_tail_data(), None);
        assert_eq!(output.stderr_tail_is_utf8(), None);
        assert_eq!(output.stderr_omitted_range(), Some((3, 100)));
        assert_eq!(output.stderr_omitted_lines(), None);
        assert_eq!(
            output.stderr_log_path(),
            Some(Path::new("/tmp/merry-logs/p1-stderr.log"))
        );
        assert!(!output.stderr_log_rotated());

        let evidence = output
            .execution_evidence(&intent, ProcessPermissionProfileId::READ_ONLY)
            .expect("execution evidence within limits");
        assert!(evidence.matches_intent(&intent));
        assert_eq!(evidence.stdout_bytes(), 9);
        assert!(evidence.stdout_truncated());

        // Stale `log_rotated: true` without `log_path` normalizes to `false`.
        let cleared = ProcessRunnerOutput::from_captured_streams(
            &intent,
            ProcessExitStatus::Exited(0),
            CapturedProcessStream {
                head_data: b"ok".to_vec(),
                log_path: None,
                log_rotated: true,
                ..CapturedProcessStream::default()
            },
            CapturedProcessStream::default(),
        )
        .expect("cleared log_path output");
        assert_eq!(cleared.stdout_log_path(), None);
        assert!(!cleared.stdout_log_rotated());
    }

    #[test]
    fn from_captured_streams_rejects_limit_overflow_and_invalid_omitted_range() {
        let intent = sample_intent(8, 8);

        let overflow = ProcessRunnerOutput::from_captured_streams(
            &intent,
            ProcessExitStatus::Exited(0),
            CapturedProcessStream {
                head_data: b"12345".to_vec(),
                tail_data: Some(b"6789".to_vec()),
                total_bytes: 20,
                truncated: true,
                ..CapturedProcessStream::default()
            },
            CapturedProcessStream::default(),
        )
        .expect_err("head + tail exceeding limit must fail");
        assert!(matches!(
            overflow,
            ProcessActionError::InvalidExecutionEvidence {
                field: "stdout_bytes",
                ..
            }
        ));

        for bad_range in [(10, 5), (0, 25)] {
            let err = ProcessRunnerOutput::from_captured_streams(
                &intent,
                ProcessExitStatus::Exited(0),
                CapturedProcessStream::default(),
                CapturedProcessStream {
                    head_data: b"ab".to_vec(),
                    total_bytes: 20,
                    omitted_range: Some(bad_range),
                    ..CapturedProcessStream::default()
                },
            )
            .expect_err("invalid omitted range must fail");
            assert!(matches!(
                err,
                ProcessActionError::InvalidExecutionEvidence {
                    field: "stderr_omitted_range",
                    ..
                }
            ));
        }
    }
}
