//! Coordinates focused renderers over the single TUI state snapshot.

use crate::tui::{
    click_target::{status_actions, status_chip_line, status_chips},
    layout::{BottomPaneHeights, TimelineRects, ViewportProfile, cockpit_layout},
    motion::{self, MotionClock},
    overlay_render,
    render::composer::{composer_inner_columns, render_input},
    render::composer_popups::completion_lines,
    state::TuiState,
    status::{HeaderSegment, build_header_layout_for_state},
    text_wrap::{semantic_style, truncate_columns, truncate_styled_spans},
    theme::SemanticColor,
};
#[cfg(test)]
pub(crate) use command_style::command_spans;
pub(crate) use comment_marks::{comment_mark_at, quote_occurrence};
pub(crate) use composer::{
    composer_side_pad_str, composer_text_rect, pane_heights_for_area, styled_input_lines,
};
#[cfg(test)]
use ratatui::layout::Position;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use std::time::Instant;
pub(crate) use timeline::{prepare_timeline_viewport, render_timeline_pane};
#[cfg(test)]
pub(crate) use timeline_layout::timeline_content_region;
pub(crate) use timeline_pointer::{
    TimelineMouseDown, timeline_expanded_command_header_at, timeline_link_at, timeline_mouse_down,
    timeline_task_dock_rect, timeline_text_area, timeline_todo_dock_rect,
};
pub(crate) use user_shell_rows::UserShellCardAction;

mod activity;
pub(crate) mod activity_strip;
mod command_rows;
mod command_style;
mod comment_marks;
mod mcp_style;
pub(crate) use pending_queue::{PendingQueuePointer, pending_queue_pointer_at};
mod pending_queue;
mod sticky;
mod subagent_crew;
pub(crate) use subagent_crew::format_subagent_activity_summary;
pub(crate) mod task_dock;
mod tool_batch;
mod tool_editorial;
mod user_shell_rows;

pub(crate) mod background_task_modal;
mod composer;
mod composer_popups;

mod timeline;
pub(crate) mod timeline_cache;
pub(crate) mod timeline_layout;
mod timeline_pointer;
mod welcome;

pub(crate) const STATUS_HEIGHT: u16 = 1;

const HEADER_HEIGHT: u16 = 1;

/// Single source of truth for main cockpit geometry shared by rendering,
/// pointer hit-testing, scrolling, and viewport preparation.
pub(crate) fn cockpit_rects(size: ratatui::layout::Size, state: &TuiState) -> TimelineRects {
    let area = Rect::new(0, 0, size.width, size.height);
    let profile = ViewportProfile::for_area(area);
    let heights = pane_heights_for_area(state, area);
    cockpit_layout(
        area,
        profile,
        BottomPaneHeights {
            queue: heights.queue,
            completion: heights.completion,
            plan_banner: heights.plan_banner,
            permission_dock: heights.permission_dock,
            input: heights.input,
            status: STATUS_HEIGHT,
        },
    )
}

/// Captures the visible timeline anchor before drawing or processing subsequent updates.
pub(crate) fn prepare_viewport(state: &mut TuiState, size: ratatui::layout::Size) {
    let area = Rect::new(0, 0, size.width, size.height);
    let profile = ViewportProfile::for_area(area);
    state.set_composer_columns(composer_inner_columns(profile.spine.width));
    state.sync_viewport_size(size);
    super::command_details::prepare_viewport(state, area);
    super::plan_view::prepare_viewport(state, area);
    super::handoff_view::prepare_viewport(state, area);
    super::subagent_view::prepare_viewport(state, area);
    if let Some(super::overlay::Overlay::SessionPicker(picker)) = state.overlay_mut() {
        let (is_compact, max_scroll) = super::session_picker::session_picker_viewport_metrics(
            area,
            picker,
            super::session_list::now_unix_ms(),
        );
        picker.sync_viewport(is_compact, max_scroll);
    }
    let rects = cockpit_rects(size, state);
    let selection_needs_validation = state.text_selection().is_some()
        && !(state.overlay().is_none()
            && state
                .text_selection()
                .is_some_and(|selection| selection.terminal_size() == size));
    if selection_needs_validation {
        state.validate_text_selection_area(timeline_pointer::timeline_text_area(
            state,
            rects.timeline,
            rects.profile,
        ));
    }
    if state.text_selection().is_none() {
        timeline::prepare_timeline_viewport(state, rects.timeline);
    }
}

