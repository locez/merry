//! Interactive Background Process Output inspector overlay renderer and hit-tester.

use crate::tui::{
    modal_frame::{modal_rects, modal_surface_style, render_modal_frame},
    state::TuiState,
    task_dock::{BackgroundTaskOverlay, BackgroundTaskPointer},
    text_wrap::{StyledTextPart, semantic_style, truncate_columns, wrap_styled_parts},
    theme::SemanticColor,
};
use merry::process::{BackgroundProcessState, BackgroundStreamWindow};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

const BACKGROUND_MODAL_MAX_WIDTH: u16 = 104;
const BACKGROUND_MODAL_HEIGHT: u16 = 28;

struct BackgroundOverlayLayout {
    meta: Vec<Line<'static>>,
    body: Vec<Line<'static>>,
    action_row: usize,
}

/// Renders the interactive Background Process Output inspector overlay.
pub(crate) fn render_background_task_overlay(
    frame: &mut Frame<'_>,
    state: &TuiState,
    overlay: &BackgroundTaskOverlay,
) {
    let title = match overlay
        .output()
        .and_then(|output| output.summary.display_name())
    {
        Some(name) => format!("Background task {name} ({})", overlay.process_id()),
        None => format!("Background task {}", overlay.process_id()),
    };
    let modal = modal_rects(
        frame.area(),
        BACKGROUND_MODAL_MAX_WIDTH,
        BACKGROUND_MODAL_HEIGHT,
    );
    render_modal_frame(
        frame,
        state,
        modal,
        &title,
        SemanticColor::BorderFocus,
        true,
    );
    let body = modal.inner;
    if body.is_empty() {
        return;
    }

    let bg_style = modal_surface_style(state);
    frame.render_widget(Block::default().style(bg_style), body);

    let layout = build_background_overlay_layout(state, overlay, body.width);
    let meta_height = u16::try_from(layout.meta.len())
        .unwrap_or(0)
        .min(body.height);
    if meta_height > 0 {
        frame.render_widget(
            Paragraph::new(layout.meta).style(bg_style),
            Rect::new(body.x, body.y, body.width, meta_height),
        );
    }

    let footer_height = u16::from(body.height > meta_height + 2);
    let output_area = Rect {
        x: body.x,
        y: body.y.saturating_add(meta_height),
        width: body.width,
        height: body.height.saturating_sub(meta_height + footer_height),
    };
    if !output_area.is_empty() {
        let total_rows = Paragraph::new(layout.body.clone())
            .wrap(Wrap { trim: false })
            .line_count(output_area.width);
        let max_scroll = total_rows.saturating_sub(usize::from(output_area.height));
        overlay.set_max_scroll(max_scroll);
        let scroll = if overlay.follow_tail() {
            max_scroll
        } else {
            overlay.scroll().min(max_scroll)
        };
        let has_scrollbar = max_scroll > 0 && output_area.width >= 4;
        let text_area = Rect::new(
            output_area.x,
            output_area.y,
            output_area.width.saturating_sub(u16::from(has_scrollbar)),
            output_area.height,
        );
        let scroll_u16 = u16::try_from(scroll).unwrap_or(u16::MAX);
        frame.render_widget(
            Paragraph::new(layout.body)
                .wrap(Wrap { trim: false })
                .scroll((scroll_u16, 0))
                .style(bg_style),
            text_area,
        );
        if has_scrollbar {
            crate::tui::modal_frame::render_scrollbar(
                frame,
                state,
                output_area,
                total_rows,
                usize::from(output_area.height),
                scroll,
                true,
            );
        }
    }
    if footer_height > 0 {
        let hint = if overlay.is_running() {
            "↑↓ Scroll   R Refresh   X Stop   Esc Close"
        } else {
            "↑↓ Scroll   R Refresh   Esc Close"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                semantic_style(state, SemanticColor::Muted).patch(bg_style),
            ))),
            Rect::new(body.x, body.bottom().saturating_sub(1), body.width, 1),
        );
    }
}

