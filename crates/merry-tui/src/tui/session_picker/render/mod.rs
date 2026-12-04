//! Pure theme-driven responsive renderer and shared mouse hit-tester for the
//! Session Picker (Desktop Wide, iPad Stacked, and iPhone Compact).
//!
//! Strictly lower-triangular: depends only on `model`, `state`, `time`,
//! `tui::theme`, `ratatui`, and `unicode_width` (never on `TuiState`,
//! `modal_frame`, `tokio`, or `controller`).

mod detail;
mod layout;
mod list;
mod modals;
mod style;

use self::{
    detail::{detail_preview_max_scroll, render_detail_pane},
    layout::{
        FooterChipTone, LayoutMode, PickerLayout, RenameButtonRects, compute_layout,
        format_count_label,
    },
    list::{compute_visible_cards, render_list_pane},
    modals::{
        SwitchModalProps, confirm_delete_rects, confirm_switch_rects, notice_modal_rects,
        render_confirm_delete_modal, render_confirm_switch_modal, render_notice_modal,
    },
    style::{
        Palette, render_horizontal_divider, render_vertical_divider, short_session_tag,
        truncate_display,
    },
};
use super::{
    model::{SessionPickerPointer, SessionPickerScope},
    state::{ListDisplayRow, PickerMode, SessionPickerOverlay},
};
use crate::tui::theme::TuiTheme;
use merry::events::SessionId;
use ratatui::{
    Frame,
    layout::{Alignment, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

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

    render_modal_container(frame, &layout, picker, palette, brand_badge);
    if layout.inner.is_empty() {
        return;
    }

    match picker.mode() {
        PickerMode::Rename { session_id, input } => {
            render_rename_bar(
                frame,
                layout.top_bar,
                session_id,
                input,
                layout.rename_buttons,
                palette,
            );
        }
        _ if !layout.compact_detail => {
            render_search_bar(frame, &layout, picker, palette);
        }
        _ => {}
    }
    render_horizontal_divider(frame, layout.top_divider, palette);

    if !layout.list_pane.is_empty() {
        render_list_pane(frame, layout.list_pane, picker, palette, now_unix_ms);
    }
    match layout.mode {
        LayoutMode::Wide => {
            render_vertical_divider(frame, layout.mid_divider, palette);
            render_detail_pane(
                frame,
                layout.detail_pane,
                picker,
                palette,
                now_unix_ms,
                true,
            );
        }
        LayoutMode::Stacked => {
            render_horizontal_divider(frame, layout.mid_divider, palette);
            render_detail_pane(
                frame,
                layout.detail_pane,
                picker,
                palette,
                now_unix_ms,
                true,
            );
        }
        LayoutMode::Compact if layout.compact_detail => {
            render_detail_pane(
                frame,
                layout.detail_pane,
                picker,
                palette,
                now_unix_ms,
                false,
            );
        }
        LayoutMode::Compact => {}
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

/// Returns `(is_compact_layout, preview_max_scroll)` for `area` so hosts can
/// keep `SessionPickerOverlay` bounds synchronized on resize, render, and scroll.
pub(crate) fn session_picker_viewport_metrics(
    area: Rect,
    picker: &SessionPickerOverlay,
    now_unix_ms: u128,
) -> (bool, u16) {
    let layout = compute_layout(area, picker);
    let max_scroll = detail_preview_max_scroll(layout.detail_pane, picker, now_unix_ms);
    (layout.mode == LayoutMode::Compact, max_scroll)
}

/// Returns true when `position` lies within the visible detail/preview pane so
/// mouse wheel events scroll the conversation preview rather than the list.
pub(crate) fn session_picker_is_detail_pane(
    area: Rect,
    picker: &SessionPickerOverlay,
    position: Position,
) -> bool {
    if !matches!(picker.mode(), PickerMode::Browse) {
        return false;
    }
    let layout = compute_layout(area, picker);
    !layout.detail_pane.is_empty() && layout.detail_pane.contains(position)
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
            if !rects.popup.contains(position) {
                return Some(SessionPickerPointer::DismissBackdrop);
            }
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
            if !rects.popup.contains(position) {
                return Some(SessionPickerPointer::DismissBackdrop);
            }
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
            if !rects.popup.contains(position) {
                return Some(SessionPickerPointer::DismissBackdrop);
            }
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
            if !layout.region.contains(position) {
                return Some(SessionPickerPointer::DismissBackdrop);
            }
            if layout.close_button.is_some_and(|r| r.contains(position)) {
                return Some(SessionPickerPointer::Close);
            }
            if let Some(buttons) = layout.rename_buttons {
                if buttons.save.contains(position) {
                    return Some(SessionPickerPointer::RenameSave);
                }
                if buttons.reset.contains(position) {
                    return Some(SessionPickerPointer::RenameReset);
                }
                if buttons.cancel.contains(position) {
                    return Some(SessionPickerPointer::RenameCancel);
                }
            }
            return None;
        }
        PickerMode::Browse => {}
    }

    let layout = compute_layout(area, picker);
    if !layout.region.contains(position) {
        return Some(SessionPickerPointer::DismissBackdrop);
    }
    if layout.close_button.is_some_and(|r| r.contains(position)) {
        return Some(SessionPickerPointer::Close);
    }
    if layout.back_button.is_some_and(|r| r.contains(position)) {
        return Some(SessionPickerPointer::CloseDetail);
    }
    if layout
        .clear_search_button
        .is_some_and(|r| r.contains(position))
    {
        return Some(SessionPickerPointer::ClearSearch);
    }
    if layout.scope_chip.is_some_and(|r| r.contains(position)) {
        return Some(SessionPickerPointer::ToggleScope);
    }
    if layout.origin_chip.is_some_and(|r| r.contains(position)) {
        return Some(SessionPickerPointer::CycleOrigin);
    }
    if layout.detail_chip.is_some_and(|r| r.contains(position)) {
        return Some(SessionPickerPointer::OpenDetail);
    }
    for (spec, rect) in &layout.footer_chips {
        if rect.contains(position) {
            return Some(spec.pointer.clone());
        }
    }
    if layout.list_pane.contains(position) {
        let rows = picker.display_rows(now_unix_ms);
        let window =
            compute_visible_cards(rows, picker.selected_session_id(), layout.list_pane.height);
        let rel_y = position.y.saturating_sub(layout.list_pane.y);
        for placement in window.placements {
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
    picker: &SessionPickerOverlay,
    palette: Palette,
    brand_badge: &str,
) {
    frame.render_widget(Clear, layout.region);
    let surface = palette.surface_style();
    let title_line = if layout.compact_detail {
        Line::from(vec![
            Span::styled(
                " ‹ Back ",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(" ", surface),
        ])
    } else {
        let context_label = match picker.scope() {
            SessionPickerScope::AllWorkspaces => Some("All dirs".to_owned()),
            SessionPickerScope::CurrentWorkspace => picker
                .workspace_root()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty()),
        };
        let mut spans = vec![
            Span::styled(
                brand_badge.to_owned(),
                Style::default()
                    .fg(palette.status)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(
                "Sessions",
                Style::default()
                    .fg(palette.heading)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
        ];
        if let Some(ctx) = context_label {
            let max_ctx = usize::from(layout.region.width).saturating_sub(20);
            if max_ctx >= 4 {
                spans.push(Span::styled(
                    format!(" · {}", truncate_display(&ctx, max_ctx)),
                    Style::default().fg(palette.muted).patch(surface),
                ));
            }
        }
        spans.push(Span::styled(" ", surface));
        Line::from(spans)
    };

    let mut block = Block::default()
        .title(title_line)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(
            Style::default()
                .fg(palette.focus)
                .add_modifier(Modifier::BOLD),
        )
        .style(surface);

    if layout.close_button.is_some() {
        let mut right_spans = Vec::new();
        if layout.compact_detail
            && let Some(entry) = picker.selected_entry()
        {
            right_spans.push(Span::styled(
                format!("{} ", short_session_tag(&entry.metadata.session_id)),
                Style::default().fg(palette.muted).patch(surface),
            ));
        }
        right_spans.push(Span::styled(
            " × ",
            Style::default()
                .fg(palette.muted)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ));
        right_spans.push(Span::styled(" ", surface));
        block = block.title(Line::from(right_spans).alignment(Alignment::Right));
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
    let count_text = format_count_label(picker);
    let count_w = UnicodeWidthStr::width(count_text.as_str()) as u16;
    let is_two_row = layout.mode == LayoutMode::Compact && area.height >= 2;

    let row0 = Rect::new(area.x, area.y, area.width, 1);
    let right_reserved = if is_two_row {
        count_w.saturating_add(if layout.clear_search_button.is_some() {
            4
        } else {
            2
        })
    } else if let Some(scope_rect) = layout.scope_chip {
        let clear_extra = if layout.clear_search_button.is_some() {
            4
        } else {
            2
        };
        row0.right()
            .saturating_sub(scope_rect.x)
            .saturating_add(clear_extra)
    } else {
        count_w.saturating_add(2)
    };
    let input_width = row0.width.saturating_sub(right_reserved).max(4);
    let prefix = "⌕ ";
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
        let placeholder_raw = if is_two_row {
            "Search…"
        } else {
            "Search sessions…"
        };
        let placeholder = truncate_display(placeholder_raw, query_box_w);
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

    if let Some(clear_rect) = layout.clear_search_button {
        let used_w: usize = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        let target_x = usize::from(clear_rect.x.saturating_sub(row0.x));
        let gap = target_x.saturating_sub(used_w).max(1);
        spans.push(Span::styled(" ".repeat(gap), surface));
        spans.push(Span::styled(
            "×",
            Style::default()
                .fg(palette.muted)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ));
    }

    if is_two_row {
        let used_w: usize = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        let gap = usize::from(row0.width)
            .saturating_sub(used_w + usize::from(count_w))
            .max(1);
        spans.push(Span::styled(" ".repeat(gap), surface));
        spans.push(Span::styled(
            count_text,
            Style::default().fg(palette.muted).patch(surface),
        ));
    } else if let Some(scope_rect) = layout.scope_chip {
        let used_w: usize = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        let target_x = usize::from(scope_rect.x.saturating_sub(row0.x));
        let gap = target_x.saturating_sub(used_w).max(1);
        spans.push(Span::styled(" ".repeat(gap), surface));
        spans.push(Span::styled(
            format!("[{}]", picker.scope().label()),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ));
        if let Some(origin_rect) = layout.origin_chip {
            let between = usize::from(origin_rect.x.saturating_sub(scope_rect.right())).max(1);
            spans.push(Span::styled(" ".repeat(between), surface));
            spans.push(Span::styled(
                format!("[{}]", picker.origin().label()),
                Style::default().fg(palette.text).patch(surface),
            ));
        }
        spans.push(Span::styled("  ", surface));
        spans.push(Span::styled(
            count_text,
            Style::default().fg(palette.muted).patch(surface),
        ));
    } else {
        let used_w: usize = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        let gap = usize::from(row0.width)
            .saturating_sub(used_w + usize::from(count_w))
            .max(1);
        spans.push(Span::styled(" ".repeat(gap), surface));
        spans.push(Span::styled(
            count_text,
            Style::default().fg(palette.muted).patch(surface),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), row0);

    if is_two_row {
        let row1 = Rect::new(area.x, area.y.saturating_add(1), area.width, 1);
        let mut r1_spans = Vec::new();
        if layout.scope_chip.is_some() {
            r1_spans.push(Span::styled(
                format!("[{}]", picker.scope().label()),
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ));
        }
        if layout.origin_chip.is_some() {
            r1_spans.push(Span::styled(" ", surface));
            r1_spans.push(Span::styled(
                format!("[{}]", picker.origin().label()),
                Style::default().fg(palette.text).patch(surface),
            ));
        }
        if let Some(detail_rect) = layout.detail_chip {
            let used_w: usize = r1_spans
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum();
            let target_x = usize::from(detail_rect.x.saturating_sub(row1.x));
            let gap = target_x.saturating_sub(used_w).max(1);
            r1_spans.push(Span::styled(" ".repeat(gap), surface));
            r1_spans.push(Span::styled(
                "[Detail ›]",
                Style::default()
                    .fg(palette.heading)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(r1_spans)).style(surface), row1);
    }

    if matches!(picker.mode(), PickerMode::Browse) {
        let cursor_x = row0
            .x
            .saturating_add(prefix_w)
            .saturating_add(viewport.cursor_column as u16)
            .min(row0.x.saturating_add(input_width).saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, row0.y));
    }
}

fn render_rename_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    session_id: &SessionId,
    input: &crate::tui::input::TextInput,
    buttons: Option<RenameButtonRects>,
    palette: Palette,
) {
    if area.is_empty() {
        return;
    }
    let surface = palette.surface_style();
    let prompt_prefix = "▌ ";
    let prefix_w = UnicodeWidthStr::width(prompt_prefix);
    let field_w = usize::from(area.width).saturating_sub(prefix_w).max(1);
    let viewport = input.viewport(field_w);

    let action_line = if let Some(btns) = buttons {
        let gap1 = usize::from(btns.reset.x.saturating_sub(btns.save.right())).max(1);
        let gap2 = usize::from(btns.cancel.x.saturating_sub(btns.reset.right())).max(1);
        Line::from(vec![
            Span::styled(
                "[Save]",
                Style::default()
                    .fg(palette.heading)
                    .bg(palette.selection_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ".repeat(gap1), surface),
            Span::styled(
                if btns.compact {
                    "[Reset]"
                } else {
                    "[Reset auto]"
                },
                Style::default().fg(palette.accent).patch(surface),
            ),
            Span::styled(" ".repeat(gap2), surface),
            Span::styled(
                "[Cancel]",
                Style::default().fg(palette.muted).patch(surface),
            ),
        ])
    } else {
        Line::from(Span::styled(
            "Enter save · Esc cancel",
            Style::default().fg(palette.muted).patch(surface),
        ))
    };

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
                format!("({})", short_session_tag(session_id)),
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
        action_line,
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
    if let Some(feedback) = picker.feedback()
        && !layout.footer_feedback_inline
    {
        let color = if feedback.is_error {
            palette.error
        } else {
            palette.status
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_display(&feedback.message, usize::from(area.width)),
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

    let gap = if layout.mode == LayoutMode::Compact {
        "  "
    } else {
        "   "
    };
    let mut spans = Vec::new();
    for (idx, (spec, _)) in layout.footer_chips.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(gap, surface));
        }
        let style = match spec.tone {
            FooterChipTone::Primary => Style::default()
                .fg(palette.heading)
                .bg(palette.selection_bg)
                .add_modifier(Modifier::BOLD),
            FooterChipTone::Normal => Style::default().fg(palette.text).patch(surface),
            FooterChipTone::Destructive => Style::default().fg(palette.error).patch(surface),
        };
        spans.push(Span::styled(spec.label, style));
    }

    if let Some(feedback) = picker.feedback()
        && layout.footer_feedback_inline
    {
        let used_w: usize = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        let budget = usize::from(area.width).saturating_sub(used_w + 2);
        if budget >= 4 {
            let text = truncate_display(&feedback.message, budget);
            let text_w = UnicodeWidthStr::width(text.as_str());
            let pad = usize::from(area.width)
                .saturating_sub(used_w + text_w)
                .max(2);
            let color = if feedback.is_error {
                palette.error
            } else {
                palette.status
            };
            spans.push(Span::styled(" ".repeat(pad), surface));
            spans.push(Span::styled(
                text,
                Style::default()
                    .fg(color)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ));
        }
    }

    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), area);
}
