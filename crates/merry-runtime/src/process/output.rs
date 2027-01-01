//! Shared captured-output fields in process artifacts and model result rendering.
//!
//! The process executor writes this envelope and presentation consumers read it.
//! Execution input and recovery metadata remain writer-owned additional fields.
//! Readers accept historical omissions, but a present stream must contain
//! text so malformed output cannot silently become empty.

use super::{
    ProcessExitStatus, ProcessPermissionProfileId, ProcessRunnerOutput, contracts::NormalizedStream,
};
use crate::PermissionAdmissionReview;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use merry_core::{ToolOutput, ToolOutputKind};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

pub(crate) const TRUNCATION_GUIDANCE: &str =
    "Output is incomplete; inspect a narrower range before drawing conclusions.";
pub(crate) const NON_UTF8_GUIDANCE: &str = "Non-UTF-8 bytes are shown as \u{FFFD}; inspect the source with xxd or a format-aware tool for exact bytes.";
pub(crate) const OUTPUT_RECOVERY_GUIDANCE: &str =
    "Do not repeat a side-effecting command to recover output.";
pub(crate) const SPOOLED_LOG_INSPECTION_GUIDANCE: &str = "Large output is saved to the log file path(s) above. Use run_process with rg, tail, sed, or head on that file to inspect specific lines or matches instead of polling blindly.";
pub(crate) const STILL_RUNNING_GUIDANCE: &str = "The process is still running, so this turn can continue. Ending this tool call does not stop it. Use read_background_process with this id to read incremental new output (pass wait_secs to wait for output, wait_for_exit: true to wait until exit, or mode: \"tail\" for the latest tail); if large output is saved to a log file path, inspect it with run_process using rg, tail, or sed. Use stop_background_process to stop it. Merry keeps it until the session ends or that stop.";

/// Shared fields of a full process result artifact, including lossless captures.
///
/// Serialization borrows runner text; deserialization owns it. Unknown fields
/// are ignored for artifact compatibility, not used to make admission decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessOutputEnvelope<'a> {
    kind: ProcessOutputKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permission_profile_id: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<ProcessExitStatusWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait_timed_out_secs: Option<u64>,
    #[serde(default)]
    stdout: ProcessOutputStream<'a>,
    #[serde(default)]
    stderr: ProcessOutputStream<'a>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permission_review: Option<ProcessOutputReview<'a>>,
}

impl<'a> ProcessOutputEnvelope<'a> {
    pub(crate) fn new(
        output: &'a ProcessRunnerOutput,
        permission_profile_id: ProcessPermissionProfileId,
        permission_review: Option<&'a PermissionAdmissionReview>,
    ) -> Self {
        Self {
            kind: ProcessOutputKind::ProcessAction,
            ok: Some(output.ok()),
            permission_profile_id: Some(permission_profile_id.as_str().into()),
            status: Some(ProcessExitStatusWire::from(output.status())),
            wait_timed_out_secs: output.wait_timed_out_secs(),
            stdout: ProcessOutputStream::from_normalized(output.stdout_stream()),
            stderr: ProcessOutputStream::from_normalized(output.stderr_stream()),
            permission_review: permission_review.map(ProcessOutputReview::from),
        }
    }

    /// Returns recorded success, or `None` if a historical artifact omitted it.
    #[must_use]
    pub fn ok(&self) -> Option<bool> {
        self.ok
    }

    /// Borrows the recorded profile name without requiring it to still exist.
    #[must_use]
    pub fn permission_profile_id(&self) -> Option<&str> {
        self.permission_profile_id.as_deref()
    }

    /// Borrows the admission rationale if the artifact includes one.
    #[must_use]
    pub fn permission_rationale(&self) -> Option<&str> {
        self.permission_review.as_ref()?.rationale.as_deref()
    }

    /// Returns the recorded process exit status, when present.
    #[must_use]
    pub fn status(&self) -> Option<ProcessExitStatus> {
        self.status.map(ProcessExitStatusWire::into_status)
    }

    /// Returns the foreground wait timeout in seconds when the command timed out
    /// waiting and was handed off to the background without being killed.
    #[must_use]
    pub const fn wait_timed_out_secs(&self) -> Option<u64> {
        self.wait_timed_out_secs
    }

    /// Returns the normal exit code, when recorded.
    #[must_use]
    pub fn exit_code(&self) -> Option<i64> {
        self.status?.into_status().exit_code().map(i64::from)
    }

