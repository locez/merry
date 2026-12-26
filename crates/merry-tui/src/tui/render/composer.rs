//! Composer sizing, surface-styled input (Issue #70), completions, and queued-input presentation.

use crate::tui::{
    keymap::KeyAction,
    render::{HEADER_HEIGHT, STATUS_HEIGHT},
    state::TuiState,
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use super::composer_popups::desired_completion_preview_height;
use crate::tui::layout::ViewportProfile;

pub(super) const MIN_TIMELINE_HEIGHT: u16 = 3;

pub(super) const MIN_INPUT_HEIGHT: u16 = 3;

pub(super) const COMPOSER_SELECTED_MARKER: &str = "\u{276F} ";

/// Shared horizontal side padding for the composer and its stacked panels
/// (completion/history popups, pending queue, and plan banner).
/// At standard widths (`>= 16`), markers align at col 1 and text starts at col 3 —
/// vertically aligned with `🎀` on the top hairline (`── 🎀 ───`).
pub(super) const fn composer_side_padding(width: u16) -> u16 {
    if width >= 16 { 1 } else { 0 }
}

/// Static horizontal side-padding slice matching [`composer_side_padding`].
pub(crate) const fn composer_side_pad_str(width: u16) -> &'static str {
    if composer_side_padding(width) > 0 {
        " "
    } else {
        ""
    }
}

/// Left indent + prompt (`❯ `) prefix width + right padding.
fn composer_horizontal_insets(width: u16) -> (u16, u16, u16) {
    // Returns (left_indent, prompt_width, right_pad).
    let side = composer_side_padding(width);
    if side > 0 {
        // col 0: 1-space indent, cols 1..3: "❯ ", col 3: text start
        (side, 2, side)
    } else {
        (0, 1, 0)
    }
}

/// Single source of truth for the editable text viewport inside `region`.
pub(crate) fn composer_text_rect(region: Rect) -> Rect {
    if region.width == 0 || region.height < 3 {
        return Rect::default();
    }
    let (left_margin, prefix_width, right_pad) = composer_horizontal_insets(region.width);
    let left = left_margin.saturating_add(prefix_width);
    let inner_width = region.width.saturating_sub(left.saturating_add(right_pad));
    let inner_height = region.height.saturating_sub(2);
    Rect {
        x: region.x.saturating_add(left),
        y: region.y.saturating_add(1),
        width: inner_width,
        height: inner_height,
    }
}

pub(crate) fn composer_inner_columns(total_width: u16) -> usize {
    let (left_margin, prefix_width, right_pad) = composer_horizontal_insets(total_width);
    usize::from(
        total_width
            .saturating_sub(
                left_margin
                    .saturating_add(prefix_width)
                    .saturating_add(right_pad),
            )
            .max(1),
    )
}

pub(crate) fn pane_heights_for_area(state: &TuiState, area: Rect) -> PaneHeights {
    let profile = ViewportProfile::for_area(area);
    pane_heights(state, area.height, profile)
}

