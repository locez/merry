//! Deterministic execution receipt projection and byte-bounded formatting for subagents.
//!
//! Extracts verifiable execution facts (process command runs, exit/timeout/background
//! outcomes, last failed output tail, failed tool counts, and conditional error-state
//! context) from runtime-owned tool outputs without hardcoding tool names across layers.

use super::{
    manager_helpers::{sanitize_control_chars, truncate_utf8_prefix},
    protocol::{SubagentStatusLabel, SubagentStatusView},
};
use crate::process::{ProcessExitStatus, ProcessOutputEnvelope, shell_command_for_argv};
use merry_core::{ToolCallArguments, ToolOutput, ToolOutputKind};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

/// Maximum number of recent process command summaries retained in a subagent receipt.
pub(crate) const MAX_COMMANDS_RUN: usize = 8;
/// Hard UTF-8 byte cap for one single-line compressed command string.
pub(crate) const MAX_COMMAND_BYTES: usize = 160;
/// Hard UTF-8 byte cap for the tail snippet carried by the last failed command.
pub(crate) const MAX_FAILED_TAIL_BYTES: usize = 256;
/// Hard UTF-8 byte cap for the total execution receipt payload/section (2 KiB).
pub(crate) const MAX_RECEIPT_BYTES: usize = 2 * 1024;
/// Hard UTF-8 byte cap for diagnostic model names echoed in error notifications.
const MAX_DIAGNOSTIC_MODEL_BYTES: usize = 128;
const ELLIPSIS: &str = "...";

/// Compact deterministic summary of one process command executed by a subagent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubagentCommandSummary {
    /// Single-line compressed command string (hard-capped to `<= 160` UTF-8 bytes).
    pub command: String,
    /// Normal exit code when the process exited cleanly or non-zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// True when a foreground wait timed out and handed off to background without killing
    /// (`ProcessExitStatus::Running && wait_timed_out_secs.is_some()`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// True when the process was started explicitly in the background
    /// (`ProcessExitStatus::Running && wait_timed_out_secs.is_none()`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// Non-normal terminal process status when no numeric exit code applies
    /// (`"cancelled"`, `"failed_to_start"`, `"domain_failed"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Truncated output tail (`<= 256` UTF-8 bytes) carried only by the most recent
    /// failed command in the receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
}

impl SubagentCommandSummary {
    /// Returns true when this command did not succeed (`exit != 0` or exceptional status).
    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.exit_code.is_some_and(|code| code != 0) || self.status.is_some()
    }
}

#[derive(Deserialize)]
struct ProcessIntentWrapper<'a> {
    #[serde(default)]
    intent: Option<ProcessIntentFields<'a>>,
}

#[derive(Deserialize)]
struct ProcessIntentFields<'a> {
    #[serde(default)]
    summary: Option<Cow<'a, str>>,
    #[serde(default)]
    command: Option<Cow<'a, str>>,
    #[serde(default)]
    argv: Option<Vec<String>>,
}

/// Projects one resolved tool output into a [`SubagentCommandSummary`] when it carries
/// a `"kind": "process_action"` [`ProcessOutputEnvelope`].
pub(super) fn command_summary_from_tool_output(
    output: &ToolOutput,
    fallback_args: Option<&ToolCallArguments>,
) -> Option<SubagentCommandSummary> {
    if output.kind() != ToolOutputKind::Json {
        return None;
    }
    let text = output.as_str();
    let envelope = serde_json::from_str::<ProcessOutputEnvelope<'_>>(text).ok()?;
    let intent = serde_json::from_str::<ProcessIntentWrapper<'_>>(text)
        .ok()
        .and_then(|wrapper| wrapper.intent);

    let raw_command = extract_raw_command(intent.as_ref(), fallback_args);
    let command = compress_single_line_command(&raw_command);

    let (exit_code, timed_out, background, status, failed) = match envelope.status() {
        Some(ProcessExitStatus::Exited(code)) => (Some(code), false, false, None, code != 0),
        Some(ProcessExitStatus::Running) => {
            if envelope.wait_timed_out_secs().is_some() {
                (None, true, false, None, false)
            } else {
                (None, false, true, None, false)
            }
        }
        Some(ProcessExitStatus::Cancelled) => {
            (None, false, false, Some("cancelled".to_owned()), true)
        }
        Some(ProcessExitStatus::FailedToStart) => {
            (None, false, false, Some("failed_to_start".to_owned()), true)
        }
        Some(ProcessExitStatus::DomainFailed) => {
            (None, false, false, Some("domain_failed".to_owned()), true)
        }
        None => {
            let is_failed = envelope.ok() == Some(false);
            let status = is_failed.then(|| "failed".to_owned());
            (None, false, false, status, is_failed)
        }
    };

    let tail = if failed || envelope.ok() == Some(false) {
        extract_failed_tail(
            preferred_tail_source(envelope.stdout()),
            preferred_tail_source(envelope.stderr()),
        )
    } else {
        None
    };

    Some(SubagentCommandSummary {
        command,
        exit_code,
        timed_out,
        background,
        status,
        tail,
    })
}