    /// Borrows captured stdout, empty when omitted in a historical artifact.
    #[must_use]
    pub fn stdout(&self) -> &ProcessOutputStream<'a> {
        &self.stdout
    }

    /// Borrows captured stderr, empty when omitted in a historical artifact.
    #[must_use]
    pub fn stderr(&self) -> &ProcessOutputStream<'a> {
        &self.stderr
    }

    /// Transfers both captures to a consumer without cloning their text.
    #[must_use]
    pub fn into_streams(self) -> (ProcessOutputStream<'a>, ProcessOutputStream<'a>) {
        (self.stdout, self.stderr)
    }

    fn derived_model_text(&self) -> Option<String> {
        let streams = ModelTextStreams {
            stdout: ModelTextStreamView::from_envelope(&self.stdout),
            stderr: ModelTextStreamView::from_envelope(&self.stderr),
        };
        let status = self.status?.into_status();
        let header = match status {
            ProcessExitStatus::Exited(code) => format!("exit {code}"),
            ProcessExitStatus::Cancelled => "cancelled".to_owned(),
            ProcessExitStatus::FailedToStart => "not started".to_owned(),
            ProcessExitStatus::DomainFailed => "failed before normal exit".to_owned(),
            ProcessExitStatus::Running => return None,
        };
        Some(render_model_text_parts(
            header,
            streams,
            recovery_guidance(status),
        ))
    }
}

/// Renders the compact model-facing text view from a live process runner output.
#[must_use]
pub(crate) fn render_process_model_text(output: &ProcessRunnerOutput, sandboxed: bool) -> String {
    let header = match output.status() {
        ProcessExitStatus::Exited(code) => format!("exit {code}"),
        ProcessExitStatus::Cancelled => "cancelled".to_owned(),
        ProcessExitStatus::FailedToStart => "not started".to_owned(),
        ProcessExitStatus::DomainFailed => "failed before normal exit".to_owned(),
        ProcessExitStatus::Running => {
            let prefix = match output.wait_timed_out_secs() {
                Some(secs) => format!("still running (waited {secs}s, not killed)"),
                None => "still running".to_owned(),
            };
            match (output.running_pid(), output.background_process_id()) {
                (Some(pid), Some(id)) => format!("{prefix} pid {pid} id {id}"),
                (Some(pid), None) => format!("{prefix} pid {pid}"),
                (None, Some(id)) => format!("{prefix} id {id}"),
                (None, None) => prefix,
            }
        }
    };
    let recovery = recovery_guidance_for_output(output, sandboxed);
    render_model_text_parts(
        header,
        ModelTextStreams {
            stdout: ModelTextStreamView::from_normalized(output.stdout_stream()),
            stderr: ModelTextStreamView::from_normalized(output.stderr_stream()),
        },
        recovery.as_deref(),
    )
}

/// Rebuilds the process model text from a stored full output JSON document.
///
/// A still-running process names a pid/id that the envelope does not store, so
/// this returns `None` and the journal retains the model text for that case.
#[must_use]
pub(crate) fn derived_process_model_text(full_json: &str) -> Option<String> {
    let envelope = serde_json::from_str::<ProcessOutputEnvelope<'_>>(full_json).ok()?;
    envelope.derived_model_text()
}

/// Strips non-durable admission and shell-fingerprint metadata before writing a
/// process tool output into `journal.jsonl`.
///
/// Non-process outputs are returned unchanged.
#[must_use]
pub(crate) fn sanitize_process_output_for_journal(full: &ToolOutput) -> ToolOutput {
    if full.kind() != ToolOutputKind::Json {
        return full.clone();
    }
    if serde_json::from_str::<ProcessOutputEnvelope<'_>>(full.as_str()).is_err() {
        return full.clone();
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(full.as_str()) else {
        return full.clone();
    };
    let Some(object) = value.as_object_mut() else {
        return full.clone();
    };
    let removed_profile = object.remove("permission_profile_id").is_some();
    let removed_review = object.remove("permission_review").is_some();
    let removed_evidence = object.remove("input_evidence").is_some();
    if !removed_profile && !removed_review && !removed_evidence {
        return full.clone();
    }
    serde_json::to_string(&value)
        .map(ToolOutput::json)
        .unwrap_or_else(|_| full.clone())
}