pub(super) fn render_input(frame: &mut Frame<'_>, state: &TuiState, region: Rect) {
    if region.width == 0 || region.height == 0 {
        return;
    }
    let text_rect = composer_text_rect(region);
    let surface_bg = state.theme().bg_color(SemanticColor::SurfaceSubtle);
    let surface_style = surface_bg.map_or_else(Style::default, |bg| Style::default().bg(bg));
    let border_style = semantic_style(state, SemanticColor::Border);
    let prompt_color = if state.is_shell_mode()
        || state.is_commenting()
        || state.plan().is_plan_mode_on()
        || state.is_editing_pending()
    {
        SemanticColor::Warning
    } else {
        SemanticColor::Focus
    };
    let prompt_style = semantic_style(state, prompt_color)
        .add_modifier(Modifier::BOLD)
        .patch(surface_style);

    // 1. Top hairline with embedded composer title / mode badge.
    render_top_hairline(
        frame,
        state,
        Rect::new(region.x, region.y, region.width, 1),
        border_style,
    );

    // 2. Surface band with clean `❯` prompt and input rows.
    if region.height >= 3 {
        let band = Rect {
            x: region.x,
            y: region.y.saturating_add(1),
            width: region.width,
            height: region.height.saturating_sub(2),
        };
        frame.render_widget(Block::default().style(surface_style), band);

        let (_, prefix_width, _) = composer_horizontal_insets(region.width);

        if !text_rect.is_empty() {
            let max_input_rows = usize::from(text_rect.height).max(1);
            // Render prompt glyph (`!` in shell mode, `❯` otherwise) before the first row.
            if prefix_width >= 2 && text_rect.x >= 2 {
                let prompt_x = text_rect.x.saturating_sub(2);
                let cell = &mut frame.buffer_mut()[(prompt_x, text_rect.y)];
                let glyph = if state.is_shell_mode() && state.history_search().is_none() {
                    "!"
                } else {
                    "❯"
                };
                cell.set_symbol(glyph);
                cell.set_style(prompt_style);
            }

            if let Some(search) = state.history_search() {
                if search.query().is_empty() {
                    render_composer_placeholder(
                        frame,
                        state,
                        text_rect,
                        "Type to filter history…",
                        surface_style,
                    );
                } else {
                    let query_viewport = search
                        .query_input()
                        .viewport_rows(usize::from(text_rect.width), max_input_rows);
                    let query_lines = styled_input_lines(
                        state,
                        &query_viewport.text,
                        &query_viewport.highlighted_placeholders,
                        &query_viewport.row_selections,
                        surface_style,
                    );
                    frame.render_widget(
                        Paragraph::new(query_lines).style(
                            semantic_style(state, SemanticColor::Assistant).patch(surface_style),
                        ),
                        text_rect,
                    );
                    if state.overlay().is_none()
                        && state.permission_dock().is_none()
                        && !state.is_pending_dock_focused()
                    {
                        set_input_cursor(
                            frame,
                            text_rect,
                            query_viewport.cursor_column,
                            query_viewport.cursor_row,
                        );
                    }
                }
            } else if state.plain_input_text() == Some("") {
                let hint = if state.is_editing_pending() {
                    "Empty removes pending message · Enter confirms · Esc cancels"
                } else if state.is_shell_mode() {
                    "Run a shell command…"
                } else if state.is_commenting() {
                    "Add comment…"
                } else if state.plan().is_plan_mode_on() {
                    "Plan Mode — describe what to plan…"
                } else {
                    "Message Merry…"
                };
                render_composer_placeholder(frame, state, text_rect, hint, surface_style);
            } else {
                let input_viewport =
                    state.input_viewport_rows(usize::from(text_rect.width), max_input_rows);
                let input_lines = styled_input_lines(
                    state,
                    &input_viewport.text,
                    &input_viewport.highlighted_placeholders,
                    &input_viewport.row_selections,
                    surface_style,
                );
                frame.render_widget(
                    Paragraph::new(input_lines).style(
                        semantic_style(state, SemanticColor::Assistant).patch(surface_style),
                    ),
                    text_rect,
                );
                if state.overlay().is_none()
                    && state.permission_dock().is_none()
                    && !state.is_pending_dock_focused()
                {
                    set_input_cursor(
                        frame,
                        text_rect,
                        input_viewport.cursor_column,
                        input_viewport.cursor_row,
                    );
                }
            }
        }
    }

    // 3. Bottom hairline separating composer from the status bar.
    if region.height >= 2 {
        let bottom_y = region.bottom().saturating_sub(1);
        let line = Line::from(Span::styled(
            "─".repeat(usize::from(region.width)),
            border_style,
        ));
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(region.x, bottom_y, region.width, 1),
        );
    }
}

fn render_composer_placeholder(
    frame: &mut Frame<'_>,
    state: &TuiState,
    text_rect: Rect,
    text: &str,
    surface_style: Style,
) {
    let placeholder = truncate_columns(text, usize::from(text_rect.width));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            placeholder,
            semantic_style(state, SemanticColor::Muted)
                .add_modifier(Modifier::DIM)
                .patch(surface_style),
        )))
        .style(surface_style),
        text_rect,
    );
    if state.overlay().is_none()
        && state.permission_dock().is_none()
        && !state.is_pending_dock_focused()
    {
        set_input_cursor(frame, text_rect, 0, 0);
    }
}