fn preferred_tail_source<'a>(stream: &'a crate::process::ProcessOutputStream<'a>) -> &'a str {
    stream
        .tail_text()
        .filter(|tail| !tail.trim().is_empty())
        .unwrap_or_else(|| stream.text())
}

fn extract_raw_command(
    intent: Option<&ProcessIntentFields<'_>>,
    fallback_args: Option<&ToolCallArguments>,
) -> String {
    if let Some(intent) = intent {
        if let Some(cmd) = intent.command.as_deref().filter(|s| !s.trim().is_empty()) {
            return cmd.to_owned();
        }
        if let Some(argv) = intent.argv.as_deref().filter(|a| !a.is_empty()) {
            return shell_command_for_argv(argv);
        }
        if let Some(summary) = intent.summary.as_deref().filter(|s| !s.trim().is_empty()) {
            return summary.to_owned();
        }
    }
    if let Some(args) = fallback_args {
        let value = args.as_object();
        if let Some(cmd) = value
            .get("command")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return cmd.to_owned();
        }
        if let Some(argv) = value.get("argv").and_then(serde_json::Value::as_array) {
            let items: Vec<String> = argv
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect();
            if !items.is_empty() {
                return shell_command_for_argv(&items);
            }
        }
    }
    "<process>".to_owned()
}

/// Compresses a raw command (including multi-line heredocs) into a single line
/// strictly bounded to `<= MAX_COMMAND_BYTES` (`160`) UTF-8 bytes.
pub(crate) fn compress_single_line_command(raw: &str) -> String {
    let single = normalize_single_line(raw);
    let source = if single.is_empty() {
        "<process>"
    } else {
        single.as_str()
    };
    truncate_prefix_with_ellipsis(source, MAX_COMMAND_BYTES)
}

/// Builds a single-line UTF-8 tail snippet strictly bounded to `<= MAX_FAILED_TAIL_BYTES` (`256`).
pub(crate) fn extract_failed_tail(stdout: &str, stderr: &str) -> Option<String> {
    let window_bytes = MAX_FAILED_TAIL_BYTES * 4;
    let stderr_trimmed = stderr.trim_end();
    let stdout_trimmed = stdout.trim_end();
    if stderr_trimmed.is_empty() && stdout_trimmed.is_empty() {
        return None;
    }

    let stderr_window = utf8_suffix_window(stderr_trimmed, window_bytes);
    let stderr_clipped = stderr_window.len() < stderr_trimmed.len();
    let stderr_norm = normalize_single_line(stderr_window);

    let (combined, clipped) = if stderr_norm.len() >= MAX_FAILED_TAIL_BYTES {
        (stderr_norm, stderr_clipped || !stdout_trimmed.is_empty())
    } else if stdout_trimmed.is_empty() {
        (stderr_norm, stderr_clipped)
    } else {
        let stdout_window = utf8_suffix_window(stdout_trimmed, window_bytes);
        let stdout_clipped = stdout_window.len() < stdout_trimmed.len();
        let stdout_norm = normalize_single_line(stdout_window);
        if stderr_norm.is_empty() {
            (stdout_norm, stdout_clipped)
        } else if stdout_norm.is_empty() {
            (stderr_norm, stderr_clipped)
        } else {
            (
                format!("{stdout_norm} | {stderr_norm}"),
                stdout_clipped || stderr_clipped,
            )
        }
    };

    if combined.is_empty() {
        return None;
    }
    Some(truncate_suffix_with_ellipsis(
        &combined,
        MAX_FAILED_TAIL_BYTES,
        clipped,
    ))
}