/// Resolves pointer hits inside the Background Process Output inspector overlay.
pub(crate) fn background_task_overlay_pointer(
    state: &TuiState,
    overlay: &BackgroundTaskOverlay,
    area: Rect,
    position: Position,
) -> Option<BackgroundTaskPointer> {
    let modal = modal_rects(area, BACKGROUND_MODAL_MAX_WIDTH, BACKGROUND_MODAL_HEIGHT);
    if modal.close_hit(position) || modal.backdrop_hit(position) {
        return Some(BackgroundTaskPointer::Close);
    }
    let body = modal.inner;
    if !body.contains(position) {
        return None;
    }
    let layout = build_background_overlay_layout(state, overlay, body.width);
    let action_y = body
        .y
        .saturating_add(u16::try_from(layout.action_row).unwrap_or(u16::MAX));
    if layout.action_row < usize::from(body.height) && position.y == action_y {
        let labels: &[&str] = if overlay.is_running() {
            &["Refresh", "Stop process", "Close"]
        } else {
            &["Refresh", "Close"]
        };
        if let Some(hit) =
            crate::tui::click_target::chip_hit(Position::new(body.x, position.y), labels, position)
        {
            return match (overlay.is_running(), hit) {
                (_, 0) => Some(BackgroundTaskPointer::Refresh),
                (true, 1) => Some(BackgroundTaskPointer::Stop),
                (true, 2) | (false, 1) => Some(BackgroundTaskPointer::Close),
                _ => None,
            };
        }
    }
    None
}

fn build_background_overlay_layout(
    state: &TuiState,
    overlay: &BackgroundTaskOverlay,
    width: u16,
) -> BackgroundOverlayLayout {
    let muted = semantic_style(state, SemanticColor::Muted);
    let focus = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    let error = semantic_style(state, SemanticColor::Error).add_modifier(Modifier::BOLD);
    let assistant = semantic_style(state, SemanticColor::Assistant);
    let secondary = semantic_style(state, SemanticColor::TextSecondary);
    let max_w = usize::from(width).max(8);

    let mut meta = Vec::new();
    if let Some(output) = overlay.output() {
        let summary = &output.summary;
        let state_color = match summary.state() {
            BackgroundProcessState::Running { .. } => SemanticColor::Focus,
            BackgroundProcessState::Exited { code: 0 } => SemanticColor::Success,
            _ => SemanticColor::Warning,
        };
        let status_label = summary.state().label();
        let status_prefix_w = 8 + UnicodeWidthStr::width(status_label.as_str());
        let cwd_budget = max_w.saturating_sub(status_prefix_w + 8);
        let mut status_spans = vec![
            Span::styled("Status: ".to_owned(), muted),
            Span::styled(
                status_label,
                semantic_style(state, state_color).add_modifier(Modifier::BOLD),
            ),
        ];
        if cwd_budget > 0 {
            status_spans.push(Span::styled(
                format!(
                    "   cwd: {}",
                    truncate_columns(summary.cwd().unwrap_or("."), cwd_budget)
                ),
                muted,
            ));
        }
        meta.push(Line::from(status_spans));

        let cmd = summary
            .command()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        meta.push(Line::from(vec![
            Span::styled("Command: ".to_owned(), muted),
            Span::styled(truncate_columns(&cmd, max_w.saturating_sub(9)), assistant),
        ]));

        let stdout_total = output.stdout.total_bytes.max(summary.stdout_bytes());
        let stderr_total = output.stderr.total_bytes.max(summary.stderr_bytes());
        let totals = format!(
            "stdout {} · stderr {}",
            format_human_bytes(stdout_total),
            format_human_bytes(stderr_total),
        );
        meta.push(Line::from(vec![
            Span::styled("Output: ".to_owned(), muted),
            Span::styled(
                truncate_columns(&totals, max_w.saturating_sub(8)),
                assistant,
            ),
        ]));

        for (label, window) in [
            ("Stdout log: ", &output.stdout),
            ("Stderr log: ", &output.stderr),
        ] {
            if let Some(path) = window.log_path.as_deref() {
                let value = if window.log_rotated {
                    format!("{} (rotated: .prev)", path.display())
                } else {
                    path.display().to_string()
                };
                push_wrapped_labeled_lines(&mut meta, label, muted, &value, secondary, max_w);
            }
        }
    } else if overlay.error().is_none() {
        meta.push(Line::from(Span::styled(
            "Loading output…".to_owned(),
            muted,
        )));
    }

    if let Some(err) = overlay.error() {
        push_wrapped_labeled_lines(&mut meta, "Error: ", error, err, error, max_w);
    }

    let action_row = meta.len();
    let mut actions = vec![Span::styled("[Refresh]".to_owned(), focus)];
    if overlay.is_running() {
        actions.push(Span::raw("  "));
        actions.push(Span::styled("[Stop process]".to_owned(), error));
    }
    actions.push(Span::raw("  "));
    actions.push(Span::styled("[Close]".to_owned(), muted));
    meta.push(Line::from(actions));
    meta.push(Line::from(Span::styled(
        "─".repeat(max_w),
        semantic_style(state, SemanticColor::Border),
    )));

    let mut body = Vec::new();
    if let Some(output) = overlay.output() {
        append_background_stream_lines(&mut body, None, &output.stdout, assistant, muted, error);
        if !output.stderr.text.is_empty()
            || output.stderr.start_offset > 0
            || output.stderr.non_utf8
        {
            if !body.is_empty() {
                body.push(Line::from(""));
            }
            append_background_stream_lines(
                &mut body,
                Some("stderr:"),
                &output.stderr,
                secondary,
                muted,
                error,
            );
        }
        if body.is_empty() {
            body.push(Line::from(Span::styled(
                "(no output captured yet)".to_owned(),
                muted,
            )));
        }
    }

    BackgroundOverlayLayout {
        meta,
        body,
        action_row,
    }
}

