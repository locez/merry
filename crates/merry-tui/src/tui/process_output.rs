use crate::tui::state::ToolOutputPreview;
use merry::events::ToolOutput;
use merry::process::{ProcessOutputEnvelope, ProcessOutputStream};

const FOLDED_PREVIEW_BUDGET_LINES: usize = 5;

/// A normalized captured process stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CapturedStream {
    pub(crate) text: String,
    pub(crate) truncated: bool,
    pub(crate) utf8: Option<bool>,
}

impl From<ProcessOutputStream<'_>> for CapturedStream {
    fn from(stream: ProcessOutputStream<'_>) -> Self {
        let truncated = stream.truncated();
        let utf8 = match (stream.utf8(), stream.tail_utf8()) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true) | None) | (None, Some(true)) => Some(true),
            (None, None) => None,
        };
        let text = if stream.tail_text().is_none() && stream.log_path().is_none() {
            stream.into_text()
        } else {
            render_captured_stream_text(&stream)
        };
        Self {
            text,
            truncated,
            utf8,
        }
    }
}

fn render_captured_stream_text(stream: &ProcessOutputStream<'_>) -> String {
    let mut text = stream.text().to_owned();
    if let Some(tail) = stream.tail_text() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format_omitted_notice(
            stream.omitted_range(),
            stream.total_bytes(),
        ));
        if !tail.is_empty() {
            text.push('\n');
            text.push_str(tail);
        }
    }
    if let Some(path) = stream.log_path() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if stream.log_rotated() {
            text.push_str(&format!("[full log: {path} (rotated: .prev)]"));
        } else {
            text.push_str(&format!("[full log: {path}]"));
        }
    }
    text
}

fn format_omitted_notice(omitted_range: Option<(u64, u64)>, total_bytes: Option<u64>) -> String {
    match (omitted_range, total_bytes) {
        (Some((start, end)), Some(total)) => format!(
            "… [omitted {} bytes ({start}..{end} of {total} total)] …",
            end.saturating_sub(start)
        ),
        (Some((start, end)), None) => format!(
            "… [omitted {} bytes ({start}..{end})] …",
            end.saturating_sub(start)
        ),
        (None, Some(total)) => format!("… [middle output omitted ({total} bytes total)] …"),
        (None, None) => "… [middle output omitted] …".to_owned(),
    }
}

/// Normalized captured text. Unknown formats remain inspectable as raw text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CapturedOutput {
    Process {
        stdout: CapturedStream,
        stderr: CapturedStream,
    },
    Text(String),
}

impl CapturedOutput {
    pub(crate) fn from_tool_output(output: ToolOutput) -> Self {
        let text = match output {
            ToolOutput::Text { text } | ToolOutput::Json { json: text } => text,
        };
        match serde_json::from_str::<ProcessOutputEnvelope<'_>>(&text) {
            Ok(output) => {
                let (stdout, stderr) = output.into_streams();
                Self::Process {
                    stdout: stdout.into(),
                    stderr: stderr.into(),
                }
            }
            Err(_) => Self::Text(text),
        }
    }

    /// Copies captured text, preserving whitespace and separating stdout from stderr.
    pub(crate) fn copy_text(&self) -> String {
        match self {
            Self::Process { stdout, stderr } => {
                let mut text = stdout.text.clone();
                if !text.is_empty() && !text.ends_with('\n') && !stderr.text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&stderr.text);
                text
            }
            Self::Text(text) => text.clone(),
        }
    }
}

pub(crate) fn process_output_preview(output: &str) -> Option<ToolOutputPreview> {
    let output = serde_json::from_str::<ProcessOutputEnvelope<'_>>(output).ok()?;
    let mut lines = Vec::with_capacity(FOLDED_PREVIEW_BUDGET_LINES);
    let mut truncated = false;
    collect_preview_lines(
        output.stdout(),
        FOLDED_PREVIEW_BUDGET_LINES,
        &mut lines,
        &mut truncated,
    );
    let remaining = FOLDED_PREVIEW_BUDGET_LINES.saturating_sub(lines.len());
    collect_preview_lines(output.stderr(), remaining, &mut lines, &mut truncated);
    Some(ToolOutputPreview::new(
        lines.iter().map(String::as_str),
        truncated,
    ))
}

fn collect_preview_lines(
    stream: &ProcessOutputStream<'_>,
    budget: usize,
    out: &mut Vec<String>,
    truncated: &mut bool,
) {
    *truncated |= stream.truncated();
    let head_lines: Vec<&str> = stream
        .text()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let Some(tail_text) = stream.tail_text() else {
        if head_lines.len() > budget {
            *truncated = true;
        }
        out.extend(head_lines.into_iter().take(budget).map(str::to_owned));
        return;
    };

    *truncated = true;
    let tail_lines: Vec<&str> = tail_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if budget == 0 {
        return;
    }
    if tail_lines.is_empty() {
        out.extend(head_lines.into_iter().take(budget).map(str::to_owned));
        return;
    }
    if budget == 1 {
        if let Some(last) = tail_lines.last() {
            out.push((*last).to_owned());
        }
        return;
    }

    let notice = format_omitted_notice(stream.omitted_range(), stream.total_bytes());
    let slots_after_notice = budget - 1;
    let desired_head = if head_lines.is_empty() {
        0
    } else if slots_after_notice >= 3 {
        1
    } else {
        slots_after_notice.saturating_sub(tail_lines.len())
    };
    let tail_slots = slots_after_notice - desired_head;
    let actual_tail = tail_lines.len().min(tail_slots);
    let actual_head = head_lines.len().min(slots_after_notice - actual_tail);

    out.extend(head_lines.into_iter().take(actual_head).map(str::to_owned));
    out.push(notice);
    let tail_start = tail_lines.len() - actual_tail;
    out.extend(tail_lines.into_iter().skip(tail_start).map(str::to_owned));
}

pub(crate) fn process_exit_code(output: &str) -> Option<i64> {
    serde_json::from_str::<ProcessOutputEnvelope<'_>>(output)
        .ok()?
        .exit_code()
}