/// Normalizes and bounds a list of command summaries:
/// - retains at most the [`MAX_COMMANDS_RUN`] (`8`) most recent commands;
/// - caps each command to `<= 160 B` single line;
/// - keeps `tail` (`<= 256 B`) ONLY on the last failed command;
/// - guarantees the serialized JSON fits within `<= MAX_RECEIPT_BYTES` (`2 KiB`).
pub(crate) fn finalize_commands_run(commands: &mut Vec<SubagentCommandSummary>) {
    if commands.len() > MAX_COMMANDS_RUN {
        let drop_count = commands.len() - MAX_COMMANDS_RUN;
        commands.drain(..drop_count);
    }
    let last_failed_idx = commands.iter().rposition(SubagentCommandSummary::is_failed);
    for (idx, cmd) in commands.iter_mut().enumerate() {
        cmd.command = compress_single_line_command(&cmd.command);
        if Some(idx) == last_failed_idx {
            cmd.tail = cmd
                .tail
                .as_deref()
                .map(normalize_single_line)
                .filter(|t| !t.is_empty())
                .map(|t| truncate_suffix_with_ellipsis(&t, MAX_FAILED_TAIL_BYTES, false));
        } else {
            cmd.tail = None;
        }
    }

    while commands.len() > 1 && commands_json_bytes(commands) > MAX_RECEIPT_BYTES {
        commands.remove(0);
    }
    if let Some(only) = commands.first_mut()
        && commands_json_bytes(std::slice::from_ref(only)) > MAX_RECEIPT_BYTES
    {
        if let Some(tail) = only.tail.as_mut() {
            let shrunk = truncate_suffix_with_ellipsis(tail, MAX_FAILED_TAIL_BYTES / 2, true);
            *tail = shrunk;
        }
        while commands_json_bytes(std::slice::from_ref(only)) > MAX_RECEIPT_BYTES
            && !only.command.is_empty()
        {
            let target = only.command.len().saturating_sub(16);
            only.command = truncate_prefix_with_ellipsis(&only.command, target);
            if target == 0 {
                break;
            }
        }
    }
}

/// Returns a defensively bounded copy of `commands_run` for tool/notification projection.
pub(crate) fn bounded_commands_run(
    mut commands: Vec<SubagentCommandSummary>,
) -> Vec<SubagentCommandSummary> {
    if !commands.is_empty() {
        finalize_commands_run(&mut commands);
    }
    commands
}

fn commands_json_bytes(commands: &[SubagentCommandSummary]) -> usize {
    serde_json::to_string(commands).map_or(usize::MAX, |s| s.len())
}

/// Returns `model` ONLY for non-completed error/blocked states (`Blocked` / `Failed`)
/// so normal `Completed` outputs preserve `069dc23` slimness.
pub(crate) fn diagnostic_model(
    status: &SubagentStatusLabel,
    model: Option<&str>,
) -> Option<String> {
    if !matches!(
        status,
        SubagentStatusLabel::Blocked | SubagentStatusLabel::Failed
    ) {
        return None;
    }
    let cleaned = sanitize_control_chars(model?);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_prefix_with_ellipsis(
        trimmed,
        MAX_DIAGNOSTIC_MODEL_BYTES,
    ))
}

/// Formats the deterministic execution receipt lines for one `<subagent>` block inside
/// `<subagent-notification>`, strictly bounded to `<= MAX_RECEIPT_BYTES` (`2 KiB`) on
/// UTF-8 character boundaries.
pub(crate) fn format_notification_receipt(status: &SubagentStatusView) -> String {
    let mut scalars = String::new();
    if status.failed_tool_calls > 0 {
        scalars.push_str(&format!(
            "failed_tool_calls: {}\n",
            status.failed_tool_calls
        ));
    }
    if status.active_children > 0 {
        scalars.push_str(&format!("active_children: {}\n", status.active_children));
    }
    if let Some(model) = diagnostic_model(&status.status, status.model.as_deref()) {
        scalars.push_str("model: ");
        scalars.push_str(&model);
        scalars.push('\n');
    }

    let commands = bounded_commands_run(status.commands_run.clone());
    let has_paths = !status.changed_paths.is_empty();
    let has_commands = !commands.is_empty();
    let remaining = MAX_RECEIPT_BYTES.saturating_sub(scalars.len());

    let full_paths = if has_paths {
        format_changed_paths_line(&status.changed_paths, remaining)
    } else {
        String::new()
    };
    let full_commands = if has_commands {
        format_commands_section(&commands, remaining)
    } else {
        String::new()
    };

    let (paths_section, commands_section) = if full_paths.len() + full_commands.len() <= remaining {
        (full_paths, full_commands)
    } else if !has_commands {
        (full_paths, String::new())
    } else if !has_paths {
        (String::new(), full_commands)
    } else {
        let half = remaining / 2;
        let initial_paths_budget = full_paths.len().min(half);
        let initial_commands_budget = remaining.saturating_sub(initial_paths_budget);
        let commands_fitted = format_commands_section(&commands, initial_commands_budget);
        let paths_budget = remaining.saturating_sub(commands_fitted.len());
        let paths_fitted = format_changed_paths_line(&status.changed_paths, paths_budget);
        (paths_fitted, commands_fitted)
    };

    let mut out = String::with_capacity(
        (paths_section.len() + commands_section.len() + scalars.len()).min(MAX_RECEIPT_BYTES),
    );
    out.push_str(&paths_section);
    out.push_str(&commands_section);
    out.push_str(&scalars);

    if out.len() > MAX_RECEIPT_BYTES {
        let mut clamped =
            truncate_utf8_prefix(&out, MAX_RECEIPT_BYTES.saturating_sub(1)).to_owned();
        if !clamped.is_empty() && !clamped.ends_with('\n') {
            clamped.push('\n');
        }
        return clamped;
    }
    out
}