pub(crate) fn render(frame: &mut Frame<'_>, state: &TuiState) {
    let rects = cockpit_rects(frame.area().as_size(), state);

    if let Some(bg) = state.theme().bg_color(SemanticColor::Background) {
        frame.render_widget(
            Block::default().style(Style::default().bg(bg)),
            frame.area(),
        );
    }

    render_header(frame, state, rects.header);
    if rects.timeline.width > 0 && rects.timeline.height > 0 {
        render_timeline_pane(frame, state, rects.timeline, true);
    }

    if let Some(queue_region) = rects.queue {
        pending_queue::render_pending_queue(frame, state, queue_region);
    }
    if rects.completion.height > 0 {
        frame.render_widget(
            Paragraph::new(completion_lines(state, rects.completion)),
            rects.completion,
        );
    }
    if let Some(banner_region) = rects.plan_banner {
        super::plan_view::render_plan_approval_banner(frame, state, banner_region);
    }
    if let (Some(dock), Some(dock_region)) = (state.permission_dock(), rects.permission_dock) {
        super::permission_render::render_permission_dock(frame, state, dock, dock_region);
    } else {
        render_input(frame, state, rects.input);
    }
    render_status(frame, state, rects.status);
    overlay_render::render_overlay(frame, state);
}

#[cfg(test)]
pub(crate) fn render_to_text(state: &TuiState, width: u16, height: u16) -> String {
    let buffer = render_to_buffer(state, width, height);
    let area = buffer.area;
    let mut text = String::new();
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            text.push_str(buffer[(x, y)].symbol());
        }
        text.push('\n');
    }
    text
}

#[cfg(test)]
pub(crate) fn render_to_buffer(
    state: &TuiState,
    width: u16,
    height: u16,
) -> ratatui::buffer::Buffer {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal should build");
    terminal
        .draw(|frame| render(frame, state))
        .expect("test render should draw");

    terminal.backend().buffer().clone()
}

#[cfg(test)]
pub(crate) fn render_to_buffer_and_cursor(
    state: &TuiState,
    width: u16,
    height: u16,
) -> (ratatui::buffer::Buffer, Position) {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal should build");
    terminal
        .draw(|frame| render(frame, state))
        .expect("test render should draw");

    (
        terminal.backend().buffer().clone(),
        terminal.backend().cursor_position(),
    )
}

fn render_header(frame: &mut Frame<'_>, state: &TuiState, region: Rect) {
    if region.is_empty() {
        return;
    }
    let layout = build_header_layout_for_state(state, region.width);
    let bg_style = header_background_style(state);
    let sep_style = semantic_style(state, SemanticColor::Muted).patch(bg_style);
    let mut spans = Vec::new();
    if layout.left_pad > 0 {
        spans.push(Span::styled(
            " ".repeat(usize::from(layout.left_pad)),
            bg_style,
        ));
    }
    spans.push(Span::styled(
        crate::tui::status::HEADER_BRAND_MARK,
        semantic_style(state, SemanticColor::Status)
            .add_modifier(Modifier::BOLD)
            .patch(bg_style),
    ));
    // Every left segment follows the brand mark or its predecessor with the
    // usual two-space gap. The telemetry group keeps that gap as its minimum
    // and is pushed to the right inner edge by the width the layout computed.
    for segment in &layout.segments {
        spans.push(Span::styled("  ", bg_style));
        push_header_segment(&mut spans, segment, state, bg_style);
    }
    for (index, segment) in layout.telemetry.iter().enumerate() {
        if index == 0 {
            spans.push(Span::styled(" ".repeat(layout.telemetry_gap), bg_style));
        } else {
            spans.push(Span::styled(" · ", sep_style));
        }
        push_header_segment(&mut spans, segment, state, bg_style);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(bg_style), region);
}

