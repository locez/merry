//! Model picker and reasoning effort picker ModalFrame renderers and hit-testers.

use super::{ModelPointer, PICKER_WIDTH, action_hint_line};
use crate::tui::{
    click_target::truncate_columns,
    modal_frame::{
        ModalRects, fuzzy_highlight_spans, modal_rects, modal_selection_style, modal_surface_style,
        pad_spans_to_width, render_divider, render_modal_frame, render_scrollbar,
        render_search_bar,
    },
    overlay_render::semantic_style,
    provider_overlay::ModelPickerOverlay,
    reasoning_picker::ReasoningPickerOverlay,
    state::TuiState,
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Position, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

pub(in crate::tui) fn render_model_picker(
    frame: &mut Frame<'_>,
    state: &TuiState,
    picker: &ModelPickerOverlay,
) {
    let (modal, rows) = model_picker_layout(frame.area());
    let title = if picker.is_multi_provider() {
        "Switch model"
    } else {
        "Models"
    };
    render_modal_frame(frame, state, modal, title, SemanticColor::BorderFocus, true);
    if modal.inner.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);

    // Header row: provider filter chips when multi-provider, else active provider name.
    if picker.is_multi_provider() {
        render_provider_filter_chips(frame, state, picker, rows[0], surface);
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    picker.display_name().to_owned(),
                    semantic_style(state, SemanticColor::Focus)
                        .add_modifier(Modifier::BOLD)
                        .patch(surface),
                ),
                Span::styled(
                    format!("  {}", picker.alias()),
                    semantic_style(state, SemanticColor::Muted).patch(surface),
                ),
            ]))
            .style(surface),
            rows[0],
        );
    }

    let visible = picker.visible_rows();
    let manual = picker.manual_model();
    let total_rows = visible.len() + usize::from(manual.is_some());
    let count_label = format!("{}/{}", visible.len(), picker.total_models());
    let search_row = Rect::new(rows[1].x, rows[1].y, rows[1].width, 1);
    let query_budget = usize::from(search_row.width)
        .saturating_sub(4 + count_label.len() + 4)
        .max(1);
    let query_vp = picker.query_viewport(query_budget);
    let placeholder = if picker.is_multi_provider() {
        "Search model or provider, or type custom ID…"
    } else {
        "Search models or type custom ID…"
    };
    render_search_bar(
        frame,
        state,
        search_row,
        picker.query(),
        placeholder,
        &query_vp.text,
        query_vp.cursor_column,
        Some(&count_label),
    );
    if rows[1].height >= 2 {
        render_divider(
            frame,
            state,
            Rect::new(rows[1].x, rows[1].y + 1, rows[1].width, 1),
        );
    }

    let list_height = usize::from(rows[2].height).max(1);
    let offset = picker.scroll_offset(list_height);
    let has_scrollbar = total_rows > list_height;
    let content_width = rows[2].width.saturating_sub(u16::from(has_scrollbar));
    let multi = picker.is_multi_provider();
    let right_col_budget: usize = if content_width >= 48 { 20 } else { 12 };
    let id_col = usize::from(content_width)
        .saturating_sub(4 + right_col_budget + 2)
        .max(12);

    let mut all_lines = Vec::with_capacity(total_rows.max(1));
    for (index, row) in visible.iter().enumerate() {
        let selected = index == picker.selected();
        let base = modal_selection_style(state, selected);
        let focus_style = semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(base);
        let bar = if selected { "▌ " } else { "  " };
        let dot = if row.is_active { "● " } else { "  " };
        let dot_style = if row.is_active {
            semantic_style(state, SemanticColor::Success)
                .add_modifier(Modifier::BOLD)
                .patch(base)
        } else {
            base
        };

        let is_deprecated = row.item.card().and_then(|c| c.status)
            == Some(merry::providers::ModelStatus::Deprecated);
        let id_display = truncate_columns(row.item.id(), id_col);
        let id_width = UnicodeWidthStr::width(id_display.as_str());
        let id_pad = id_col.saturating_sub(id_width);
        let id_base = if is_deprecated {
            semantic_style(state, SemanticColor::Muted).patch(base)
        } else {
            base.add_modifier(Modifier::BOLD)
        };
        let id_hl = semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            .patch(base);

        let mut spans = vec![
            Span::styled(bar, if selected { focus_style } else { base }),
            Span::styled(dot, dot_style),
        ];
        spans.extend(fuzzy_highlight_spans(
            &id_display,
            &row.id_positions,
            id_base,
            id_hl,
        ));
        if id_pad > 0 {
            spans.push(Span::styled(" ".repeat(id_pad), base));
        }

        let right_label = if multi {
            row.item
                .provider_display()
                .or_else(|| row.item.provider_alias())
                .unwrap_or("")
        } else {
            row.item.owner().unwrap_or("")
        };
        if !right_label.is_empty() {
            spans.push(Span::styled("  ", base));
            spans.push(Span::styled(
                truncate_columns(right_label, right_col_budget),
                semantic_style(state, SemanticColor::ToolKeyword).patch(base),
            ));
        }
        all_lines.push(pad_spans_to_width(spans, content_width, base));
    }

    if let Some(manual) = manual {
        let manual_index = visible.len();
        let selected = picker.selected() == manual_index;
        let base = modal_selection_style(state, selected);
        let focus_style = semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(base);
        let target_label = if multi {
            format!("Use custom on {}: {manual}", picker.active_filter_alias())
        } else {
            format!("Use custom: {manual}")
        };
        let spans = vec![
            Span::styled(
                if selected { "▌ " } else { "  " },
                if selected { focus_style } else { base },
            ),
            Span::styled("  ", base),
            Span::styled(target_label, focus_style),
        ];
        all_lines.push(pad_spans_to_width(spans, content_width, base));
    }

    if all_lines.is_empty() {
        all_lines.push(Line::from(Span::styled(
            "  No matching models — type any valid model ID and press Enter",
            semantic_style(state, SemanticColor::Muted).patch(surface),
        )));
    }

    let lines = all_lines
        .into_iter()
        .skip(offset)
        .take(list_height)
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines).style(surface),
        Rect::new(rows[2].x, rows[2].y, content_width, rows[2].height),
    );
    if has_scrollbar {
        render_scrollbar(frame, state, rows[2], total_rows, list_height, offset, true);
    }

    let selected_summary = visible
        .get(picker.selected())
        .and_then(|row| row.item.card())
        .and_then(format_model_card_summary);
    let (status, status_color) = if picker.is_loading() {
        (
            "Refreshing models in background…".to_owned(),
            SemanticColor::Muted,
        )
    } else if let Some(notice) = picker.notice() {
        (notice.to_owned(), SemanticColor::Warning)
    } else if let Some(error) = picker.error() {
        (error.to_owned(), SemanticColor::Error)
    } else if let Some(summary) = selected_summary {
        (
            truncate_columns(&summary, usize::from(rows[3].width)),
            SemanticColor::TextSecondary,
        )
    } else {
        (String::new(), SemanticColor::Muted)
    };
    let hints: &[(&str, &str)] = if multi {
        &[
            ("Enter", "Switch"),
            ("Tab", "Provider"),
            ("Ctrl+R", "Refresh"),
            ("Esc", "Close"),
        ]
    } else {
        &[("Enter", "Use"), ("Ctrl+R", "Refresh"), ("Esc", "Back")]
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                status,
                semantic_style(state, status_color).patch(surface),
            )),
            action_hint_line(state, hints, surface),
        ])
        .style(surface),
        rows[3],
    );
}

