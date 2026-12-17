use super::{
    click_target::{OverlayPointer, chip_hit, chip_line, truncate_columns},
    modal_frame::{
        ModalRects, fuzzy_highlight_spans, modal_rects, modal_selection_style, modal_surface_style,
        pad_spans_to_width, render_divider, render_modal_frame, render_scrollbar,
        render_search_bar,
    },
    overlay::{
        CommandPalette, MessageDialogKind, MessageDialogOverlay, Overlay, VisiblePaletteEntry,
    },
    state::TuiState,
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

const MAX_OVERLAY_WIDTH: u16 = 86;

enum CommandPaletteRow<'a> {
    Category(&'a str),
    Entry {
        index: usize,
        item: VisiblePaletteEntry<'a>,
    },
}

pub(crate) fn render_overlay(frame: &mut Frame<'_>, state: &TuiState) {
    let Some(overlay) = state.overlay() else {
        return;
    };

    match overlay {
        Overlay::CommandDetails(details) => {
            super::command_details::render_details(frame, state, details)
        }
        Overlay::CommandPalette(palette) => {
            render_command_palette(frame, state, palette);
        }
        Overlay::Settings(settings) => {
            super::settings_render::render_settings(frame, state, settings)
        }
        Overlay::Skills(picker) => {
            super::skills_overlay::render_skills_overlay(frame, state, picker)
        }
        Overlay::SessionPicker(picker) => super::session_picker::render_session_picker(
            frame,
            frame.area(),
            picker,
            state.theme(),
            state.primary_brand_badge(),
            super::session_list::now_unix_ms(),
        ),
        Overlay::ProviderManager(manager) => {
            super::provider_render::render_provider_manager(frame, state, manager)
        }
        Overlay::ModelPicker(picker) => {
            super::provider_render::render_model_picker(frame, state, picker)
        }
        Overlay::ReasoningPicker(picker) => {
            super::provider_render::render_reasoning_picker(frame, state, picker)
        }
        Overlay::PlanView(plan_view) => super::plan_view::render_plan_view(frame, state, plan_view),
        Overlay::HandoffPreview(preview) => {
            super::handoff_view::render_handoff_preview(frame, state, preview)
        }
        Overlay::PermissionReview(review) => {
            super::permission_render::render_permission_review(frame, state, review)
        }
        Overlay::Dialog(dialog) => render_message_dialog(frame, state, dialog),
        Overlay::SubagentInspect(takeover) => {
            super::subagent_view::render_subagent_takeover(frame, state, takeover)
        }
        Overlay::BackgroundTaskInspect(inspector) => {
            super::render::task_dock::render_background_task_overlay(frame, state, inspector)
        }
    }
}

fn render_message_dialog(frame: &mut Frame<'_>, state: &TuiState, dialog: &MessageDialogOverlay) {
    let split = dialog_split(frame.area(), dialog.message());
    let border_color = match dialog.kind() {
        MessageDialogKind::Info => SemanticColor::BorderFocus,
        MessageDialogKind::Error => SemanticColor::Error,
    };
    render_modal_frame(
        frame,
        state,
        split.modal,
        dialog.title(),
        border_color,
        true,
    );
    frame.render_widget(
        Paragraph::new(dialog.message().to_owned())
            .style(semantic_style(state, SemanticColor::Assistant).patch(code_surface_style(state)))
            .wrap(Wrap { trim: false }),
        split.body,
    );
    render_divider(frame, state, split.divider);
    frame.render_widget(
        Paragraph::new(chip_line(state, &["Close"])).style(code_surface_style(state)),
        split.footer,
    );
}

fn estimated_wrapped_lines(message: &str, width: usize) -> usize {
    message
        .lines()
        .map(|line| UnicodeWidthStr::width(line).max(1).div_ceil(width.max(1)))
        .sum::<usize>()
        .max(1)
}

fn render_command_palette(frame: &mut Frame<'_>, state: &TuiState, palette: &CommandPalette) {
    let visible = palette.visible_entries();
    let grouped = palette.query().trim().is_empty();
    let command_rows = command_palette_rows(visible, grouped);
    let height = (command_rows.len() as u16 + 7).clamp(10, 24);
    let modal = modal_rects(frame.area(), MAX_OVERLAY_WIDTH, height);
    render_modal_frame(
        frame,
        state,
        modal,
        "Commands",
        SemanticColor::BorderFocus,
        true,
    );
    let inner = modal.inner;
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let surface = modal_surface_style(state);
    let rows = palette_layout(inner);

    let count_label = format!(
        "{}/{}",
        command_rows
            .iter()
            .filter(|r| matches!(r, CommandPaletteRow::Entry { .. }))
            .count(),
        palette.total_entries()
    );
    let search_row = Rect::new(rows[0].x, rows[0].y, rows[0].width, 1);
    let query_budget = usize::from(search_row.width)
        .saturating_sub(4 + count_label.len() + 4)
        .max(1);
    let query_vp = palette.query_viewport(query_budget);
    render_search_bar(
        frame,
        state,
        search_row,
        palette.query(),
        "Search commands, providers, thinking, settings, skills…",
        &query_vp.text,
        query_vp.cursor_column,
        Some(&count_label),
    );
    if rows[0].height >= 2 {
        render_divider(
            frame,
            state,
            Rect::new(rows[0].x, rows[0].y + 1, rows[0].width, 1),
        );
    }

    let visible_height = usize::from(rows[1].height).max(1);
    let has_scrollbar = command_rows.len() > visible_height;
    let content_width = rows[1].width.saturating_sub(u16::from(has_scrollbar));
    let selected_row = command_rows
        .iter()
        .position(|row| {
            matches!(row, CommandPaletteRow::Entry { index, .. } if *index == palette.selected())
        })
        .unwrap_or(0);
    let scroll_offset = palette.scroll_offset(selected_row, command_rows.len(), visible_height);

    let lines = if command_rows.is_empty() {
        vec![Line::from(Span::styled(
            format!(
                "  No matching commands, providers, settings, or skills for \"{}\"",
                palette.query().trim()
            ),
            semantic_style(state, SemanticColor::Muted).patch(surface),
        ))]
    } else {
        command_rows
            .iter()
            .skip(scroll_offset)
            .take(visible_height)
            .map(|row| match row {
                CommandPaletteRow::Category(category) => {
                    command_category_line(state, category, surface)
                }
                CommandPaletteRow::Entry { index, item } => palette_entry_line(
                    state,
                    item,
                    !grouped,
                    content_width,
                    *index == palette.selected(),
                ),
            })
            .collect::<Vec<_>>()
    };
    frame.render_widget(
        Paragraph::new(lines).style(surface),
        Rect::new(rows[1].x, rows[1].y, content_width, rows[1].height),
    );
    if has_scrollbar {
        render_scrollbar(
            frame,
            state,
            rows[1],
            command_rows.len(),
            visible_height,
            scroll_offset,
            true,
        );
    }

    if rows[2].height >= 2 {
        render_divider(
            frame,
            state,
            Rect::new(rows[2].x, rows[2].y, rows[2].width, 1),
        );
        let footer_area = Rect::new(rows[2].x, rows[2].y + 1, rows[2].width, 1);
        let esc_label = if palette.query().is_empty() {
            "Close"
        } else {
            "Clear"
        };
        let footer = Line::from(vec![
            Span::styled(
                "Enter",
                semantic_style(state, SemanticColor::Focus)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(
                " Run   ",
                semantic_style(state, SemanticColor::Muted).patch(surface),
            ),
            Span::styled(
                "Ctrl+N/P",
                semantic_style(state, SemanticColor::Focus)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(
                " Move   ",
                semantic_style(state, SemanticColor::Muted).patch(surface),
            ),
            Span::styled(
                "Esc",
                semantic_style(state, SemanticColor::Focus)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(
                format!(" {esc_label}"),
                semantic_style(state, SemanticColor::Muted).patch(surface),
            ),
        ]);
        frame.render_widget(Paragraph::new(footer).style(surface), footer_area);
    }
}

fn palette_layout(inner: Rect) -> std::rc::Rc<[Rect]> {
    let footer_h = if inner.height >= 6 { 2 } else { 0 };
    Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(footer_h),
        ])
        .split(inner)
}

fn palette_entry_line(
    state: &TuiState,
    item: &VisiblePaletteEntry<'_>,
    show_group_badge: bool,
    width: u16,
    selected: bool,
) -> Line<'static> {
    let entry = item.entry;
    let base = modal_selection_style(state, selected);
    let accent = if selected {
        foreground_on_base(state, SemanticColor::Focus, base).add_modifier(Modifier::BOLD)
    } else {
        base
    };
    let dot_str = if entry.is_active { "● " } else { "" };
    let dot_style = if entry.is_active {
        foreground_on_base(state, SemanticColor::Success, base).add_modifier(Modifier::BOLD)
    } else {
        base
    };
    let prefix = if selected { "  ▌ " } else { "    " };
    let right_text = if show_group_badge {
        if entry.detail.is_empty() {
            format!("[{}]", entry.group)
        } else {
            format!("{}  [{}]", truncate_columns(&entry.detail, 24), entry.group)
        }
    } else {
        truncate_columns(&entry.detail, 32)
    };

    let total_w = usize::from(width);
    let prefix_w = UnicodeWidthStr::width(prefix) + UnicodeWidthStr::width(dot_str);
    let right_w = UnicodeWidthStr::width(right_text.as_str());
    let label_budget = total_w.saturating_sub(prefix_w + right_w + 2).max(10);
    let label_display = truncate_columns(&entry.label, label_budget);
    let label_w = UnicodeWidthStr::width(label_display.as_str());
    let gap = total_w.saturating_sub(prefix_w + label_w + right_w).max(1);

    let label_base = base.add_modifier(Modifier::BOLD);
    let label_hl = foreground_on_base(state, SemanticColor::Focus, base)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);

    let mut spans = vec![Span::styled(prefix, accent)];
    if !dot_str.is_empty() {
        spans.push(Span::styled(dot_str, dot_style));
    }
    spans.extend(fuzzy_highlight_spans(
        &label_display,
        &item.label_positions,
        label_base,
        label_hl,
    ));
    spans.push(Span::styled(" ".repeat(gap), base));
    if !right_text.is_empty() {
        spans.push(Span::styled(
            right_text,
            foreground_on_base(state, SemanticColor::ToolKeyword, base),
        ));
    }
    pad_spans_to_width(spans, width, base)
}

