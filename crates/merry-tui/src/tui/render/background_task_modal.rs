//! Interactive Background Process Output inspector overlay renderer and hit-tester.

use crate::tui::{
    modal_frame::{modal_rects, modal_surface_style, render_modal_frame},
    state::TuiState,
    task_dock::{BackgroundTaskOverlay, BackgroundTaskPointer},
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor,
};
use merry::process::BackgroundProcessState;
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, Paragraph, Wrap},
};

const BACKGROUND_MODAL_MAX_WIDTH: u16 = 104;
const BACKGROUND_MODAL_HEIGHT: u16 = 28;

/// Renders the interactive Background Process Output inspector overlay.
pub(crate) fn render_background_task_overlay(
    frame: &mut Frame<'_>,
    state: &TuiState,
    overlay: &BackgroundTaskOverlay,
) {
    let title = match overlay
        .output()
        .and_then(|output| output.summary().display_name())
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

    let (meta_lines, output_lines) = build_background_overlay_lines(state, overlay, body.width);
    let meta_height = u16::try_from(meta_lines.len())
        .unwrap_or(0)
        .min(body.height);
    if meta_height > 0 {
        frame.render_widget(
            Paragraph::new(meta_lines).style(bg_style),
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
        let total_rows = Paragraph::new(output_lines.clone())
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
            Paragraph::new(output_lines)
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
    // Action bar sits on row 2 of body (after status + command rows).
    if position.y == body.y.saturating_add(2) {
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
    let _ = state;
    None
}

fn build_background_overlay_lines(
    state: &TuiState,
    overlay: &BackgroundTaskOverlay,
    width: u16,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let muted = semantic_style(state, SemanticColor::Muted);
    let focus = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    let error = semantic_style(state, SemanticColor::Error).add_modifier(Modifier::BOLD);
    let assistant = semantic_style(state, SemanticColor::Assistant);
    let secondary = semantic_style(state, SemanticColor::TextSecondary);
    let max_w = usize::from(width).max(8);

    let mut meta = Vec::new();
    if let Some(output) = overlay.output() {
        let summary = output.summary();
        let state_color = match summary.state() {
            BackgroundProcessState::Running { .. } => SemanticColor::Focus,
            BackgroundProcessState::Exited { code: 0 } => SemanticColor::Success,
            _ => SemanticColor::Warning,
        };
        meta.push(Line::from(vec![
            Span::styled("Status: ".to_owned(), muted),
            Span::styled(
                summary.state().label(),
                semantic_style(state, state_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("   cwd: {}", summary.cwd().unwrap_or(".")), muted),
        ]));
        let cmd = summary
            .command()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        meta.push(Line::from(vec![
            Span::styled("Command: ".to_owned(), muted),
            Span::styled(truncate_columns(&cmd, max_w.saturating_sub(9)), assistant),
        ]));
    } else if let Some(err) = overlay.error() {
        meta.push(Line::from(Span::styled(err.to_owned(), error)));
        meta.push(Line::from(""));
    } else {
        meta.push(Line::from(Span::styled(
            "Loading output…".to_owned(),
            muted,
        )));
        meta.push(Line::from(""));
    }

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

    let mut body_lines = Vec::new();
    if let Some(output) = overlay.output() {
        let stdout = output.stdout();
        let stderr = output.stderr();
        if !stdout.is_empty() {
            for line in stdout.lines() {
                body_lines.push(Line::from(Span::styled(
                    crate::text::without_control_chars(line),
                    assistant,
                )));
            }
        }
        if !stderr.is_empty() {
            if !body_lines.is_empty() {
                body_lines.push(Line::from(""));
                body_lines.push(Line::from(Span::styled("stderr:".to_owned(), error)));
            }
            for line in stderr.lines() {
                body_lines.push(Line::from(Span::styled(
                    crate::text::without_control_chars(line),
                    secondary,
                )));
            }
        }
        if body_lines.is_empty() {
            body_lines.push(Line::from(Span::styled(
                "(no output captured yet)".to_owned(),
                muted,
            )));
        }
        if output.stdout_truncated() || output.stderr_truncated() {
            body_lines.push(Line::from(Span::styled(
                "(capture reached byte limit)".to_owned(),
                muted,
            )));
        }
    }
    (meta, body_lines)
}