pub(crate) fn recovery_guidance(status: ProcessExitStatus) -> Option<&'static str> {
    match status {
        ProcessExitStatus::Cancelled | ProcessExitStatus::DomainFailed => {
            Some("Execution may have had side effects; verify its state before retrying.")
        }
        ProcessExitStatus::FailedToStart => {
            Some("The command did not start; check the error before retrying.")
        }
        ProcessExitStatus::Running => Some(STILL_RUNNING_GUIDANCE),
        ProcessExitStatus::Exited(_) => None,
    }
}

pub(crate) const SANDBOX_FAILURE_GUIDANCE: &str = "This command ran inside Merry's filesystem/network sandbox, where paths outside the workspace (including ~/...), outbound network, and host agents are isolated by default. If the failure was caused by missing access, retry the exact run_process call with the needed permissions (permissions.paths accepts absolute paths and ~/..., permissions.network enables outbound network, and permissions.host_integrations enables gpg-agent, ssh-agent, or dbus).";

pub(crate) fn recovery_guidance_for_output(
    output: &ProcessRunnerOutput,
    sandboxed: bool,
) -> Option<Cow<'static, str>> {
    if output.status() == ProcessExitStatus::Running
        && let Some(secs) = output.wait_timed_out_secs()
    {
        return Some(Cow::Owned(format!(
            "The command did not exit within {secs}s and was NOT killed; it is still running in the background. Use read_background_process with this id for incremental output (pass wait_secs to wait for progress, wait_for_exit: true to wait for exit, or mode: \"tail\" for the latest tail; if large output is saved to a log file, inspect it with run_process using rg, tail, or sed), or use stop_background_process to terminate it and adjust/retry if it is stuck. If this is a long-lived service (such as a web API, dev server, or daemon), leave it running and use background=true with a short display_name next time; for slow finite commands, pass a larger timeout_secs on future run_process calls."
        )));
    }
    if sandboxed
        && matches!(output.status(), ProcessExitStatus::Exited(code) if code != 0)
        && output_looks_like_sandbox_denial(output)
    {
        return Some(Cow::Borrowed(SANDBOX_FAILURE_GUIDANCE));
    }
    recovery_guidance(output.status()).map(Cow::Borrowed)
}

fn output_looks_like_sandbox_denial(output: &ProcessRunnerOutput) -> bool {
    const MARKERS: &[&str] = &[
        "permission denied",
        "operation not permitted",
        "read-only file system",
        "eacces",
        "eperm",
        "erofs",
        "network is unreachable",
        "temporary failure in name resolution",
        "could not resolve host",
    ];
    let has_stderr = !output.stderr_text().is_empty()
        || output
            .stderr_tail_text()
            .is_some_and(|tail| !tail.is_empty());
    let slices: [Option<&str>; 2] = if has_stderr {
        [Some(output.stderr_text()), output.stderr_tail_text()]
    } else {
        [Some(output.stdout_text()), output.stdout_tail_text()]
    };
    slices.into_iter().flatten().any(|text| {
        let lower = text.to_ascii_lowercase();
        MARKERS.iter().any(|m| lower.contains(m))
    })
}

/// Collapses bare carriage-return (`\r`) progress-bar overwrites within each
/// line for model-facing display while preserving `\r\n` line endings verbatim.
pub(crate) fn collapse_carriage_returns(s: &str) -> Cow<'_, str> {
    if !s.contains('\r') {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let has_bare_cr = bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n'));
    if !has_bare_cr {
        return Cow::Borrowed(s);
    }

    let mut out = String::with_capacity(s.len());
    for line in s.split_inclusive('\n') {
        let (body, ending) = if let Some(stripped) = line.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = line.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (line, "")
        };
        if body.contains('\r') {
            if let Some(last) = body.rsplit('\r').find(|seg| !seg.is_empty()) {
                out.push_str(last);
            }
        } else {
            out.push_str(body);
        }
        out.push_str(ending);
    }
    Cow::Owned(out)
}

struct ModelTextStreamView<'a> {
    head_text: &'a str,
    tail_text: Option<&'a str>,
    truncated: bool,
    utf8: bool,
    omitted_range: Option<(u64, u64)>,
    omitted_lines: Option<u64>,
    total_bytes: Option<u64>,
    log_path: Option<Cow<'a, str>>,
    log_rotated: bool,
}