fn render_provider_filter_chips(
    frame: &mut Frame<'_>,
    state: &TuiState,
    picker: &ModelPickerOverlay,
    area: Rect,
    surface: ratatui::style::Style,
) {
    let mut spans = Vec::new();
    let chip_bg = state.theme().bg_color(SemanticColor::ChipBackground);
    let sel_bg = state.theme().bg_color(SemanticColor::SelectionBackground);

    let push_chip = |spans: &mut Vec<Span<'static>>, label: &str, active: bool| {
        if !spans.is_empty() {
            spans.push(Span::styled(" ", surface));
        }
        let mut style = if active {
            let mut s = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
            if let Some(bg) = sel_bg.or(chip_bg) {
                s = s.bg(bg);
            }
            s
        } else {
            let mut s = semantic_style(state, SemanticColor::Muted);
            if let Some(bg) = chip_bg {
                s = s.bg(bg);
            }
            s
        };
        if !active {
            style = style.patch(surface);
        }
        spans.push(Span::styled(format!(" {label} "), style));
    };

    push_chip(&mut spans, "All", picker.provider_filter().is_none());
    for (idx, (_, display)) in picker.providers().iter().enumerate() {
        push_chip(
            &mut spans,
            &truncate_columns(display, 18),
            picker.provider_filter() == Some(idx),
        );
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), area);
}

