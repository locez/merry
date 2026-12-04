//! Pure theme-driven renderer and shared mouse hit-tester for the Session Picker.
//!
//! Strictly lower-triangular: depends only on `model`, `state`, `time`,
//! `tui::theme`, `ratatui`, and `unicode_width` (never on `TuiState`,
//! `modal_frame`, `tokio`, or `controller`).

mod detail;
mod list;
mod modals;
mod style;

use self::{
    detail::render_detail_pane,
    list::{compute_visible_cards, render_list_pane},
    modals::{
        SwitchModalProps, confirm_delete_rects, confirm_switch_rects, notice_modal_rects,
        render_confirm_delete_modal, render_confirm_switch_modal, render_notice_modal,
    },
    style::{Palette, render_horizontal_divider, render_vertical_divider, truncate_display},
};
use super::{
    model::SessionPickerPointer,
    state::{ListDisplayRow, PickerMode, SessionPickerOverlay},
};
use crate::tui::theme::TuiTheme;
use merry::events::SessionId;
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

const MAX_PICKER_WIDTH: u16 = 110;
const MAX_PICKER_HEIGHT: u16 = 30;
const TWO_COLUMN_MIN_INNER_WIDTH: u16 = 80;

#[derive(Debug, Clone)]
struct PickerLayout {
    region: Rect,
    inner: Rect,
    close_button: Option<Rect>,
    top_bar: Rect,
    top_divider: Rect,
    two_column: bool,
    list_pane: Rect,
    mid_divider: Rect,
    detail_pane: Rect,
    footer_divider: Rect,
    footer: Rect,
    scope_chip: Option<Rect>,
    origin_chip: Option<Rect>,
    footer_chips: Vec<(SessionPickerPointer, Rect)>,
}

fn compute_layout(area: Rect, picker: &SessionPickerOverlay) -> PickerLayout {
    let width = area.width.saturating_sub(4).clamp(1, MAX_PICKER_WIDTH);
    let height = area.height.saturating_sub(2).clamp(1, MAX_PICKER_HEIGHT);
    let region = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let h_pad: u16 = if region.width >= 76 {
        3
    } else if region.width >= 32 {
        2
    } else {
        1
    };
    let v_pad: u16 = 1;
    let inner = Rect::new(
        region.x.saturating_add(h_pad),
        region.y.saturating_add(v_pad),
        region.width.saturating_sub(h_pad.saturating_mul(2)),
        region.height.saturating_sub(v_pad.saturating_mul(2)),
    );
    let close_button = (region.width >= 16 && region.height >= 3)
        .then(|| Rect::new(region.right().saturating_sub(5), region.y, 3, 1));

    if inner.width == 0 || inner.height == 0 {
        return PickerLayout {
            region,
            inner,
            close_button,
            top_bar: Rect::default(),
            top_divider: Rect::default(),
            two_column: false,
            list_pane: Rect::default(),
            mid_divider: Rect::default(),
            detail_pane: Rect::default(),
            footer_divider: Rect::default(),
            footer: Rect::default(),
            scope_chip: None,
            origin_chip: None,
            footer_chips: Vec::new(),
        };
    }

    let top_height: u16 = if matches!(picker.mode(), PickerMode::Rename { .. }) {
        3
    } else {
        1
    };
    let has_dividers = inner.height >= top_height + 5;
    let divider_h = u16::from(has_dividers);
    let footer_h: u16 = 1;

    let [top_bar, top_divider, body, footer_divider, footer] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top_height),
            Constraint::Length(divider_h),
            Constraint::Min(1),
            Constraint::Length(divider_h),
            Constraint::Length(footer_h),
        ])
        .areas(inner);

    let (two_column, list_pane, mid_divider, detail_pane) = if body.width
        >= TWO_COLUMN_MIN_INNER_WIDTH
    {
        let left_width = ((u32::from(body.width) * 48) / 100)
            .clamp(34, u32::from(body.width.saturating_sub(32))) as u16;
        let [left, gap, right] = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(left_width),
                Constraint::Length(3),
                Constraint::Min(1),
            ])
            .areas(body);
        let divider = Rect::new(gap.x + 1, gap.y, 1, gap.height);
        (true, left, divider, right)
    } else {
        (false, body, Rect::default(), Rect::default())
    };

    let (scope_chip, origin_chip) = if matches!(picker.mode(), PickerMode::Rename { .. }) {
        (None, None)
    } else {
        compute_top_chips(top_bar, picker)
    };
    let footer_chips = compute_footer_chips(footer, picker, two_column);

    PickerLayout {
        region,
        inner,
        close_button,
        top_bar,
        top_divider,
        two_column,
        list_pane,
        mid_divider,
        detail_pane,
        footer_divider,
        footer,
        scope_chip,
        origin_chip,
        footer_chips,
    }
}