fn push_header_segment<'a>(
    spans: &mut Vec<Span<'a>>,
    segment: &'a HeaderSegment,
    state: &TuiState,
    bg_style: Style,
) {
    let mut style = semantic_style(state, segment.color).patch(bg_style);
    if segment.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if segment.underlined {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if segment.dim {
        style = style.add_modifier(Modifier::DIM);
    }
    spans.push(Span::styled(segment.text.as_str(), style));
}

fn header_background_style(state: &TuiState) -> Style {
    state
        .theme()
        .bg_color(SemanticColor::HeaderBackground)
        .map_or_else(Style::default, |color| Style::default().bg(color))
}

fn status_background_style(state: &TuiState) -> Style {
    state
        .theme()
        .bg_color(SemanticColor::StatusBackground)
        .map_or_else(Style::default, |color| Style::default().bg(color))
}

fn render_status(frame: &mut Frame<'_>, state: &TuiState, region: Rect) {
    state.record_status_bar_width(region.width);
    if region.is_empty() {
        return;
    }
    let bg_style = status_background_style(state);
    frame.render_widget(Block::default().style(bg_style), region);

    let left_pad = if region.width >= 40 { " " } else { "" };
    if let Some(feedback) = state.clipboard_feedback() {
        let color = if feedback.failed {
            SemanticColor::Error
        } else {
            SemanticColor::Focus
        };
        let text = format!("{left_pad}{}", feedback.message);
        frame.render_widget(
            Paragraph::new(truncate_columns(&text, usize::from(region.width)))
                .style(semantic_style(state, color).patch(bg_style)),
            region,
        );
        return;
    }

    let chips = status_chips(state, region, &status_actions(state));
    let right_pad = usize::from(region.width >= 40);
    let chip_start_offset = chips.first().map_or(
        usize::from(region.width).saturating_sub(right_pad),
        |(_, chip)| usize::from(chip.x.saturating_sub(region.x)),
    );
    let text_limit = chips
        .first()
        .map_or(usize::from(region.width), |(_, chip)| {
            usize::from(chip.x.saturating_sub(region.x).saturating_sub(1))
        });
    let text_width = u16::try_from(text_limit).unwrap_or(0).min(region.width);
    if text_width > 0 {
        let now = Instant::now();
        let clock = MotionClock::now();
        let mut spans = build_status_left_spans(state, region.width, bg_style, now, clock);
        let left_used: usize = spans.iter().map(Span::width).sum();
        if left_used <= usize::from(text_width)
            && let Some(tip) = crate::tui::tips::render::layout_status_tip(
                state,
                region,
                left_used,
                chip_start_offset,
                bg_style,
            )
        {
            spans.extend(tip.spans);
        }
        let fitted = truncate_styled_spans(spans, usize::from(text_width));
        frame.render_widget(
            Paragraph::new(Line::from(fitted)).style(bg_style),
            Rect {
                width: text_width,
                ..region
            },
        );
    }
    if let Some((_, first)) = chips.first() {
        let rendered_actions = chips.iter().map(|(action, _)| *action).collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(status_chip_line(state, &rendered_actions)).style(bg_style),
            Rect {
                x: first.x,
                y: region.y,
                width: region.right().saturating_sub(first.x),
                height: 1,
            },
        );
    }
}

/// Computes the unused middle columns between status-bar left spans and right-aligned chips
/// for the current state at `width` and timestamp `now`.
pub(crate) fn status_middle_free_at(state: &TuiState, width: u16, now: Instant) -> usize {
    if width == 0 {
        return 0;
    }
    let region = Rect::new(0, 0, width, STATUS_HEIGHT);
    let bg_style = status_background_style(state);
    let chips = status_chips(state, region, &status_actions(state));
    let right_pad = usize::from(width >= 40);
    let chip_start_offset = chips
        .first()
        .map_or(usize::from(width).saturating_sub(right_pad), |(_, chip)| {
            usize::from(chip.x.saturating_sub(region.x))
        });
    let text_limit = chips.first().map_or(usize::from(width), |(_, chip)| {
        usize::from(chip.x.saturating_sub(region.x).saturating_sub(1))
    });
    if text_limit == 0 {
        return 0;
    }
    let left_spans = build_status_left_spans(state, width, bg_style, now, MotionClock::now());
    let left_used: usize = left_spans.iter().map(Span::width).sum();
    if left_used > text_limit {
        return 0;
    }
    chip_start_offset.saturating_sub(left_used)
}