pub(in crate::tui) fn render_reasoning_picker(
    frame: &mut Frame<'_>,
    state: &TuiState,
    picker: &ReasoningPickerOverlay,
) {
    let (modal, rows) = reasoning_layout(frame.area());
    render_modal_frame(
        frame,
        state,
        modal,
        "Thinking mode",
        SemanticColor::BorderFocus,
        true,
    );
    if modal.inner.is_empty() {
        return;
    }
    let surface = modal_surface_style(state);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                picker.model().to_owned(),
                semantic_style(state, SemanticColor::Focus)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(
                format!("  {}", picker.alias()),
                semantic_style(state, SemanticColor::Muted).patch(surface),
            ),
        ]))
        .style(surface),
        rows[0],
    );

    let options = picker.visible_options();
    let custom = picker.custom_candidate();
    let total_rows = options.len() + usize::from(custom.is_some());
    let search_row = Rect::new(rows[1].x, rows[1].y, rows[1].width, 1);
    let query_vp = picker.query_viewport(usize::from(search_row.width).saturating_sub(6).max(1));
    render_search_bar(
        frame,
        state,
        search_row,
        picker.query(),
        "Filter presets or type custom value…",
        &query_vp.text,
        query_vp.cursor_column,
        None,
    );
    if rows[1].height >= 2 {
        render_divider(
            frame,
            state,
            Rect::new(rows[1].x, rows[1].y + 1, rows[1].width, 1),
        );
    }

    let list_height = usize::from(rows[2].height).max(1);
    let offset = picker.scroll_offset(list_height);
    let has_scrollbar = total_rows > list_height;
    let content_width = rows[2].width.saturating_sub(u16::from(has_scrollbar));

    let mut all_lines = Vec::with_capacity(total_rows);
    for (index, row) in options.iter().enumerate() {
        let selected = index == picker.selected();
        let base = modal_selection_style(state, selected);
        let focus_style = semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(base);
        let dot = if row.is_active { "● " } else { "  " };
        let dot_style = if row.is_active {
            semantic_style(state, SemanticColor::Success)
                .add_modifier(Modifier::BOLD)
                .patch(base)
        } else {
            base
        };
        let label_base = if row.value.is_none() {
            semantic_style(state, SemanticColor::TextSecondary).patch(base)
        } else {
            base.add_modifier(Modifier::BOLD)
        };
        let label_hl = semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            .patch(base);

        let mut spans = vec![
            Span::styled(
                if selected { "▌ " } else { "  " },
                if selected { focus_style } else { base },
            ),
            Span::styled(dot, dot_style),
        ];
        spans.extend(fuzzy_highlight_spans(
            &row.label,
            &row.positions,
            label_base,
            label_hl,
        ));
        if row.is_model_default {
            spans.push(Span::styled(
                "  (default)",
                semantic_style(state, SemanticColor::Muted).patch(base),
            ));
        }
        all_lines.push(pad_spans_to_width(spans, content_width, base));
    }

    if let Some(custom) = custom {
        let custom_index = options.len();
        let selected = picker.selected() == custom_index;
        let base = modal_selection_style(state, selected);
        let focus_style = semantic_style(state, SemanticColor::Focus)
            .add_modifier(Modifier::BOLD)
            .patch(base);
        let spans = vec![
            Span::styled(
                if selected { "▌ " } else { "  " },
                if selected { focus_style } else { base },
            ),
            Span::styled("  ", base),
            Span::styled(format!("Use custom: {custom}"), focus_style),
        ];
        all_lines.push(pad_spans_to_width(spans, content_width, base));
    }

    let lines = all_lines
        .into_iter()
        .skip(offset)
        .take(list_height)
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines).style(surface),
        Rect::new(rows[2].x, rows[2].y, content_width, rows[2].height),
    );
    if has_scrollbar {
        render_scrollbar(frame, state, rows[2], total_rows, list_height, offset, true);
    }

    let status = if let Some(error) = picker.error() {
        error
    } else if picker.is_reasoning_unsupported() {
        "Model does not advertise reasoning effort (custom value still allowed)"
    } else {
        "Pick a preset, Default (inherit), or type any custom reasoning effort"
    };
    let status_color = if picker.error().is_some() {
        SemanticColor::Error
    } else if picker.is_reasoning_unsupported() {
        SemanticColor::Warning
    } else {
        SemanticColor::Muted
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                status,
                semantic_style(state, status_color).patch(surface),
            )),
            action_hint_line(state, &[("Enter", "Apply"), ("Esc", "Close")], surface),
        ])
        .style(surface),
        rows[3],
    );
}