fn compute_top_chips(top_bar: Rect, picker: &SessionPickerOverlay) -> (Option<Rect>, Option<Rect>) {
    if top_bar.width < 32 || top_bar.height == 0 {
        return (None, None);
    }
    let count_text = format!(
        "{}/{}",
        picker.visible_sessions().len(),
        picker.scoped_total_count()
    );
    let scope_label = format!("[{}]", picker.scope().label());
    let origin_label = format!("[{}]", picker.origin().label());
    let count_w = UnicodeWidthStr::width(count_text.as_str()) as u16;
    let origin_w = UnicodeWidthStr::width(origin_label.as_str()) as u16;
    let scope_w = UnicodeWidthStr::width(scope_label.as_str()) as u16;
    let total_right = scope_w + 1 + origin_w + 2 + count_w;
    if total_right + 12 > top_bar.width {
        return (None, None);
    }
    let start_x = top_bar.right().saturating_sub(total_right);
    let scope_rect = Rect::new(start_x, top_bar.y, scope_w, 1);
    let origin_rect = Rect::new(start_x + scope_w + 1, top_bar.y, origin_w, 1);
    (Some(scope_rect), Some(origin_rect))
}

fn footer_action_specs(two_column: bool) -> &'static [(&'static str, SessionPickerPointer)] {
    if two_column {
        &[
            ("[Enter Resume]", SessionPickerPointer::FooterResume),
            ("[Alt+N New]", SessionPickerPointer::FooterNew),
            ("[F2 Rename]", SessionPickerPointer::FooterRename),
            ("[Del Delete]", SessionPickerPointer::FooterDelete),
            ("[Ctrl+Y Copy ID]", SessionPickerPointer::FooterCopyId),
            ("[Tab Scope]", SessionPickerPointer::ToggleScope),
        ]
    } else {
        &[
            ("[Enter Resume]", SessionPickerPointer::FooterResume),
            ("[Alt+N New]", SessionPickerPointer::FooterNew),
            ("[F2 Rename]", SessionPickerPointer::FooterRename),
            ("[Del Del]", SessionPickerPointer::FooterDelete),
        ]
    }
}

fn compute_footer_chips(
    footer: Rect,
    picker: &SessionPickerOverlay,
    two_column: bool,
) -> Vec<(SessionPickerPointer, Rect)> {
    if footer.is_empty() || picker.feedback().is_some() {
        return Vec::new();
    }
    let mut x = footer.x;
    let mut chips = Vec::new();
    for (label, pointer) in footer_action_specs(two_column) {
        let width = UnicodeWidthStr::width(*label) as u16;
        if x.saturating_add(width) > footer.right() {
            break;
        }
        chips.push((pointer.clone(), Rect::new(x, footer.y, width, 1)));
        x = x.saturating_add(width + 2);
    }
    chips
}

/// Renders the complete Session Picker modal (both standalone and in-session overlay).
pub(crate) fn render_session_picker(
    frame: &mut Frame<'_>,
    area: Rect,
    picker: &SessionPickerOverlay,
    theme: &TuiTheme,
    brand_badge: &str,
    now_unix_ms: u128,
) {
    let palette = Palette::from_theme(theme);
    let layout = compute_layout(area, picker);

    if picker.is_standalone() {
        frame.render_widget(Clear, area);
        frame.render_widget(Block::default().style(palette.surface_style()), area);
    }

    render_modal_container(frame, &layout, palette, brand_badge);
    if layout.inner.is_empty() {
        return;
    }

    match picker.mode() {
        PickerMode::Rename { session_id, input } => {
            render_rename_bar(frame, layout.top_bar, session_id, input, palette);
        }
        _ => {
            render_search_bar(frame, &layout, picker, palette);
        }
    }
    render_horizontal_divider(frame, layout.top_divider, palette);

    render_list_pane(frame, layout.list_pane, picker, palette, now_unix_ms);
    if layout.two_column {
        render_vertical_divider(frame, layout.mid_divider, palette);
        render_detail_pane(frame, layout.detail_pane, picker, palette, now_unix_ms);
    }

    render_horizontal_divider(frame, layout.footer_divider, palette);
    render_footer(frame, &layout, picker, palette);

    match picker.mode() {
        PickerMode::ConfirmDelete {
            session_id,
            title,
            meta_summary,
            confirm_focused,
        } => {
            render_confirm_delete_modal(
                frame,
                area,
                session_id,
                title,
                meta_summary,
                *confirm_focused,
                palette,
            );
        }
        PickerMode::ConfirmSwitchWorkspace {
            metadata,
            title,
            confirm_focused,
        } => {
            render_confirm_switch_modal(
                frame,
                area,
                SwitchModalProps {
                    from_dir: picker.workspace_root(),
                    to_dir: &metadata.workspace_root,
                    title,
                    session_id: &metadata.session_id,
                    confirm_focused: *confirm_focused,
                },
                palette,
            );
        }
        PickerMode::Notice(notice) => {
            render_notice_modal(frame, area, notice, picker.is_standalone(), palette);
        }
        PickerMode::Browse | PickerMode::Rename { .. } => {}
    }
}

