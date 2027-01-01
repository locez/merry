//! Compact model-facing text formatting for background process tool results.

use super::BackgroundReadMode;
use crate::{
    BackgroundProcessState, BackgroundProcessStop, BackgroundProcessSummary, BackgroundReadResult,
    BackgroundReadStream, BackgroundStreamWindow,
    process::{NON_UTF8_GUIDANCE, SPOOLED_LOG_INSPECTION_GUIDANCE, collapse_carriage_returns},
};

pub(super) struct ReadFormatInput<'a> {
    pub(super) result: &'a BackgroundReadResult,
    pub(super) mode: BackgroundReadMode,
    pub(super) stream: BackgroundReadStream,
    pub(super) yielded_for_steer: bool,
    pub(super) previously_terminal_reported: bool,
}

pub(super) fn format_list(processes: &[BackgroundProcessSummary]) -> String {
    if processes.is_empty() {
        return "No background processes.".to_owned();
    }
    processes
        .iter()
        .map(|p| {
            let bytes = format!(
                "(stdout: {} B, stderr: {} B)",
                p.stdout_bytes(),
                p.stderr_bytes()
            );
            match p.display_name() {
                Some(name) => format!(
                    "{} ({name}) {} {bytes} {}",
                    p.id(),
                    p.state().label(),
                    p.command()
                ),
                None => format!("{} {} {bytes} {}", p.id(), p.state().label(), p.command()),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn format_stop(stopped: &BackgroundProcessStop) -> String {
    let summary = stopped.summary();
    if stopped.changed() {
        format!("{} killed", summary.id())
    } else {
        format!("{} already {}", summary.id(), summary.state().label())
    }
}

pub(super) fn format_read_result(input: &ReadFormatInput<'_>) -> String {
    let summary = &input.result.summary;
    let is_running = matches!(summary.state(), BackgroundProcessState::Running { .. });
    let inc_out = matches!(
        input.stream,
        BackgroundReadStream::Both | BackgroundReadStream::Stdout
    );
    let inc_err = matches!(
        input.stream,
        BackgroundReadStream::Both | BackgroundReadStream::Stderr
    );
    let has_content = (inc_out
        && (!input.result.stdout.text.is_empty() || input.result.stdout.skipped_bytes > 0))
        || (inc_err
            && (!input.result.stderr.text.is_empty() || input.result.stderr.skipped_bytes > 0));
    let out_total = if inc_out {
        input.result.stdout.total_bytes.max(summary.stdout_bytes())
    } else {
        summary.stdout_bytes()
    };
    let err_total = if inc_err {
        input.result.stderr.total_bytes.max(summary.stderr_bytes())
    } else {
        summary.stderr_bytes()
    };

    // Compress steady-state empty delta polls to one line regardless of sticky spool flags,
    // while preserving the first terminal exit observation.
    if input.mode == BackgroundReadMode::Delta
        && !has_content
        && !input.yielded_for_steer
        && (is_running || input.previously_terminal_reported)
    {
        let suffix = if input.result.waited_ms > 0 {
            format!(" after {}ms", input.result.waited_ms)
        } else {
            String::new()
        };
        return format!(
            "{} {} | no new output{suffix} (stdout: {out_total} B, stderr: {err_total} B)",
            summary.id(),
            summary.state().label(),
        );
    }

    let mut out = format!("{} {}", summary.id(), summary.state().label());
    match (input.mode, input.result.waited_ms) {
        (BackgroundReadMode::Tail, 0) => out.push_str(" (tail)"),
        (BackgroundReadMode::Tail, ms) => out.push_str(&format!(" (tail, waited {ms}ms)")),
        (BackgroundReadMode::Delta, 0) => {}
        (BackgroundReadMode::Delta, ms) => out.push_str(&format!(" (waited {ms}ms)")),
    }
    out.push_str("\ncommand: ");
    out.push_str(summary.command());

    if input.yielded_for_steer {
        out.push_str(if is_running {
            "\nnote: wait yielded early for steering message; process still running"
        } else {
            "\nnote: wait yielded early for steering message; process finished"
        });
    }

    let (mut rendered, mut any_non_utf8, mut any_log_path) = (false, false, false);
    for (include, name, win) in [
        (inc_out, "stdout", &input.result.stdout),
        (inc_err, "stderr", &input.result.stderr),
    ] {
        if include {
            let (r, nu, lp) = append_stream_window(&mut out, name, win, input.mode);
            rendered |= r;
            any_non_utf8 |= nu;
            any_log_path |= lp;
        }
    }

    if !rendered {
        let label = match summary.state() {
            BackgroundProcessState::Running { .. } if input.mode == BackgroundReadMode::Tail => {
                "no output yet"
            }
            BackgroundProcessState::Running { .. } => "0 unread bytes so far",
            BackgroundProcessState::Exited { .. } => "process exited with 0 unread bytes",
            BackgroundProcessState::Killed => "process killed with 0 unread bytes",
        };
        out.push_str(&format!(
            "\n{label} (stdout: {out_total} B, stderr: {err_total} B)"
        ));
    }

    let mut guidance = Vec::with_capacity(2);
    if any_non_utf8 {
        guidance.push(NON_UTF8_GUIDANCE);
    }
    if any_log_path {
        guidance.push(SPOOLED_LOG_INSPECTION_GUIDANCE);
    }
    if !guidance.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("guidance:\n");
        out.push_str(&guidance.join(" "));
    }
    out
}

fn append_stream_window(
    out: &mut String,
    name: &str,
    window: &BackgroundStreamWindow,
    mode: BackgroundReadMode,
) -> (bool, bool, bool) {
    let show_log_path = window.log_path.as_deref().filter(|_| {
        window.skipped_bytes > 0
            || window.total_bytes > u64::try_from(window.text.len()).unwrap_or(u64::MAX)
            || mode == BackgroundReadMode::Tail
    });
    let has_content = !window.text.is_empty() || window.skipped_bytes > 0;
    if !has_content && !(mode == BackgroundReadMode::Tail && show_log_path.is_some()) {
        return (false, false, false);
    }

    if !out.ends_with('\n') {
        out.push('\n');
    }
    let show_range = mode == BackgroundReadMode::Tail
        || window.skipped_bytes > 0
        || window.start_offset > 0
        || window.next_offset < window.total_bytes;
    let mut meta = Vec::with_capacity(3);
    if show_range {
        meta.push(format!(
            "bytes {}..{} of {}",
            window.start_offset, window.next_offset, window.total_bytes
        ));
    }
    if window.skipped_bytes > 0 {
        meta.push(format!("skipped {} B", window.skipped_bytes));
    }
    if window.non_utf8 {
        meta.push("non-UTF-8".to_owned());
    }
    if meta.is_empty() {
        out.push_str(&format!("{name}:\n"));
    } else {
        out.push_str(&format!("{name} ({}):\n", meta.join(", ")));
    }
    out.push_str(&collapse_carriage_returns(&window.text));

    let log_path_shown = if let Some(path) = show_log_path {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        let display = path.to_string_lossy();
        if window.log_rotated {
            out.push_str(&format!(
                "full log: {display} (rotated; older segment in {display}.prev)"
            ));
        } else {
            out.push_str(&format!("full log: {display}"));
        }
        true
    } else {
        false
    };
    (true, window.non_utf8, log_path_shown)
}