impl<'a> ModelTextStreamView<'a> {
    fn from_normalized(stream: &'a NormalizedStream) -> Self {
        let captured_u64 = u64::try_from(stream.captured_bytes).unwrap_or(u64::MAX);
        Self {
            head_text: &stream.head_text,
            tail_text: stream.tail_text.as_deref(),
            truncated: stream.truncated,
            utf8: stream.head_utf8 && stream.tail_utf8.unwrap_or(true),
            omitted_range: stream.omitted_range,
            omitted_lines: stream.omitted_lines,
            total_bytes: (stream.total_bytes > captured_u64).then_some(stream.total_bytes),
            log_path: stream
                .log_path
                .as_deref()
                .map(|path| Cow::Owned(path.to_string_lossy().into_owned())),
            log_rotated: stream.log_rotated,
        }
    }

    fn from_envelope(stream: &'a ProcessOutputStream<'a>) -> Self {
        Self {
            head_text: stream.text(),
            tail_text: stream.tail_text(),
            truncated: stream.truncated,
            utf8: stream.utf8.unwrap_or(true) && stream.tail_utf8.unwrap_or(true),
            omitted_range: stream.omitted_range,
            omitted_lines: stream.omitted_lines,
            total_bytes: stream.total_bytes,
            log_path: stream.log_path.as_deref().map(Cow::Borrowed),
            log_rotated: stream.log_rotated(),
        }
    }
}

struct ModelTextStreams<'a> {
    stdout: ModelTextStreamView<'a>,
    stderr: ModelTextStreamView<'a>,
}

fn render_model_text_parts(
    mut text: String,
    streams: ModelTextStreams<'_>,
    recovery: Option<&str>,
) -> String {
    append_model_stream(&mut text, "stdout", &streams.stdout);
    append_model_stream(&mut text, "stderr", &streams.stderr);
    let mut guidance = Vec::with_capacity(5);
    let non_utf8 = !streams.stdout.utf8 || !streams.stderr.utf8;
    let truncated = streams.stdout.truncated || streams.stderr.truncated;
    let has_log_path = streams.stdout.log_path.is_some() || streams.stderr.log_path.is_some();
    if non_utf8 {
        guidance.push(NON_UTF8_GUIDANCE);
    }
    if truncated {
        guidance.push(TRUNCATION_GUIDANCE);
    }
    if non_utf8 || truncated {
        guidance.push(OUTPUT_RECOVERY_GUIDANCE);
    }
    if has_log_path {
        guidance.push(SPOOLED_LOG_INSPECTION_GUIDANCE);
    }
    if let Some(recovery) = recovery {
        guidance.push(recovery);
    }
    if !guidance.is_empty() {
        append_model_section(&mut text, "guidance", &guidance.join(" "));
    }
    text
}

fn append_model_stream(text: &mut String, name: &str, stream: &ModelTextStreamView<'_>) {
    if stream.head_text.is_empty()
        && !stream.truncated
        && stream.tail_text.is_none()
        && stream.log_path.is_none()
    {
        return;
    }
    let label = match (stream.truncated, stream.utf8) {
        (false, true) => Cow::Borrowed(name),
        (true, true) => Cow::Owned(format!("{name} (truncated)")),
        (false, false) => Cow::Owned(format!("{name} (non-UTF-8)")),
        (true, false) => Cow::Owned(format!("{name} (truncated, non-UTF-8)")),
    };
    let head = collapse_carriage_returns(stream.head_text);
    append_model_section(text, &label, &head);
    if let Some(tail) = stream.tail_text {
        let tail = collapse_carriage_returns(tail);
        if !head.is_empty() && !head.ends_with('\n') {
            text.push('\n');
        }
        let lines_prefix = match stream.omitted_lines {
            Some(lines) if lines > 0 => Cow::Owned(format!("{lines} lines / ")),
            _ => Cow::Borrowed(""),
        };
        match (stream.omitted_range, stream.total_bytes) {
            (Some((start, end)), Some(total)) => {
                let omitted = end.saturating_sub(start);
                text.push_str(&format!(
                    "[... {lines_prefix}{omitted} bytes omitted (bytes {start}..{end} of {total}) ...]\n"
                ));
            }
            (Some((start, end)), None) => {
                let omitted = end.saturating_sub(start);
                text.push_str(&format!(
                    "[... {lines_prefix}{omitted} bytes omitted (bytes {start}..{end}) ...]\n"
                ));
            }
            (None, _) => match stream.omitted_lines {
                Some(lines) if lines > 0 => {
                    text.push_str(&format!("[... {lines} lines omitted ...]\n"));
                }
                _ => text.push_str("[... middle output omitted ...]\n"),
            },
        }
        text.push_str(&tail);
    }
    if let Some(log_path) = stream.log_path.as_deref() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        if stream.log_rotated {
            text.push_str(&format!(
                "full log: {log_path} (rotated; older segment in {log_path}.prev)"
            ));
        } else {
            text.push_str(&format!("full log: {log_path}"));
        }
    }
}

