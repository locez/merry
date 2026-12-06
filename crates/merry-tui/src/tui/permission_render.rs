//! Structured renderer and pointer hit-testing for the permission review modal.

use super::{
    click_target::OverlayPointer,
    modal_frame::modal_selection_style,
    overlay::PermissionReviewOverlay,
    overlay_render::{centered_rect, code_surface_style, inset, semantic_style},
    state::TuiState,
    theme::SemanticColor,
};
use crate::permission_prompt::{
    PermissionCapabilityBadge, PermissionFallbackNotice, PermissionOptionAction,
    PermissionReviewView, human_trigger_label,
};
use merry::permissions::{PathAccess, PermissionReviewRisk};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const MAX_PERMISSION_OVERLAY_WIDTH: u16 = 86;
const COMMAND_COLLAPSE_MAX_LINES: usize = 3;
const NOTE_PREFIX: &str = "Note [Tab]: ";

/// Clickable regions inside the permission review modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionReviewPointer {
    /// Clicked one of the vertical radio options (`0..options.len()`).
    Option(usize),
    /// Clicked the single-line Note input row.
    NoteInput,
    /// Clicked the `… (+N lines, press v to expand)` / collapse cue.
    ToggleCommandExpand,
}

struct BodyRender {
    lines: Vec<Line<'static>>,
    expand_toggle_line: Option<usize>,
    command_collapsible: bool,
}

struct PermissionLayout {
    region: Rect,
    body: Rect,
    divider: Option<Rect>,
    options: Rect,
    note: Rect,
    hint: Option<Rect>,
    body_render: BodyRender,
}

pub(crate) fn render_permission_review(
    frame: &mut Frame<'_>,
    state: &TuiState,
    review: &PermissionReviewOverlay,
) {
    let area = frame.area();
    let view = review.view();
    let layout = permission_layout(area, state, review);

    frame.render_widget(Clear, layout.region);

    let border_slot = border_color_for_view(view);
    let mut block = Block::default()
        .title(Line::from(vec![
            Span::styled(
                state.primary_brand_badge(),
                semantic_style(state, SemanticColor::Status).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {} ", view.title),
                semantic_style(state, border_slot).add_modifier(Modifier::BOLD),
            ),
        ]))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(semantic_style(state, border_slot).add_modifier(Modifier::BOLD))
        .style(code_surface_style(state));

    if let Some(right_title) = title_badges_line(state, view) {
        block = block.title(right_title.alignment(Alignment::Right));
    }
    frame.render_widget(block, layout.region);

    let total_lines = layout.body_render.lines.len();
    let visible_lines = usize::from(layout.body.height).max(1);
    let max_scroll = total_lines.saturating_sub(visible_lines);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    review.set_max_scroll(max_scroll_u16);
    let scroll = usize::from(review.scroll()).min(max_scroll);
    let has_scrollbar = max_scroll > 0 && layout.body.width >= 4;
    let body_text_area = Rect::new(
        layout.body.x,
        layout.body.y,
        layout.body.width.saturating_sub(u16::from(has_scrollbar)),
        layout.body.height,
    );

    frame.render_widget(
        Paragraph::new(layout.body_render.lines)
            .scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0)),
        body_text_area,
    );
    if has_scrollbar {
        crate::tui::modal_frame::render_scrollbar(
            frame,
            state,
            layout.body,
            total_lines,
            visible_lines,
            scroll,
            true,
        );
    }

    if let Some(divider) = layout.divider {
        let line = "─".repeat(usize::from(divider.width));
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                line,
                semantic_style(state, SemanticColor::Border),
            ))),
            divider,
        );
    }

    render_options(frame, state, review, layout.options);
    render_note_row(frame, state, review, layout.note);
    if let Some(hint_rect) = layout.hint {
        render_hint_row(
            frame,
            state,
            review,
            hint_rect,
            layout.body_render.command_collapsible,
            max_scroll > 0,
        );
    }
}