fn render_top_hairline(frame: &mut Frame<'_>, state: &TuiState, area: Rect, border_style: Style) {
    if area.is_empty() {
        return;
    }
    let width = usize::from(area.width);
    let title = state.composer_title(area.width);
    let trimmed = title.trim();
    let title_style = semantic_style(state, SemanticColor::Status).add_modifier(Modifier::BOLD);
    let hint_style = semantic_style(state, SemanticColor::Muted);

    let review_hint = if state.is_timeline_detached() {
        let key = if state.plain_input_text().is_some_and(str::is_empty) {
            state.keymap().binding_label_for(KeyAction::Submit)
        } else {
            Some("Esc".to_owned())
        };
        let label = if state.timeline_has_updates() {
            "New content"
        } else {
            "Reviewing"
        };
        let suffix = key.map(|k| format!(" · {k} latest")).unwrap_or_default();
        Some(format!("{label}{suffix}"))
    } else {
        None
    };
    let output_hint = (state.overlay().is_none() && !state.finished_command_locations().is_empty())
        .then(|| {
            state
                .keymap()
                .binding_label_for(KeyAction::OpenCommandDetails)
                .map(|key| format!("{key} output"))
        })
        .flatten();

    let mut spans = Vec::new();
    let mut used = 0usize;
    let lead = "── ";
    let lead_w = UnicodeWidthStr::width(lead);
    if width > lead_w + UnicodeWidthStr::width(trimmed) {
        spans.push(Span::styled(lead, border_style));
        spans.push(Span::styled(trimmed.to_owned(), title_style));
        spans.push(Span::styled(" ", border_style));
        used += lead_w + UnicodeWidthStr::width(trimmed) + 1;
    } else if !trimmed.is_empty() && width >= UnicodeWidthStr::width(trimmed) {
        spans.push(Span::styled(trimmed.to_owned(), title_style));
        used += UnicodeWidthStr::width(trimmed);
    }

    let tail = width.saturating_sub(used);
    let history_hint = state
        .history_search_active()
        .then_some("↑↓ select · Enter use · Esc cancel".to_owned());
    let chosen_hint = if let Some(hint) = history_hint {
        (UnicodeWidthStr::width(hint.as_str()) + 2 <= tail).then_some(hint)
    } else {
        match (review_hint, output_hint) {
            (Some(review), Some(output)) => {
                let combined = format!("{review} · {output}");
                if UnicodeWidthStr::width(combined.as_str()) + 2 <= tail {
                    Some(combined)
                } else if UnicodeWidthStr::width(review.as_str()) + 2 <= tail {
                    Some(review)
                } else {
                    None
                }
            }
            (Some(review), None) => {
                (UnicodeWidthStr::width(review.as_str()) + 2 <= tail).then_some(review)
            }
            (None, Some(output)) => {
                (UnicodeWidthStr::width(output.as_str()) + 2 <= tail).then_some(output)
            }
            (None, None) => None,
        }
    };

    if let Some(hint) = chosen_hint {
        let hint_w = UnicodeWidthStr::width(hint.as_str());
        let trailing_dashes = if tail >= hint_w + 4 { 2 } else { 0 };
        let mid = tail.saturating_sub(hint_w + 2 + trailing_dashes);
        if mid > 0 {
            spans.push(Span::styled("─".repeat(mid), border_style));
        }
        spans.push(Span::styled(" ", border_style));
        spans.push(Span::styled(hint, hint_style));
        spans.push(Span::styled(" ", border_style));
        if trailing_dashes > 0 {
            spans.push(Span::styled("─".repeat(trailing_dashes), border_style));
        }
    } else if tail > 0 {
        spans.push(Span::styled("─".repeat(tail), border_style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub(crate) fn styled_input_lines(
    state: &TuiState,
    text: &str,
    highlighted_placeholders: &[String],
    row_selections: &[Option<std::ops::Range<usize>>],
    surface_style: Style,
) -> Vec<Line<'static>> {
    text.split('\n')
        .enumerate()
        .map(|(index, line)| {
            let selection = row_selections.get(index).and_then(|sel| sel.as_ref());
            styled_input_line(
                state,
                line,
                highlighted_placeholders,
                selection,
                surface_style,
            )
        })
        .collect()
}

fn styled_input_line(
    state: &TuiState,
    line: &str,
    highlighted_placeholders: &[String],
    selection: Option<&std::ops::Range<usize>>,
    surface_style: Style,
) -> Line<'static> {
    let normal = semantic_style(state, SemanticColor::Assistant).patch(surface_style);
    let chip = semantic_style(state, SemanticColor::Status)
        .add_modifier(Modifier::BOLD)
        .patch(surface_style);
    let selected_patch = match state.theme().bg_color(SemanticColor::SelectionBackground) {
        Some(bg) => Style::default().bg(bg),
        None => Style::default().add_modifier(Modifier::REVERSED),
    };
    let mut spans = Vec::new();
    let mut cursor = 0;

    while cursor < line.len() {
        let Some((start, placeholder)) = highlighted_placeholders
            .iter()
            .filter_map(|placeholder| {
                line[cursor..]
                    .find(placeholder)
                    .map(|offset| (cursor + offset, placeholder.as_str()))
            })
            .min_by_key(|(start, _)| *start)
        else {
            push_selection_aware_spans(
                &mut spans,
                line,
                cursor..line.len(),
                normal,
                selected_patch,
                selection,
            );
            break;
        };

        if start > cursor {
            push_selection_aware_spans(
                &mut spans,
                line,
                cursor..start,
                normal,
                selected_patch,
                selection,
            );
        }
        push_selection_aware_spans(
            &mut spans,
            line,
            start..start + placeholder.len(),
            chip,
            selected_patch,
            selection,
        );
        cursor = start + placeholder.len();
    }

    if spans.is_empty() {
        spans.push(Span::styled(String::new(), normal));
    }
    Line::from(spans)
}

fn push_selection_aware_spans(
    spans: &mut Vec<Span<'static>>,
    line: &str,
    range: std::ops::Range<usize>,
    base_style: Style,
    selected_patch: Style,
    selection: Option<&std::ops::Range<usize>>,
) {
    if range.start >= range.end {
        return;
    }
    let Some(sel) = selection else {
        spans.push(Span::styled(line[range].to_owned(), base_style));
        return;
    };
    let ov_start = range.start.max(sel.start);
    let ov_end = range.end.min(sel.end);
    if ov_start >= ov_end {
        spans.push(Span::styled(line[range].to_owned(), base_style));
        return;
    }
    if range.start < ov_start {
        spans.push(Span::styled(
            line[range.start..ov_start].to_owned(),
            base_style,
        ));
    }
    spans.push(Span::styled(
        line[ov_start..ov_end].to_owned(),
        base_style.patch(selected_patch),
    ));
    if ov_end < range.end {
        spans.push(Span::styled(line[ov_end..range.end].to_owned(), base_style));
    }
}

fn set_input_cursor(frame: &mut Frame<'_>, region: Rect, cursor_column: usize, cursor_row: usize) {
    if region.width == 0 || region.height == 0 {
        return;
    }
    let cursor_column = u16::try_from(cursor_column).unwrap_or(u16::MAX);
    let cursor_row = u16::try_from(cursor_row).unwrap_or(u16::MAX);
    let max_x = region.x.saturating_add(region.width.saturating_sub(1));
    let max_y = region.y.saturating_add(region.height.saturating_sub(1));
    frame.set_cursor_position(Position {
        x: region.x.saturating_add(cursor_column).min(max_x),
        y: region.y.saturating_add(cursor_row).min(max_y),
    });
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PaneHeights {
    pub(crate) queue: u16,
    pub(crate) completion: u16,
    pub(crate) plan_banner: u16,
    pub(crate) permission_dock: u16,
    pub(crate) input: u16,
}

pub(super) fn pane_heights(
    state: &TuiState,
    total_height: u16,
    profile: ViewportProfile,
) -> PaneHeights {
    if let Some(dock) = state.permission_dock() {
        use crate::tui::permission_dock::PermissionDockMode;
        let chrome = HEADER_HEIGHT.saturating_add(STATUS_HEIGHT);
        return match dock.mode() {
            PermissionDockMode::FullScreen => PaneHeights {
                permission_dock: total_height.saturating_sub(chrome),
                ..PaneHeights::default()
            },
            PermissionDockMode::Docked => PaneHeights {
                permission_dock: crate::tui::permission_render::desired_permission_dock_height(
                    dock,
                    profile,
                    total_height,
                ),
                ..PaneHeights::default()
            },
            PermissionDockMode::MinimizedPeek => {
                let remaining =
                    total_height.saturating_sub(chrome.saturating_add(MIN_TIMELINE_HEIGHT));
                let permission_dock = 1u16.min(remaining.max(u16::from(total_height > chrome)));
                let plan_banner = crate::tui::plan_view::desired_plan_banner_height(state)
                    .min(remaining.saturating_sub(permission_dock));
                PaneHeights {
                    plan_banner,
                    permission_dock,
                    ..PaneHeights::default()
                }
            }
        };
    }

    let desired_queue = desired_queue_preview_height(state);
    let desired_completion = desired_completion_preview_height(state);
    let desired_plan_banner = crate::tui::plan_view::desired_plan_banner_height(state);
    let inner_width = composer_inner_columns(profile.spine.width);
    let max_input_rows = profile.max_composer_visible_rows();
    let desired_input = desired_input_region_height(state, max_input_rows, inner_width);
    let desired_bottom = desired_queue
        .saturating_add(desired_completion)
        .saturating_add(desired_plan_banner)
        .saturating_add(desired_input)
        .saturating_add(STATUS_HEIGHT)
        .saturating_add(HEADER_HEIGHT);

    if total_height >= desired_bottom.saturating_add(MIN_TIMELINE_HEIGHT) {
        return PaneHeights {
            queue: desired_queue,
            completion: desired_completion,
            plan_banner: desired_plan_banner,
            permission_dock: 0,
            input: desired_input,
        };
    }

    let reserved = HEADER_HEIGHT
        .saturating_add(STATUS_HEIGHT)
        .saturating_add(MIN_TIMELINE_HEIGHT);
    let remaining = total_height.saturating_sub(reserved);
    let min_input = MIN_INPUT_HEIGHT.min(remaining);
    let dock_protected = state.pending_dock_len() > 0
        && (state.is_pending_dock_focused() || state.is_editing_pending());
    let min_queue = if dock_protected && desired_queue > 0 {
        desired_queue
            .min(2)
            .min(remaining.saturating_sub(min_input))
    } else {
        0
    };
    let mut avail = remaining.saturating_sub(min_queue);
    let input = desired_input.min(avail).max(min_input);
    avail = avail.saturating_sub(input);

    let completion = desired_completion.min(avail);
    avail = avail.saturating_sub(completion);

    let plan_banner = desired_plan_banner.min(avail);
    avail = avail.saturating_sub(plan_banner);

    let extra_queue = desired_queue.saturating_sub(min_queue).min(avail);
    let queue = min_queue.saturating_add(extra_queue);
    PaneHeights {
        queue,
        completion,
        plan_banner,
        permission_dock: 0,
        input,
    }
}

pub(super) fn desired_queue_preview_height(state: &TuiState) -> u16 {
    super::pending_queue::desired_pending_queue_height(state)
}

pub(super) fn desired_input_region_height(
    state: &TuiState,
    max_rows: usize,
    inner_width: usize,
) -> u16 {
    let visible_rows = if let Some(search) = state.history_search() {
        search
            .query_input()
            .viewport_rows(inner_width, max_rows)
            .visible_rows
    } else {
        state
            .input_viewport_rows(inner_width, max_rows)
            .visible_rows
    };
    u16::try_from(visible_rows)
        .unwrap_or(u16::MAX)
        .saturating_add(2)
}