fn append_background_stream_lines(
    body: &mut Vec<Line<'static>>,
    header: Option<&str>,
    window: &BackgroundStreamWindow,
    text_style: Style,
    muted: Style,
    header_style: Style,
) {
    if window.text.is_empty() && window.start_offset == 0 && !window.non_utf8 {
        return;
    }
    if let Some(label) = header {
        body.push(Line::from(Span::styled(label.to_owned(), header_style)));
    }
    if window.start_offset > 0 {
        body.push(Line::from(Span::styled(
            format!(
                "… showing latest tail from {} of {}",
                format_human_bytes(window.start_offset),
                format_human_bytes(window.total_bytes),
            ),
            muted,
        )));
    }
    for line in window.text.lines() {
        body.push(Line::from(Span::styled(
            crate::text::without_control_chars(line),
            text_style,
        )));
    }
    if window.non_utf8 {
        body.push(Line::from(Span::styled(
            "(non-UTF-8 bytes shown as U+FFFD)".to_owned(),
            muted,
        )));
    }
}

fn push_wrapped_labeled_lines(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    label_style: Style,
    value: &str,
    value_style: Style,
    max_width: usize,
) {
    let width = u16::try_from(max_width.max(1)).unwrap_or(u16::MAX);
    lines.extend(wrap_styled_parts(
        vec![
            StyledTextPart::new(label.to_owned(), label_style, false),
            StyledTextPart::new(
                crate::text::without_control_chars(value),
                value_style,
                false,
            ),
        ],
        width,
    ));
}