pub(crate) fn permission_review_pointer(
    state: &TuiState,
    area: Rect,
    review: &PermissionReviewOverlay,
    position: Position,
) -> Option<OverlayPointer> {
    let layout = permission_layout(area, state, review);
    if !layout.region.contains(position) {
        return None;
    }
    if layout.options.contains(position) {
        let row = usize::from(position.y.saturating_sub(layout.options.y));
        if row < review.view().options.len() {
            return Some(OverlayPointer::Permission(PermissionReviewPointer::Option(
                row,
            )));
        }
    }
    if layout.note.contains(position) {
        return Some(OverlayPointer::Permission(
            PermissionReviewPointer::NoteInput,
        ));
    }
    if layout.body.contains(position)
        && let Some(toggle_line) = layout.body_render.expand_toggle_line
    {
        let total_lines = layout.body_render.lines.len();
        let visible_lines = usize::from(layout.body.height).max(1);
        let max_scroll = total_lines.saturating_sub(visible_lines);
        let scroll = usize::from(review.scroll()).min(max_scroll);
        let clicked_line = scroll.saturating_add(usize::from(position.y - layout.body.y));
        if clicked_line == toggle_line {
            return Some(OverlayPointer::Permission(
                PermissionReviewPointer::ToggleCommandExpand,
            ));
        }
    }
    None
}

fn permission_layout(
    area: Rect,
    state: &TuiState,
    review: &PermissionReviewOverlay,
) -> PermissionLayout {
    let view = review.view();
    let desired_width = area
        .width
        .saturating_sub(4)
        .min(MAX_PERMISSION_OVERLAY_WIDTH)
        .max(area.width.min(28));
    let content_width = usize::from(desired_width.saturating_sub(4)).max(1);
    let body_render = build_body_lines(state, review, content_width);

    let option_rows = u16::try_from(view.options.len()).unwrap_or(3).max(1);
    let available_height = area.height.saturating_sub(2).max(8);
    let show_divider = available_height >= option_rows.saturating_add(7);
    let show_hint = available_height >= option_rows.saturating_add(6);
    let bottom_rows = option_rows
        .saturating_add(1) // note row
        .saturating_add(u16::from(show_divider))
        .saturating_add(u16::from(show_hint));

    let max_height = available_height.min(34);
    let min_height = available_height.min(bottom_rows.saturating_add(4));
    let desired_height = u16::try_from(
        body_render
            .lines
            .len()
            .saturating_add(usize::from(bottom_rows) + 4),
    )
    .unwrap_or(max_height)
    .clamp(min_height, max_height);

    let region = centered_rect(area, desired_width, desired_height);
    let inner = inset(region, 2, 1);

    let mut constraints = vec![Constraint::Min(1)];
    if show_divider {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(option_rows));
    constraints.push(Constraint::Length(1)); // note
    if show_hint {
        constraints.push(Constraint::Length(1));
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    let mut cursor = 0usize;
    let body = chunks[cursor];
    cursor += 1;
    let divider = if show_divider {
        let rect = chunks[cursor];
        cursor += 1;
        Some(rect)
    } else {
        None
    };
    let options = chunks[cursor];
    cursor += 1;
    let note = chunks[cursor];
    cursor += 1;
    let hint = show_hint.then(|| chunks[cursor]);

    PermissionLayout {
        region,
        body,
        divider,
        options,
        note,
        hint,
        body_render,
    }
}

fn border_color_for_view(view: &PermissionReviewView) -> SemanticColor {
    if view.is_critical() || view.is_high_risk {
        SemanticColor::Error
    } else {
        SemanticColor::Warning
    }
}

fn title_badges_line(state: &TuiState, view: &PermissionReviewView) -> Option<Line<'static>> {
    let mut spans = Vec::new();
    let sep = |spans: &mut Vec<Span<'static>>| {
        if !spans.is_empty() {
            spans.push(Span::styled(
                " · ",
                semantic_style(state, SemanticColor::Muted),
            ));
        } else {
            spans.push(Span::raw(" "));
        }
    };

    if let Some(sandbox) = &view.sandbox_badge {
        sep(&mut spans);
        let slot = if sandbox.contains("off") {
            SemanticColor::Warning
        } else {
            SemanticColor::Muted
        };
        spans.push(Span::styled(
            format!("[{sandbox}]"),
            semantic_style(state, slot).add_modifier(Modifier::BOLD),
        ));
    }

    if let Some(PermissionFallbackNotice::ModelDenied { risk, .. }) = &view.fallback {
        let (label, slot) = risk_badge(*risk);
        sep(&mut spans);
        spans.push(Span::styled(
            format!("[{label}]"),
            semantic_style(state, slot).add_modifier(Modifier::BOLD),
        ));
    } else if view.is_high_risk {
        sep(&mut spans);
        spans.push(Span::styled(
            "[HIGH RISK]",
            semantic_style(state, SemanticColor::Error).add_modifier(Modifier::BOLD),
        ));
    }

    if view.queue_total > 1 {
        sep(&mut spans);
        spans.push(Span::styled(
            format!("1/{}", view.queue_total),
            semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::BOLD),
        ));
    }

    if spans.is_empty() {
        return None;
    }
    spans.push(Span::raw(" "));
    Some(Line::from(spans))
}