fn append_model_section(text: &mut String, name: &str, content: &str) {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(name);
    text.push_str(":\n");
    text.push_str(content);
}

/// One captured stream, with optional metadata absent in older artifacts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessOutputStream<'a> {
    text: Cow<'a, str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total_bytes: Option<u64>,
    #[serde(default)]
    truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    utf8: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bytes_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tail_text: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    omitted_range: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    omitted_lines: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tail_utf8: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_path: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_rotated: Option<bool>,
}

impl<'a> ProcessOutputStream<'a> {
    fn from_normalized(stream: &'a NormalizedStream) -> Self {
        let captured_bytes_u64 = u64::try_from(stream.captured_bytes).unwrap_or(u64::MAX);
        Self {
            text: Cow::Borrowed(&stream.head_text),
            bytes: Some(stream.captured_bytes),
            total_bytes: (stream.total_bytes > captured_bytes_u64).then_some(stream.total_bytes),
            truncated: stream.truncated,
            utf8: Some(stream.head_utf8),
            bytes_base64: (stream.tail_data.is_none() && !stream.head_utf8)
                .then(|| BASE64.encode(&stream.head_data)),
            tail_text: stream.tail_text.as_deref().map(Cow::Borrowed),
            omitted_range: stream.omitted_range,
            omitted_lines: stream.omitted_lines,
            tail_utf8: stream.tail_utf8,
            log_path: stream
                .log_path
                .as_deref()
                .map(|path| Cow::Owned(path.to_string_lossy().into_owned())),
            log_rotated: stream.log_rotated.then_some(true),
        }
    }

    /// Borrows captured text, lossily decoded when `utf8()` is `Some(false)`.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns captured byte count (`head + tail`), if recorded.
    #[must_use]
    pub const fn bytes(&self) -> Option<usize> {
        self.bytes
    }

    /// Returns total observed stream bytes before truncation when larger than `bytes()`.
    #[must_use]
    pub const fn total_bytes(&self) -> Option<u64> {
        self.total_bytes
    }

    /// Returns whether the capture limit discarded output bytes.
    #[must_use]
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Returns encoding validity, or `None` if it was not recorded.
    #[must_use]
    pub fn utf8(&self) -> Option<bool> {
        self.utf8
    }

    /// Borrows captured tail text when middle bytes were omitted.
    #[must_use]
    pub fn tail_text(&self) -> Option<&str> {
        self.tail_text.as_deref()
    }

    /// Returns the half-open byte range omitted between head and tail, if recorded.
    #[must_use]
    pub const fn omitted_range(&self) -> Option<(u64, u64)> {
        self.omitted_range
    }

    /// Returns the omitted line count between head and tail, if recorded.
    #[must_use]
    pub const fn omitted_lines(&self) -> Option<u64> {
        self.omitted_lines
    }

    /// Returns encoding validity of `tail_text()`, or `None` if absent.
    #[must_use]
    pub const fn tail_utf8(&self) -> Option<bool> {
        self.tail_utf8
    }

    /// Borrows the session log file path if this stream spooled to disk.
    #[must_use]
    pub fn log_path(&self) -> Option<&str> {
        self.log_path.as_deref()
    }

    /// Returns whether the spooled session log file rotated into `<log_path>.prev`.
    #[must_use]
    pub const fn log_rotated(&self) -> bool {
        self.log_path.is_some() && matches!(self.log_rotated, Some(true))
    }