/// Returns the clickable screen rectangle of the rendered status-bar tip, if visible.
pub(crate) fn status_tip_rect(state: &TuiState, region: Rect) -> Option<Rect> {
    if region.is_empty() || state.clipboard_feedback().is_some() || !state.can_render_status_tip() {
        return None;
    }
    let now = Instant::now();
    let bg_style = status_background_style(state);
    let chips = status_chips(state, region, &status_actions(state));
    let right_pad = usize::from(region.width >= 40);
    let chip_start_offset = chips.first().map_or(
        usize::from(region.width).saturating_sub(right_pad),
        |(_, chip)| usize::from(chip.x.saturating_sub(region.x)),
    );
    let left_spans =
        build_status_left_spans(state, region.width, bg_style, now, MotionClock::now());
    let left_used: usize = left_spans.iter().map(Span::width).sum();
    crate::tui::tips::render::layout_status_tip(
        state,
        region,
        left_used,
        chip_start_offset,
        bg_style,
    )
    .map(|layout| layout.hit_rect)
}

fn build_status_left_spans(
    state: &TuiState,
    region_width: u16,
    bg_style: Style,
    now: Instant,
    clock: MotionClock,
) -> Vec<Span<'static>> {
    let left_pad = if region_width >= 40 { " " } else { "" };
    let mut spans = Vec::new();
    if !left_pad.is_empty() {
        spans.push(Span::styled(left_pad, bg_style));
    }
    if let Some(dock) = state.permission_dock() {
        spans.extend(motion::brand_idle_spans(state.theme()));
        let (status_text, slot) = permission_status_line(state, dock);
        spans.push(Span::styled(
            status_text,
            semantic_style(state, slot).patch(bg_style),
        ));
    } else if (state.is_active_run() || state.is_distilling_handoff())
        && state.history_search_status().is_none()
    {
        let phase_label = state.active_phase_status_label_at(now);
        spans.extend(motion::brand_status_spans(
            &phase_label,
            state.theme(),
            clock,
            state.animations_enabled(),
        ));
        if state.is_running_user_shell() {
            spans.push(Span::styled(
                " · ! running (Ctrl+C stop shell · Esc stop agent)",
                semantic_style(state, SemanticColor::Warning)
                    .add_modifier(Modifier::BOLD)
                    .patch(bg_style),
            ));
        }
        if let Some(elapsed) = state.active_run_elapsed_label(now) {
            spans.push(Span::styled(
                format!(" · {elapsed}"),
                semantic_style(state, SemanticColor::TextSecondary).patch(bg_style),
            ));
        }
    } else {
        spans.extend(motion::brand_idle_spans(state.theme()));
        let text_style = if state.is_commenting() || state.is_running_user_shell() {
            semantic_style(state, SemanticColor::Warning)
                .add_modifier(Modifier::BOLD)
                .patch(bg_style)
        } else {
            semantic_style(state, SemanticColor::TextSecondary).patch(bg_style)
        };
        spans.push(Span::styled(state.interaction_status_text(), text_style));
        if !state.is_commenting()
            && state.history_search_status().is_none()
            && let Some(version) = state.available_update()
        {
            spans.push(Span::styled(
                " · ",
                semantic_style(state, SemanticColor::Muted).patch(bg_style),
            ));
            spans.push(Span::styled(
                format!("update {version} (merry update)"),
                semantic_style(state, SemanticColor::Focus).patch(bg_style),
            ));
        }
    }
    spans
}

fn permission_status_line(
    state: &TuiState,
    dock: &crate::tui::permission_dock::PermissionDockState,
) -> (String, SemanticColor) {
    use crate::tui::permission_dock::PermissionDockMode;
    if state.is_quit_armed() {
        return (
            "Press Ctrl+C again to quit".to_owned(),
            SemanticColor::Warning,
        );
    }
    if dock.is_submitting() {
        return ("Submitting decision…".to_owned(), SemanticColor::Focus);
    }
    let total = dock.view().queue_total;
    let waiting = if total > 1 {
        format!("Waiting (1/{total})")
    } else {
        "Waiting".to_owned()
    };
    let mut text = match dock.mode() {
        PermissionDockMode::MinimizedPeek => format!("{waiting} · Click or Enter to review"),
        PermissionDockMode::Docked | PermissionDockMode::FullScreen => {
            if dock.is_note_focused() {
                format!("{waiting} · Enter confirm with note · Tab/Esc back")
            } else {
                let max_num = dock.view().options.len().max(2);
                format!(
                    "{waiting} · ↑↓/1-{max_num} Select · Enter Confirm · f Fullscreen · Esc Hide"
                )
            }
        }
    };
    if state.is_running_user_shell() {
        text.push_str(" · ! running (Ctrl+C stop shell)");
    }
    (text, SemanticColor::TextSecondary)
}