fn render_options(
    frame: &mut Frame<'_>,
    state: &TuiState,
    review: &PermissionReviewOverlay,
    rect: Rect,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let view = review.view();
    let selected_idx = review.selected_option();
    let width = usize::from(rect.width);
    let note_focused = review.is_note_focused();

    let mut lines = Vec::with_capacity(view.options.len());
    for (index, option) in view.options.iter().enumerate() {
        let is_selected = index == selected_idx;
        let pointer = if is_selected { "› " } else { "  " };
        let label = format!("{pointer}{}. {}", index + 1, option.label);
        let base_style = if is_selected && !note_focused {
            modal_selection_style(state, true)
        } else {
            code_surface_style(state)
        };
        let accent_slot = match option.action {
            PermissionOptionAction::Deny => SemanticColor::Error,
            PermissionOptionAction::AllowOnce
            | PermissionOptionAction::AllowSession
            | PermissionOptionAction::AllowWorkspace => SemanticColor::Success,
        };
        let label_style = if is_selected {
            base_style
                .patch(semantic_style(state, accent_slot))
                .add_modifier(Modifier::BOLD)
        } else {
            base_style.patch(semantic_style(state, SemanticColor::Assistant))
        };
        let hint_style = base_style.patch(semantic_style(state, SemanticColor::Muted));

        let label_width = UnicodeWidthStr::width(label.as_str());
        let hint_width = UnicodeWidthStr::width(option.scope_hint.as_str());
        let mut spans = vec![Span::styled(label, label_style)];
        if width > label_width + 3 && hint_width > 0 {
            let max_hint = width.saturating_sub(label_width + 2);
            let hint_text = truncate_text(&option.scope_hint, max_hint);
            let pad =
                width.saturating_sub(label_width + UnicodeWidthStr::width(hint_text.as_str()));
            spans.push(Span::styled(" ".repeat(pad.max(2)), base_style));
            spans.push(Span::styled(hint_text, hint_style));
        } else if width > label_width {
            spans.push(Span::styled(
                " ".repeat(width.saturating_sub(label_width)),
                base_style,
            ));
        }
        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(lines), rect);
}

fn render_note_row(
    frame: &mut Frame<'_>,
    state: &TuiState,
    review: &PermissionReviewOverlay,
    rect: Rect,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let view = review.view();
    let focused = review.is_note_focused();
    let prefix_width = UnicodeWidthStr::width(NOTE_PREFIX);
    let input_width = usize::from(rect.width).saturating_sub(prefix_width).max(1);
    let prefix_style = if focused {
        semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD)
    } else {
        semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::BOLD)
    };

    let (value_span, cursor_offset) = if focused || !review.note_text().is_empty() {
        let (visible_text, cursor_column) = review.note_viewport(input_width);
        let style = semantic_style(state, SemanticColor::Assistant);
        (Span::styled(visible_text, style), Some(cursor_column))
    } else {
        let placeholder =
            truncate_text(view.note_placeholder(review.selected_action()), input_width);
        (
            Span::styled(
                placeholder,
                semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::DIM),
            ),
            None,
        )
    };

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(NOTE_PREFIX, prefix_style),
            value_span,
        ])),
        rect,
    );

    if focused && let Some(cursor_col) = cursor_offset {
        let cursor_x = rect
            .x
            .saturating_add(u16::try_from(prefix_width.saturating_add(cursor_col)).unwrap_or(0))
            .min(rect.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, rect.y));
    }
}