fn format_human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{} KiB", bytes.saturating_add(KIB / 2) / KIB)
    } else if bytes < GIB {
        format!("{} MiB", bytes.saturating_add(MIB / 2) / MIB)
    } else {
        format!("{} GiB", bytes.saturating_add(GIB / 2) / GIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{
        keymap::Keymap,
        overlay::Overlay,
        render::{render_to_buffer, render_to_text},
        theme::TuiTheme,
    };
    use merry::process::{
        BackgroundProcessId, BackgroundProcessLookupError, BackgroundProcessSummary,
        BackgroundReadResult,
    };
    use std::path::PathBuf;

    fn sample_read_result(
        id: &str,
        running: bool,
        stdout_log: Option<PathBuf>,
        rotated: bool,
    ) -> BackgroundReadResult {
        let state = if running {
            BackgroundProcessState::Running { pid: 4242 }
        } else {
            BackgroundProcessState::Exited { code: 0 }
        };
        BackgroundReadResult {
            summary: BackgroundProcessSummary::new(
                BackgroundProcessId::new(id).unwrap(),
                "cargo test --workspace --all-targets",
                Some("crates/merry-tui".to_owned()),
                state,
            )
            .with_display_name(Some("workspace tests".to_owned()))
            .with_output_bytes(128 * 1024, 4 * 1024),
            stdout: BackgroundStreamWindow {
                start_offset: 64 * 1024,
                next_offset: 128 * 1024,
                total_bytes: 128 * 1024,
                skipped_bytes: 0,
                log_path: stdout_log,
                log_rotated: rotated,
                text: "test result: ok. 42 passed\n".to_owned(),
                eof: !running,
                non_utf8: false,
            },
            stderr: BackgroundStreamWindow {
                start_offset: 0,
                next_offset: 4 * 1024,
                total_bytes: 4 * 1024,
                skipped_bytes: 0,
                log_path: None,
                log_rotated: false,
                text: "warning: sample diagnostic\n".to_owned(),
                eof: !running,
                non_utf8: false,
            },
            waited_ms: 0,
        }
    }

    fn find_chip_position(buffer: &ratatui::buffer::Buffer, needle: &str) -> Option<Position> {
        let area = buffer.area;
        for y in area.y..area.y + area.height {
            let mut row = String::new();
            let mut cols = Vec::new();
            for x in area.x..area.x + area.width {
                let start = row.len();
                row.push_str(buffer[(x, y)].symbol());
                cols.push((start, x));
            }
            if let Some(byte_idx) = row.find(needle)
                && let Some(&(_, col)) = cols.iter().find(|&&(start, _)| start == byte_idx)
            {
                return Some(Position::new(col, y));
            }
        }
        None
    }

    #[test]
    fn eighty_col_modal_renders_totals_full_wrapped_log_path_and_keeps_action_hits_aligned() {
        let mut state = TuiState::new(
            "/repo".into(),
            "gpt-test".to_owned(),
            Keymap::default(),
            TuiTheme::default(),
        );
        let long_log = "/var/folders/xx/session-cache-dir/T/merry-logs-9f8a7b/bg-12-stdout.log";
        state.open_background_task_inspect("bg-12".to_owned());
        let generation = state.begin_background_task_inspect_read(true).unwrap();
        assert!(state.apply_background_task_inspect_completion(
            "bg-12",
            generation,
            Ok(sample_read_result(
                "bg-12",
                true,
                Some(PathBuf::from(long_log)),
                true,
            )),
        ));

        let rendered = render_to_text(&state, 80, 24);
        assert!(rendered.contains("running pid 4242"), "{rendered}");
        assert!(
            rendered.contains("stdout 128 KiB · stderr 4 KiB"),
            "{rendered}"
        );
        assert!(
            rendered.contains("test result: ok. 42 passed"),
            "{rendered}"
        );
        // Verify the full long wrapped path and rotated note appear without clipping.
        let inner_joined: String = rendered
            .lines()
            .map(|line| line.trim().trim_matches('│').trim())
            .collect::<Vec<_>>()
            .join(" ");
        let inner_compact: String = rendered
            .lines()
            .map(|line| line.trim().trim_matches('│').trim())
            .collect();
        assert!(
            inner_compact.contains(long_log),
            "full path clipped:\n{rendered}"
        );
        assert!(
            inner_joined.contains("(rotated: .prev)"),
            "rotated note clipped:\n{rendered}"
        );

        // Verify pointer hit-testing still hits the wrapped action bar row accurately.
        let buffer = render_to_buffer(&state, 80, 24);
        let area = Rect::new(0, 0, 80, 24);
        let Some(Overlay::BackgroundTaskInspect(overlay)) = state.overlay() else {
            panic!("modal open");
        };
        let refresh_pos = find_chip_position(&buffer, "[Refresh]").expect("refresh chip");
        let stop_pos = find_chip_position(&buffer, "[Stop process]").expect("stop chip");
        let close_pos = find_chip_position(&buffer, "[Close]").expect("close chip");
        assert_eq!(
            background_task_overlay_pointer(&state, overlay, area, refresh_pos),
            Some(BackgroundTaskPointer::Refresh)
        );
        assert_eq!(
            background_task_overlay_pointer(&state, overlay, area, stop_pos),
            Some(BackgroundTaskPointer::Stop)
        );
        assert_eq!(
            background_task_overlay_pointer(&state, overlay, area, close_pos),
            Some(BackgroundTaskPointer::Close)
        );

        // Human-byte formatting saturates cleanly at u64::MAX without overflow.
        assert_eq!(format_human_bytes(0), "0 B");
        assert_eq!(format_human_bytes(1536), "2 KiB");
        assert_eq!(format_human_bytes(u64::MAX), "17179869183 GiB");
    }

    #[test]
    fn lookup_error_banner_remains_visible_alongside_previously_loaded_output() {
        let mut state = TuiState::new(
            "/repo".into(),
            "gpt-test".to_owned(),
            Keymap::default(),
            TuiTheme::default(),
        );
        state.open_background_task_inspect("bg-pruned".to_owned());
        let gen1 = state.begin_background_task_inspect_read(true).unwrap();
        assert!(state.apply_background_task_inspect_completion(
            "bg-pruned",
            gen1,
            Ok(sample_read_result("bg-pruned", false, None, false)),
        ));

        // Later refresh hits LookupError after exited process was pruned beyond max_exited_retained.
        let gen2 = state.begin_background_task_inspect_read(true).unwrap();
        let lookup_err = BackgroundProcessLookupError::new(
            BackgroundProcessId::new("bg-pruned").unwrap(),
            vec![BackgroundProcessId::new("bg-live").unwrap()],
        );
        assert!(state.apply_background_task_inspect_completion("bg-pruned", gen2, Err(lookup_err)));

        let rendered = render_to_text(&state, 80, 24);
        let normalized: String = rendered
            .lines()
            .map(|line| line.trim().trim_matches('│').trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            normalized.contains("No background process `bg-pruned`. Known: bg-live."),
            "lookup error banner was hidden:\n{rendered}"
        );
        assert!(
            rendered.contains("test result: ok. 42 passed"),
            "previous output should remain visible beneath error banner:\n{rendered}"
        );
    }
}