/// Hit-tests a pointer click at `position` against the exact rectangles rendered
/// by `render_session_picker`.
pub(crate) fn session_picker_pointer(
    area: Rect,
    picker: &SessionPickerOverlay,
    position: Position,
    now_unix_ms: u128,
) -> Option<SessionPickerPointer> {
    match picker.mode() {
        PickerMode::ConfirmDelete { .. } => {
            let rects = confirm_delete_rects(area);
            if rects.cancel.contains(position) {
                return Some(SessionPickerPointer::ConfirmDeleteCancel);
            }
            if rects.delete.contains(position) {
                return Some(SessionPickerPointer::ConfirmDeleteAccept);
            }
            return None;
        }
        PickerMode::ConfirmSwitchWorkspace { .. } => {
            let rects = confirm_switch_rects(area);
            if rects.accept.contains(position) {
                return Some(SessionPickerPointer::ConfirmSwitchAccept);
            }
            if rects.cancel.contains(position) {
                return Some(SessionPickerPointer::ConfirmSwitchCancel);
            }
            return None;
        }
        PickerMode::Notice(_) => {
            let rects = notice_modal_rects(area, picker.is_standalone());
            if rects.new_btn.contains(position) {
                return Some(SessionPickerPointer::NoticeNew);
            }
            if rects.back_btn.contains(position) {
                return Some(SessionPickerPointer::NoticeBack);
            }
            if rects.quit_btn.is_some_and(|r| r.contains(position)) {
                return Some(SessionPickerPointer::NoticeQuit);
            }
            return None;
        }
        PickerMode::Rename { .. } => {
            let layout = compute_layout(area, picker);
            if layout.close_button.is_some_and(|r| r.contains(position)) {
                return Some(SessionPickerPointer::Close);
            }
            return None;
        }
        PickerMode::Browse => {}
    }

    let layout = compute_layout(area, picker);
    if layout.close_button.is_some_and(|r| r.contains(position)) {
        return Some(SessionPickerPointer::Close);
    }
    if layout.scope_chip.is_some_and(|r| r.contains(position)) {
        return Some(SessionPickerPointer::ToggleScope);
    }
    if layout.origin_chip.is_some_and(|r| r.contains(position)) {
        return Some(SessionPickerPointer::CycleOrigin);
    }
    for (pointer, rect) in &layout.footer_chips {
        if rect.contains(position) {
            return Some(pointer.clone());
        }
    }
    if layout.list_pane.contains(position) {
        let rows = picker.display_rows(now_unix_ms);
        let placements =
            compute_visible_cards(rows, picker.selected_session_id(), layout.list_pane.height);
        let rel_y = position.y.saturating_sub(layout.list_pane.y);
        for placement in placements {
            if rel_y >= placement.y_offset
                && rel_y < placement.y_offset.saturating_add(placement.height)
                && let ListDisplayRow::Session(item) = placement.row
            {
                return Some(SessionPickerPointer::SelectRow(
                    item.entry.metadata.session_id.clone(),
                ));
            }
        }
    }
    None
}