fn render_hint_row(
    frame: &mut Frame<'_>,
    state: &TuiState,
    review: &PermissionReviewOverlay,
    rect: Rect,
    command_collapsible: bool,
    scrollable: bool,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let hint = if review.is_note_focused() {
        "Enter submit with note · Tab/Esc back to options".to_owned()
    } else {
        let max_num = review.view().options.len().max(2);
        let mut parts = vec![
            format!("↑↓/1-{max_num} pick"),
            "Enter confirm".to_owned(),
            "Tab note".to_owned(),
        ];
        if command_collapsible {
            parts.push(if review.is_command_expanded() {
                "v collapse".to_owned()
            } else {
                "v expand".to_owned()
            });
        }
        if scrollable {
            parts.push("PgUp/PgDn scroll".to_owned());
        }
        parts.push("Esc deny".to_owned());
        parts.join(" · ")
    };

    let text = truncate_text(&hint, usize::from(rect.width));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            text,
            semantic_style(state, SemanticColor::Muted),
        ))),
        rect,
    );
}

fn build_body_lines(
    state: &TuiState,
    review: &PermissionReviewOverlay,
    width: usize,
) -> BodyRender {
    let view = review.view();
    if let Some(plain_body) = &view.plain_body {
        let text_style = semantic_style(state, SemanticColor::Assistant);
        let lines = wrap_plain_text(plain_body, width)
            .into_iter()
            .map(|line| Line::from(Span::styled(line, text_style)))
            .collect();
        return BodyRender {
            lines,
            expand_toggle_line: None,
            command_collapsible: false,
        };
    }

    let mut lines = Vec::new();
    let label_style = semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::BOLD);
    let muted_style = semantic_style(state, SemanticColor::Muted);
    let text_style = semantic_style(state, SemanticColor::Assistant);
    let cmd_style = semantic_style(state, SemanticColor::Command).add_modifier(Modifier::BOLD);
    let prompt_style =
        semantic_style(state, SemanticColor::ToolKeyword).add_modifier(Modifier::BOLD);

    // 1. TRIGGER / ACCESS (top priority: immediately visible without scrolling)
    let has_access_section =
        view.protected_target || !view.capabilities.is_empty() || !view.triggers.is_empty();
    if has_access_section {
        lines.push(Line::from(Span::styled("TRIGGER / ACCESS", label_style)));
        if view.protected_target {
            let style = semantic_style(state, SemanticColor::Error).add_modifier(Modifier::BOLD);
            for wrapped in wrap_plain_text("! Protected Merry path (once-only)", width) {
                lines.push(Line::from(Span::styled(wrapped, style)));
            }
        }
        for cap in &view.capabilities {
            let style = capability_style(state, cap);
            for wrapped in wrap_plain_text(&cap.human_label(), width) {
                lines.push(Line::from(Span::styled(wrapped, style)));
            }
        }
        for trigger in &view.triggers {
            let slot = if trigger.is_high_risk() {
                SemanticColor::Error
            } else {
                SemanticColor::Warning
            };
            let style = semantic_style(state, slot).add_modifier(Modifier::BOLD);
            for wrapped in wrap_plain_text(&format!("! {}", human_trigger_label(trigger)), width) {
                lines.push(Line::from(Span::styled(wrapped, style)));
            }
        }
    }

    // 2. AI HOLD (pinned right below TRIGGER / ACCESS so long commands never push it down)
    if let Some(fallback) = &view.fallback {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        let heading_slot = match fallback {
            PermissionFallbackNotice::ModelDenied {
                risk: PermissionReviewRisk::Critical | PermissionReviewRisk::High,
                ..
            } => SemanticColor::Error,
            _ => SemanticColor::Warning,
        };
        let heading_label = match fallback {
            PermissionFallbackNotice::ModelDenied { .. } => "AI HOLD",
            PermissionFallbackNotice::ReviewFailed { .. }
            | PermissionFallbackNotice::ReviewModelUnavailable => "AI REVIEWER",
        };
        lines.push(Line::from(vec![
            Span::styled(
                heading_label,
                semantic_style(state, heading_slot).add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                fallback.headline(),
                semantic_style(state, heading_slot).add_modifier(Modifier::BOLD),
            ),
        ]));
        for line in wrap_plain_text(fallback.detail(), width) {
            lines.push(Line::from(Span::styled(line, text_style)));
        }
    }

    // 3. COMMAND / TARGET (collapsible above 3 lines) + cwd + actor
    if !lines.is_empty() {
        lines.push(Line::default());
    }
    let command_heading = if view.is_file_action {
        "TARGET"
    } else {
        "COMMAND"
    };
    lines.push(Line::from(Span::styled(command_heading, label_style)));
    let cmd_width = if view.is_file_action {
        width
    } else {
        width.saturating_sub(2).max(1)
    };
    let wrapped_command = wrap_plain_text(&view.command, cmd_width);
    let command_collapsible = wrapped_command.len() > COMMAND_COLLAPSE_MAX_LINES;
    let visible_count = if command_collapsible && !review.is_command_expanded() {
        COMMAND_COLLAPSE_MAX_LINES
    } else {
        wrapped_command.len()
    };
    for (index, wrapped) in wrapped_command.iter().take(visible_count).enumerate() {
        if view.is_file_action {
            lines.push(Line::from(Span::styled(wrapped.clone(), cmd_style)));
        } else if index == 0 {
            lines.push(Line::from(vec![
                Span::styled("$ ", prompt_style),
                Span::styled(wrapped.clone(), cmd_style),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(wrapped.clone(), cmd_style),
            ]));
        }
    }
    let expand_toggle_line = if command_collapsible {
        let line_idx = lines.len();
        let cue = if review.is_command_expanded() {
            "(press v to collapse)".to_owned()
        } else {
            let hidden = wrapped_command.len().saturating_sub(visible_count);
            let unit = if hidden == 1 { "line" } else { "lines" };
            format!("… (+{hidden} {unit}, press v to expand)")
        };
        lines.push(Line::from(Span::styled(
            cue,
            semantic_style(state, SemanticColor::Focus),
        )));
        Some(line_idx)
    } else {
        None
    };

    if !view.is_file_action {
        lines.push(Line::from(vec![
            Span::styled("cwd    ", muted_style),
            Span::styled(view.cwd.clone(), text_style),
        ]));
    }
    if let Some(actor) = &view.actor_label {
        lines.push(Line::from(vec![
            Span::styled("actor  ", muted_style),
            Span::styled(actor.clone(), prompt_style),
        ]));
    }

    // 4. WHY (agent reason)
    if let Some(reason) = &view.agent_reason {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("WHY", label_style)));
        for line in wrap_plain_text(reason, width) {
            lines.push(Line::from(Span::styled(line, text_style)));
        }
    }

    BodyRender {
        lines,
        expand_toggle_line,
        command_collapsible,
    }
}