fn command_palette_rows<'a>(
    entries: Vec<VisiblePaletteEntry<'a>>,
    grouped: bool,
) -> Vec<CommandPaletteRow<'a>> {
    let mut rows = Vec::with_capacity(entries.len().saturating_add(6));
    let mut previous_category: Option<&'a str> = None;
    for (index, item) in entries.into_iter().enumerate() {
        if grouped && previous_category != Some(item.entry.group.as_str()) {
            previous_category = Some(item.entry.group.as_str());
            rows.push(CommandPaletteRow::Category(item.entry.group.as_str()));
        }
        rows.push(CommandPaletteRow::Entry { index, item });
    }
    rows
}

fn command_category_line(state: &TuiState, category: &str, surface: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled("  ", surface),
        Span::styled(
            category.to_owned(),
            semantic_style(state, SemanticColor::Focus)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ),
    ])
}

pub(super) fn centered_rect(area: Rect, max_width: u16, desired_height: u16) -> Rect {
    let width = area.width.saturating_sub(4).min(max_width).max(1);
    let height = area.height.saturating_sub(2).min(desired_height).max(1);
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

pub(super) fn inset(region: Rect, horizontal: u16, vertical: u16) -> Rect {
    Rect::new(
        region.x.saturating_add(horizontal),
        region.y.saturating_add(vertical),
        region.width.saturating_sub(horizontal.saturating_mul(2)),
        region.height.saturating_sub(vertical.saturating_mul(2)),
    )
}

pub(super) fn code_surface_style(state: &TuiState) -> Style {
    modal_surface_style(state)
}

fn foreground_on_base(state: &TuiState, slot: SemanticColor, base: Style) -> Style {
    state
        .theme()
        .color(slot)
        .map_or(base, |color| base.fg(color))
}

pub(super) fn semantic_style(state: &TuiState, slot: SemanticColor) -> Style {
    state
        .theme()
        .color(slot)
        .map_or_else(Style::default, |color| Style::default().fg(color))
}

struct OverlaySplit {
    modal: ModalRects,
    body: Rect,
    divider: Rect,
    footer: Rect,
}

pub(crate) fn overlay_pointer(
    state: &TuiState,
    area: Rect,
    position: Position,
) -> Option<OverlayPointer> {
    match state.overlay()? {
        Overlay::CommandPalette(palette) => {
            let visible = palette.visible_entries();
            let grouped = palette.query().trim().is_empty();
            let command_rows = command_palette_rows(visible, grouped);
            let height = (command_rows.len() as u16 + 7).clamp(10, 24);
            let modal = modal_rects(area, MAX_OVERLAY_WIDTH, height);
            if modal.close_hit(position) || modal.backdrop_hit(position) {
                return Some(OverlayPointer::CloseModal);
            }
            if !palette.query().is_empty()
                && !modal.inner.is_empty()
                && position.y == modal.inner.y
                && position.x >= modal.inner.right().saturating_sub(2)
                && position.x < modal.inner.right()
            {
                return Some(OverlayPointer::PaletteClearQuery);
            }
            palette_command_at(modal, &command_rows, palette, position).map(OverlayPointer::Palette)
        }
        Overlay::Settings(settings) => {
            super::settings_render::settings_pointer(state, settings, area, position)
                .map(OverlayPointer::Settings)
        }
        Overlay::Skills(picker) => {
            match super::skills_overlay::skills_overlay_pointer(area, picker, position) {
                Some(super::skills_overlay::SkillsPointer::Close) => {
                    Some(OverlayPointer::CloseModal)
                }
                Some(super::skills_overlay::SkillsPointer::Row(index)) => {
                    Some(OverlayPointer::Skill(index))
                }
                None => None,
            }
        }
        Overlay::SessionPicker(picker) => super::session_picker::session_picker_pointer(
            area,
            picker,
            position,
            super::session_list::now_unix_ms(),
        )
        .map(OverlayPointer::SessionPicker),
        Overlay::PlanView(_) => {
            super::plan_view::plan_view_pointer(state, area, position).map(OverlayPointer::PlanView)
        }
        Overlay::HandoffPreview(_) => {
            super::handoff_view::handoff_preview_pointer(state, area, position)
                .map(OverlayPointer::HandoffPreview)
        }
        Overlay::PermissionReview(review) => {
            super::permission_render::permission_review_pointer(state, area, review, position)
        }
        Overlay::Dialog(dialog) => {
            let split = dialog_split(area, dialog.message());
            if split.modal.close_hit(position) {
                return Some(OverlayPointer::DialogClose);
            }
            chip_hit(
                Position::new(split.footer.x, split.footer.y),
                &["Close"],
                position,
            )
            .map(|_| OverlayPointer::DialogClose)
        }
        Overlay::ProviderManager(manager) => {
            super::provider_render::provider_manager_pointer(area, manager, position)
                .map(OverlayPointer::ProviderWorkbench)
        }
        Overlay::ModelPicker(picker) => {
            match super::provider_render::model_picker_pointer(area, picker, position) {
                Some(super::provider_render::ModelPointer::Row(index)) => {
                    Some(OverlayPointer::Model(index))
                }
                Some(super::provider_render::ModelPointer::Manual) => {
                    Some(OverlayPointer::ModelManual)
                }
                Some(super::provider_render::ModelPointer::ProviderFilter(filter)) => {
                    Some(OverlayPointer::ModelProviderFilter(filter))
                }
                Some(super::provider_render::ModelPointer::ClearQuery) => {
                    Some(OverlayPointer::ModelClearQuery)
                }
                Some(super::provider_render::ModelPointer::Close) => {
                    Some(OverlayPointer::CloseModal)
                }
                None => None,
            }
        }
        Overlay::ReasoningPicker(picker) => {
            match super::provider_render::reasoning_pointer(area, picker, position) {
                Some(Ok(index)) => Some(OverlayPointer::Reasoning(index)),
                Some(Err(())) => Some(OverlayPointer::CloseModal),
                None => None,
            }
        }
        Overlay::CommandDetails(details) => {
            super::command_details::details_pointer(state, area, details, position)
        }
        Overlay::SubagentInspect(_) => {
            super::subagent_view::subagent_takeover_pointer(state, area, position)
                .map(OverlayPointer::Subagent)
        }
        Overlay::BackgroundTaskInspect(inspector) => {
            super::render::task_dock::background_task_overlay_pointer(
                state, inspector, area, position,
            )
            .map(OverlayPointer::BackgroundTask)
        }
    }
}

fn dialog_split(area: Rect, message: &str) -> OverlaySplit {
    let desired_width = area.width.clamp(8, 72);
    let content_width = usize::from(desired_width.saturating_sub(6).max(1));
    let body_lines = estimated_wrapped_lines(message, content_width);
    let desired_height = u16::try_from(body_lines.saturating_add(7))
        .unwrap_or(20)
        .clamp(8, 20);
    split_overlay(area, desired_width, desired_height, 1)
}

fn split_overlay(area: Rect, width: u16, height: u16, footer_height: u16) -> OverlaySplit {
    let modal = modal_rects(area, width, height);
    let inner = modal.inner;
    let divider_height = u16::from(inner.height >= footer_height.saturating_add(3));
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(divider_height),
            Constraint::Length(footer_height),
        ])
        .split(inner);
    OverlaySplit {
        modal,
        body: rows[0],
        divider: rows[1],
        footer: rows[2],
    }
}

fn palette_command_at(
    modal: ModalRects,
    command_rows: &[CommandPaletteRow<'_>],
    palette: &CommandPalette,
    position: Position,
) -> Option<usize> {
    let inner = modal.inner;
    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    let rows = palette_layout(inner);
    if !rows[1].contains(position) {
        return None;
    }
    let visible_height = usize::from(rows[1].height).max(1);
    let selected_row = command_rows
        .iter()
        .position(|row| {
            matches!(row, CommandPaletteRow::Entry { index, .. } if *index == palette.selected())
        })
        .unwrap_or(0);
    let scroll_offset = palette.scroll_offset(selected_row, command_rows.len(), visible_height);
    let local = usize::from(position.y.saturating_sub(rows[1].y));
    match command_rows.get(scroll_offset + local)? {
        CommandPaletteRow::Entry { index, .. } => Some(*index),
        CommandPaletteRow::Category(_) => None,
    }
}