fn render_modal_container(
    frame: &mut Frame<'_>,
    layout: &PickerLayout,
    palette: Palette,
    brand_badge: &str,
) {
    frame.render_widget(Clear, layout.region);
    let surface = palette.surface_style();
    let mut block = Block::default()
        .title(Line::from(vec![
            Span::styled(
                brand_badge.to_owned(),
                Style::default()
                    .fg(palette.status)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(
                "Sessions ",
                Style::default()
                    .fg(palette.heading)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
        ]))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(
            Style::default()
                .fg(palette.focus)
                .add_modifier(Modifier::BOLD),
        )
        .style(surface);
    if layout.close_button.is_some() {
        block = block.title(
            Line::from(vec![
                Span::styled(
                    "[×]",
                    Style::default()
                        .fg(palette.muted)
                        .add_modifier(Modifier::BOLD)
                        .patch(surface),
                ),
                Span::styled(" ", surface),
            ])
            .alignment(Alignment::Right),
        );
    }
    frame.render_widget(block, layout.region);
}

fn render_search_bar(
    frame: &mut Frame<'_>,
    layout: &PickerLayout,
    picker: &SessionPickerOverlay,
    palette: Palette,
) {
    let area = layout.top_bar;
    if area.is_empty() {
        return;
    }
    let surface = palette.surface_style();
    let count_text = format!(
        "{}/{}",
        picker.visible_sessions().len(),
        picker.scoped_total_count()
    );
    let right_reserved = if let Some(scope_rect) = layout.scope_chip {
        area.right().saturating_sub(scope_rect.x).saturating_add(2)
    } else {
        0
    };
    let input_width = area.width.saturating_sub(right_reserved).max(4);
    let prefix = "Search: ";
    let prefix_w = UnicodeWidthStr::width(prefix) as u16;
    let query_box_w = usize::from(input_width.saturating_sub(prefix_w)).max(1);
    let viewport = picker.query_viewport(query_box_w);

    let mut spans = vec![Span::styled(
        prefix,
        Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    )];
    if picker.query().is_empty() {
        let placeholder = truncate_display("topic, messages, id, model...", query_box_w);
        spans.push(Span::styled(
            placeholder,
            Style::default()
                .fg(palette.muted)
                .add_modifier(Modifier::DIM)
                .patch(surface),
        ));
    } else {
        spans.push(Span::styled(
            viewport.text,
            Style::default().fg(palette.text).patch(surface),
        ));
    }

    if let (Some(scope_rect), Some(origin_rect)) = (layout.scope_chip, layout.origin_chip) {
        let used_w: usize = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        let target_x = usize::from(scope_rect.x.saturating_sub(area.x));
        let gap = target_x.saturating_sub(used_w).max(1);
        spans.push(Span::styled(" ".repeat(gap), surface));
        spans.push(Span::styled(
            format!("[{}]", picker.scope().label()),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ));
        let between = usize::from(origin_rect.x.saturating_sub(scope_rect.right())).max(1);
        spans.push(Span::styled(" ".repeat(between), surface));
        spans.push(Span::styled(
            format!("[{}]", picker.origin().label()),
            Style::default().fg(palette.text).patch(surface),
        ));
        spans.push(Span::styled("  ", surface));
        spans.push(Span::styled(
            count_text,
            Style::default().fg(palette.muted).patch(surface),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), area);

    if matches!(picker.mode(), PickerMode::Browse) {
        let cursor_x = area
            .x
            .saturating_add(prefix_w)
            .saturating_add(viewport.cursor_column as u16)
            .min(area.x.saturating_add(input_width).saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, area.y));
    }
}

fn render_rename_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    session_id: &SessionId,
    input: &crate::tui::input::TextInput,
    palette: Palette,
) {
    if area.is_empty() {
        return;
    }
    let surface = palette.surface_style();
    let prompt_prefix = "> ";
    let prefix_w = UnicodeWidthStr::width(prompt_prefix);
    let field_w = usize::from(area.width).saturating_sub(prefix_w).max(1);
    let viewport = input.viewport(field_w);

    let lines = vec![
        Line::from(vec![
            Span::styled(
                "Rename session ",
                Style::default()
                    .fg(palette.warning)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(
                format!("({})", session_id.as_str()),
                Style::default().fg(palette.muted).patch(surface),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                prompt_prefix,
                Style::default()
                    .fg(palette.focus)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(
                viewport.text,
                Style::default()
                    .fg(palette.text)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
        ]),
        Line::from(Span::styled(
            "Enter save  ·  clear to reset auto title  ·  Esc cancel",
            Style::default().fg(palette.muted).patch(surface),
        )),
    ];
    frame.render_widget(Paragraph::new(lines).style(surface), area);

    if area.height >= 2 {
        let cursor_x = area
            .x
            .saturating_add(prefix_w as u16)
            .saturating_add(viewport.cursor_column as u16)
            .min(area.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, area.y + 1));
    }
}

fn render_footer(
    frame: &mut Frame<'_>,
    layout: &PickerLayout,
    picker: &SessionPickerOverlay,
    palette: Palette,
) {
    let area = layout.footer;
    if area.is_empty() {
        return;
    }
    let surface = palette.surface_style();
    if let Some(feedback) = picker.feedback() {
        let color = if feedback.is_error {
            palette.error
        } else {
            palette.status
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                feedback.message.clone(),
                Style::default()
                    .fg(color)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            )))
            .style(surface),
            area,
        );
        return;
    }

    let mut spans = Vec::new();
    for (idx, (label, _)) in footer_action_specs(layout.two_column)
        .iter()
        .take(layout.footer_chips.len())
        .enumerate()
    {
        if idx > 0 {
            spans.push(Span::styled("  ", surface));
        }
        spans.push(Span::styled(
            (*label).to_owned(),
            Style::default().fg(palette.text).patch(surface),
        ));
    }
    let esc_hint = if picker.is_standalone() {
        "  Esc quit"
    } else {
        "  Esc close"
    };
    spans.push(Span::styled(
        esc_hint,
        Style::default().fg(palette.muted).patch(surface),
    ));
    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), area);
}