fn capability_style(state: &TuiState, cap: &PermissionCapabilityBadge) -> Style {
    let slot = match cap {
        PermissionCapabilityBadge::Network | PermissionCapabilityBadge::NetworkDomain(_) => {
            SemanticColor::Warning
        }
        PermissionCapabilityBadge::Path {
            access: PathAccess::ReadOnly,
            ..
        } => SemanticColor::ToolKeyword,
        PermissionCapabilityBadge::Path { .. } => SemanticColor::Warning,
        PermissionCapabilityBadge::HostIntegration(_) => SemanticColor::Risk,
    };
    semantic_style(state, slot).add_modifier(Modifier::BOLD)
}

fn risk_badge(risk: PermissionReviewRisk) -> (&'static str, SemanticColor) {
    match risk {
        PermissionReviewRisk::Low => ("LOW RISK", SemanticColor::Success),
        PermissionReviewRisk::Medium => ("MEDIUM RISK", SemanticColor::Warning),
        PermissionReviewRisk::High => ("HIGH RISK", SemanticColor::Error),
        PermissionReviewRisk::Critical => ("CRITICAL", SemanticColor::Error),
        PermissionReviewRisk::Unknown => ("UNKNOWN RISK", SemanticColor::Muted),
    }
}

fn truncate_text(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    let limit = max_width.saturating_sub(1);
    let mut width = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + ch_width > limit {
            break;
        }
        width += ch_width;
        end = idx + ch.len_utf8();
    }
    let mut out = text[..end].to_owned();
    out.push('…');
    out
}

fn wrap_plain_text(text: &str, max_width: usize) -> Vec<String> {
    let max_width = max_width.max(1);
    let mut output = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            output.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_width = 0usize;
        for ch in raw_line.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if current_width > 0 && current_width + ch_width > max_width {
                output.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push(ch);
            current_width += ch_width;
        }
        if !current.is_empty() {
            output.push(current);
        }
    }
    if output.is_empty() {
        output.push(String::new());
    }
    output
}