pub(crate) fn model_picker_pointer(
    area: Rect,
    picker: &ModelPickerOverlay,
    position: Position,
) -> Option<ModelPointer> {
    let (modal, rows) = model_picker_layout(area);
    if modal.close_hit(position) || modal.backdrop_hit(position) {
        return Some(ModelPointer::Close);
    }
    if picker.is_multi_provider()
        && rows[0].contains(position)
        && let Some(filter) = provider_filter_chip_hit(rows[0], picker, position)
    {
        return Some(ModelPointer::ProviderFilter(filter));
    }
    if !picker.query().is_empty()
        && position.y == rows[1].y
        && position.x >= rows[1].right().saturating_sub(2)
        && position.x < rows[1].right()
    {
        return Some(ModelPointer::ClearQuery);
    }
    if !rows[2].contains(position) {
        return None;
    }
    let visible = picker.visible_rows();
    let list_height = usize::from(rows[2].height).max(1);
    let offset = picker.scroll_offset(list_height);
    let local = usize::from(position.y.saturating_sub(rows[2].y));
    if local >= list_height {
        return None;
    }
    let index = offset + local;
    if index < visible.len() {
        return Some(ModelPointer::Row(index));
    }
    if index == visible.len() && picker.manual_model().is_some() {
        return Some(ModelPointer::Manual);
    }
    None
}

fn provider_filter_chip_hit(
    row: Rect,
    picker: &ModelPickerOverlay,
    position: Position,
) -> Option<Option<usize>> {
    let mut cursor_x = row.x;
    let mut check = |label: &str| -> bool {
        let w = u16::try_from(UnicodeWidthStr::width(label) + 2).unwrap_or(0);
        let hit = position.x >= cursor_x && position.x < cursor_x.saturating_add(w);
        cursor_x = cursor_x.saturating_add(w + 1);
        hit
    };
    if check("All") {
        return Some(None);
    }
    for (idx, (_, display)) in picker.providers().iter().enumerate() {
        if check(&truncate_columns(display, 18)) {
            return Some(Some(idx));
        }
    }
    None
}

pub(crate) fn reasoning_pointer(
    area: Rect,
    picker: &ReasoningPickerOverlay,
    position: Position,
) -> Option<Result<usize, ()>> {
    let (modal, rows) = reasoning_layout(area);
    if modal.close_hit(position) || modal.backdrop_hit(position) {
        return Some(Err(()));
    }
    if !rows[2].contains(position) {
        return None;
    }
    let list_height = usize::from(rows[2].height).max(1);
    let offset = picker.scroll_offset(list_height);
    let local = usize::from(position.y.saturating_sub(rows[2].y));
    if local >= list_height {
        return None;
    }
    let index = offset + local;
    (index < picker.option_count()).then_some(Ok(index))
}

fn format_model_card_summary(card: &merry::providers::ModelCard) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(name) = card.display_name.as_deref() {
        parts.push(name.to_owned());
    }
    if let Some(ctx) = card.effective_context_window() {
        parts.push(format!("{} ctx", format_compact_tokens(ctx.get())));
    }
    if let Some(out) = card.max_output_tokens {
        parts.push(format!("{} out", format_compact_tokens(out.get())));
    }
    if let Some(reasoning) = card.reasoning.as_ref()
        && reasoning.supported
    {
        if reasoning.supported_efforts.is_empty() {
            parts.push("think".to_owned());
        } else {
            let list = reasoning
                .supported_efforts
                .iter()
                .map(merry::providers::ReasoningEffort::as_str)
                .collect::<Vec<_>>()
                .join("/");
            parts.push(format!("think:{list}"));
        }
    }
    if card.input_modalities.is_some_and(|m| m.image) {
        parts.push("vision".to_owned());
    }
    if card.supports_tool_call == Some(true) {
        parts.push("tools".to_owned());
    }
    if let Some(cost) = card.cost.as_ref()
        && let (Some(inp), Some(out)) = (cost.input, cost.output)
    {
        parts.push(format!("{}/{} per 1M", inp.format_usd(), out.format_usd()));
    }
    if card.status == Some(merry::providers::ModelStatus::Deprecated) {
        parts.push("deprecated".to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let m = tokens as f64 / 1_000_000.0;
        if tokens.is_multiple_of(1_000_000) {
            format!("{}M", tokens / 1_000_000)
        } else {
            format!("{m:.1}M")
        }
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

fn model_picker_layout(area: Rect) -> (ModalRects, std::rc::Rc<[Rect]>) {
    let modal = modal_rects(area, PICKER_WIDTH, 22);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .split(modal.inner);
    (modal, rows)
}

fn reasoning_layout(area: Rect) -> (ModalRects, std::rc::Rc<[Rect]>) {
    let modal = modal_rects(area, PICKER_WIDTH, 18);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .split(modal.inner);
    (modal, rows)
}