    /// Takes decoded text, allocating only when this envelope borrowed it.
    #[must_use]
    pub fn into_text(self) -> String {
        self.text.into_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProcessOutputKind {
    ProcessAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "code", rename_all = "snake_case")]
enum ProcessExitStatusWire {
    Exited(i32),
    Cancelled,
    FailedToStart,
    DomainFailed,
    Running,
}

impl From<ProcessExitStatus> for ProcessExitStatusWire {
    fn from(status: ProcessExitStatus) -> Self {
        match status {
            ProcessExitStatus::Exited(code) => Self::Exited(code),
            ProcessExitStatus::Cancelled => Self::Cancelled,
            ProcessExitStatus::FailedToStart => Self::FailedToStart,
            ProcessExitStatus::DomainFailed => Self::DomainFailed,
            ProcessExitStatus::Running => Self::Running,
        }
    }
}

impl ProcessExitStatusWire {
    const fn into_status(self) -> ProcessExitStatus {
        match self {
            Self::Exited(code) => ProcessExitStatus::Exited(code),
            Self::Cancelled => ProcessExitStatus::Cancelled,
            Self::FailedToStart => ProcessExitStatus::FailedToStart,
            Self::DomainFailed => ProcessExitStatus::DomainFailed,
            Self::Running => ProcessExitStatus::Running,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ProcessOutputReview<'a> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    risk: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_authorization: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rationale: Option<Cow<'a, str>>,
}

impl<'a> From<&'a PermissionAdmissionReview> for ProcessOutputReview<'a> {
    fn from(review: &'a PermissionAdmissionReview) -> Self {
        Self {
            source: Some(review.source().as_str().into()),
            risk: Some(review.risk().as_str().into()),
            user_authorization: Some(review.user_authorization().as_str().into()),
            rationale: Some(review.rationale().into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{CapturedProcessStream, ProcessActionIntent, ProcessEnvPolicy};
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn process_output_stream_serializes_head_tail_spool_fields_and_suppresses_base64_on_tail() {
        let intent = ProcessActionIntent::new(
            vec!["cargo".to_owned(), "test".to_owned()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            64,
            64,
        )
        .expect("valid intent");
        let output = ProcessRunnerOutput::from_captured_streams(
            &intent,
            ProcessExitStatus::Exited(1),
            CapturedProcessStream {
                head_data: b"head\xff".to_vec(),
                tail_data: Some(b"tail\xfe".to_vec()),
                total_bytes: 500,
                truncated: true,
                omitted_range: Some((5, 495)),
                omitted_lines: Some(42),
                log_path: Some(PathBuf::from("/tmp/merry-logs/p1-stdout.log")),
                log_rotated: true,
            },
            CapturedProcessStream {
                head_data: b"short".to_vec(),
                tail_data: None,
                total_bytes: 5,
                truncated: false,
                omitted_range: None,
                omitted_lines: None,
                log_path: None,
                log_rotated: false,
            },
        )
        .expect("valid output");

        let envelope =
            ProcessOutputEnvelope::new(&output, ProcessPermissionProfileId::READ_ONLY, None);
        let value = serde_json::to_value(&envelope).expect("serialize");
        assert_eq!(
            value["stdout"],
            json!({
                "text": "head\u{fffd}",
                "bytes": 10,
                "total_bytes": 500,
                "truncated": true,
                "utf8": false,
                "tail_text": "tail\u{fffd}",
                "omitted_range": [5, 495],
                "omitted_lines": 42,
                "tail_utf8": false,
                "log_path": "/tmp/merry-logs/p1-stdout.log",
                "log_rotated": true,
            })
        );
        assert_eq!(
            value["stderr"],
            json!({
                "text": "short",
                "bytes": 5,
                "truncated": false,
                "utf8": true,
            })
        );

        let decoded: ProcessOutputEnvelope<'_> =
            serde_json::from_value(value).expect("deserialize");
        assert_eq!(decoded.stdout().bytes(), Some(10));
        assert_eq!(decoded.stdout().total_bytes(), Some(500));
        assert_eq!(decoded.stdout().tail_text(), Some("tail\u{fffd}"));
        assert_eq!(decoded.stdout().omitted_range(), Some((5, 495)));
        assert_eq!(decoded.stdout().omitted_lines(), Some(42));
        assert_eq!(decoded.stdout().tail_utf8(), Some(false));
        assert_eq!(
            decoded.stdout().log_path(),
            Some("/tmp/merry-logs/p1-stdout.log")
        );
        assert!(decoded.stdout().log_rotated());

        assert_eq!(decoded.stderr().bytes(), Some(5));
        assert_eq!(decoded.stderr().total_bytes(), None);
        assert_eq!(decoded.stderr().tail_text(), None);
        assert_eq!(decoded.stderr().omitted_range(), None);
        assert_eq!(decoded.stderr().omitted_lines(), None);
        assert_eq!(decoded.stderr().tail_utf8(), None);
        assert_eq!(decoded.stderr().log_path(), None);
        assert!(!decoded.stderr().log_rotated());
    }
}