fn format_changed_paths_line(paths: &[String], max_bytes: usize) -> String {
    const PREFIX: &str = "changed_paths: ";
    if paths.is_empty() || max_bytes <= PREFIX.len() + 1 {
        return String::new();
    }
    let full = format!("{PREFIX}{}\n", paths.join(", "));
    if full.len() <= max_bytes {
        return full;
    }
    let mut out = String::from(PREFIX);
    let mut included = 0usize;
    for (idx, path) in paths.iter().enumerate() {
        let rem_after = paths.len() - idx - 1;
        let suffix = if rem_after > 0 {
            format!(", ... (+{rem_after} more)\n")
        } else {
            "\n".to_owned()
        };
        let sep = if included == 0 { "" } else { ", " };
        let needed = out.len() + sep.len() + path.len() + suffix.len();
        if needed <= max_bytes {
            out.push_str(sep);
            out.push_str(path);
            included += 1;
        } else {
            break;
        }
    }
    if included == 0 {
        let room = max_bytes.saturating_sub(PREFIX.len() + 1);
        let first = truncate_prefix_with_ellipsis(&paths[0], room);
        return format!("{PREFIX}{first}\n");
    }
    let omitted = paths.len() - included;
    if omitted > 0 {
        out.push_str(&format!(", ... (+{omitted} more)\n"));
    } else {
        out.push('\n');
    }
    out
}

fn format_commands_section(commands: &[SubagentCommandSummary], max_bytes: usize) -> String {
    const HEADER: &str = "commands_run:\n";
    if commands.is_empty() || max_bytes <= HEADER.len() {
        return String::new();
    }
    let rendered: Vec<String> = commands.iter().map(format_command_entry).collect();
    let total_len: usize = HEADER.len() + rendered.iter().map(String::len).sum::<usize>();
    if total_len <= max_bytes {
        let mut out = String::with_capacity(total_len);
        out.push_str(HEADER);
        for item in rendered {
            out.push_str(&item);
        }
        return out;
    }

    // Keep the most recent commands that fit within `max_bytes`.
    let mut kept_rev = Vec::new();
    let mut used = HEADER.len();
    for entry in rendered.into_iter().rev() {
        if used + entry.len() <= max_bytes {
            used += entry.len();
            kept_rev.push(entry);
        } else if kept_rev.is_empty() {
            // Ensure at least the latest command fits by trimming its line safely.
            let room = max_bytes.saturating_sub(HEADER.len() + 1);
            if room > 0 {
                let single = entry.trim_end_matches('\n');
                let trimmed = truncate_prefix_with_ellipsis(single, room);
                kept_rev.push(format!("{trimmed}\n"));
            }
            break;
        } else {
            break;
        }
    }
    if kept_rev.is_empty() {
        return String::new();
    }
    kept_rev.reverse();
    let mut out = String::with_capacity(used);
    out.push_str(HEADER);
    for item in kept_rev {
        out.push_str(&item);
    }
    out
}

fn format_command_entry(cmd: &SubagentCommandSummary) -> String {
    let badge = if let Some(code) = cmd.exit_code {
        format!("exit {code}")
    } else if cmd.timed_out {
        "timed_out".to_owned()
    } else if cmd.background {
        "background".to_owned()
    } else if let Some(status) = cmd.status.as_deref() {
        status.to_owned()
    } else {
        "ok".to_owned()
    };
    let mut line = format!("  - [{badge}] {}\n", cmd.command);
    if let Some(tail) = cmd.tail.as_deref() {
        line.push_str("    tail: ");
        line.push_str(tail);
        line.push('\n');
    }
    line
}

fn normalize_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_FAILED_TAIL_BYTES * 4));
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn truncate_prefix_with_ellipsis(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes <= ELLIPSIS.len() {
        return truncate_utf8_prefix(text, max_bytes).to_owned();
    }
    let prefix = truncate_utf8_prefix(text, max_bytes - ELLIPSIS.len()).trim_end();
    format!("{prefix}{ELLIPSIS}")
}

fn truncate_suffix_with_ellipsis(text: &str, max_bytes: usize, force_ellipsis: bool) -> String {
    if !force_ellipsis && text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes <= ELLIPSIS.len() {
        return utf8_suffix_window(text, max_bytes).to_owned();
    }
    let suffix = utf8_suffix_window(text, max_bytes - ELLIPSIS.len()).trim_start();
    format!("{ELLIPSIS}{suffix}")
}

fn utf8_suffix_window(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}
