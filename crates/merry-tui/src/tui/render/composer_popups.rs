//! Completion menu and history search popup rows above the main composer.

use super::composer::{COMPOSER_SELECTED_MARKER, composer_side_pad_str, composer_side_padding};
use crate::tui::{
    state::TuiState,
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor,
};
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

pub(super) const MAX_COMPLETION_PREVIEW_HEIGHT: u16 = 8;

pub(super) fn desired_completion_preview_height(state: &TuiState) -> u16 {
    if let Some(search) = state.history_search() {
        return u16::try_from(search.matches().len())
            .unwrap_or(MAX_COMPLETION_PREVIEW_HEIGHT)
            .clamp(1, MAX_COMPLETION_PREVIEW_HEIGHT);
    }
    state
        .completion_menu()
        .map(|menu| {
            u16::try_from(menu.items().len())
                .unwrap_or(MAX_COMPLETION_PREVIEW_HEIGHT)
                .min(MAX_COMPLETION_PREVIEW_HEIGHT)
        })
        .unwrap_or(0)
}

pub(super) fn completion_lines(state: &TuiState, region: Rect) -> Vec<Line<'static>> {
    if state.history_search_active() {
        return history_search_lines(state, region);
    }
    let Some(menu) = state.completion_menu() else {
        return Vec::new();
    };
    let surface_bg = state.theme().bg_color(SemanticColor::SurfaceSubtle);
    let selected_bg = state.theme().bg_color(SemanticColor::SelectionBackground);
    let (start, end) = menu.visible_window(usize::from(region.height));
    let total_items = menu.items().len();
    let show_counter = total_items > (end - start);
    let side_pad = usize::from(composer_side_padding(region.width));
    let pad = composer_side_pad_str(region.width);
    let label_width = side_pad + 2;
    let content_width = usize::from(region.width).saturating_sub(label_width + side_pad);
    let has_any_detail = menu
        .items()
        .iter()
        .any(|item| item.detail().is_some_and(|detail| !detail.is_empty()));
    // Measure across the entire menu so the description column never shifts as
    // the user scrolls through items of varying name lengths.
    let value_col_width = if has_any_detail {
        menu.items()
            .iter()
            .map(|item| {
                UnicodeWidthStr::width(item.value())
                    + item.suffix().map_or(0, UnicodeWidthStr::width)
            })
            .max()
            .unwrap_or(12)
            .min(content_width / 2)
    } else {
        content_width
    };

    menu.items()[start..end]
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let index = start + offset;
            let selected = index == menu.selected_index();
            let row_bg = if selected { selected_bg } else { surface_bg };
            let with_bg = |style: Style| row_bg.map_or(style, |bg| style.bg(bg));
            let base_style = with_bg(if selected {
                semantic_style(state, SemanticColor::Assistant).add_modifier(Modifier::BOLD)
            } else {
                semantic_style(state, SemanticColor::TextSecondary)
            });
            let highlight_style =
                with_bg(semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD));
            let suffix_style = with_bg(semantic_style(state, SemanticColor::Muted));
            let detail_style = with_bg(semantic_style(state, SemanticColor::Muted));
            let marker = if selected {
                COMPOSER_SELECTED_MARKER
            } else {
                "  "
            };
            let label_text = format!("{pad}{marker}");

            let counter_text = if selected && show_counter {
                format!(" {}/{total_items}", index + 1)
            } else {
                String::new()
            };
            let counter_width = UnicodeWidthStr::width(counter_text.as_str());
            let row_content_width = content_width.saturating_sub(counter_width);

            let col1_budget = if has_any_detail {
                value_col_width.min(row_content_width)
            } else {
                row_content_width
            };
            let value_text = truncate_columns(item.value(), col1_budget);
            let value_width = UnicodeWidthStr::width(value_text.as_str());
            let suffix_budget = col1_budget.saturating_sub(value_width);
            let suffix_text = item
                .suffix()
                .filter(|suffix| !suffix.is_empty() && suffix_budget > 0)
                .map(|suffix| truncate_columns(suffix, suffix_budget))
                .unwrap_or_default();
            let col1_used = value_width + UnicodeWidthStr::width(suffix_text.as_str());

            let detail_pad =
                if has_any_detail && item.detail().is_some_and(|detail| !detail.is_empty()) {
                    col1_budget.saturating_sub(col1_used) + 2
                } else {
                    0
                };
            let detail_budget = row_content_width
                .saturating_sub(col1_used)
                .saturating_sub(detail_pad);
            let detail_text = item
                .detail()
                .filter(|detail| !detail.is_empty() && detail_budget > 0)
                .map(|detail| {
                    format!(
                        "{}{}",
                        " ".repeat(detail_pad),
                        truncate_columns(detail, detail_budget)
                    )
                })
                .unwrap_or_default();

            let used = UnicodeWidthStr::width(label_text.as_str())
                + col1_used
                + UnicodeWidthStr::width(detail_text.as_str())
                + counter_width
                + side_pad;
            let trailing = " ".repeat(usize::from(region.width).saturating_sub(used));

            let mut spans = vec![Span::styled(label_text, highlight_style)];
            spans.extend(crate::tui::modal_frame::fuzzy_highlight_spans(
                &value_text,
                item.match_positions(),
                base_style,
                highlight_style,
            ));
            if !suffix_text.is_empty() {
                spans.push(Span::styled(suffix_text, suffix_style));
            }
            spans.push(Span::styled(detail_text, detail_style));
            spans.push(Span::styled(trailing, detail_style));
            if !counter_text.is_empty() {
                spans.push(Span::styled(counter_text, detail_style));
            }
            if side_pad > 0 {
                spans.push(Span::styled(pad, detail_style));
            }
            Line::from(spans)
        })
        .collect()
}

fn history_search_lines(state: &TuiState, region: Rect) -> Vec<Line<'static>> {
    let Some(search) = state.history_search() else {
        return Vec::new();
    };
    let surface_bg = state.theme().bg_color(SemanticColor::SurfaceSubtle);
    let selected_bg = state.theme().bg_color(SemanticColor::SelectionBackground);
    let side_pad = usize::from(composer_side_padding(region.width));
    let pad = composer_side_pad_str(region.width);
    let total_width = usize::from(region.width);

    if search.matches().is_empty() {
        let style = surface_bg.map_or_else(
            || semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::DIM),
            |bg| {
                semantic_style(state, SemanticColor::Muted)
                    .add_modifier(Modifier::DIM)
                    .bg(bg)
            },
        );
        let text = truncate_columns(
            &format!("{pad}  No matching history entries"),
            total_width.saturating_sub(side_pad),
        );
        let trailing =
            " ".repeat(total_width.saturating_sub(UnicodeWidthStr::width(text.as_str())));
        return vec![Line::from(vec![
            Span::styled(text, style),
            Span::styled(trailing, style),
        ])];
    }

    let entries = state.history_search_entries();
    let max_rows = usize::from(region.height).max(1);
    let (start, end) = search.visible_window(max_rows);
    let query_lower = search.query().to_lowercase();

    (start..end)
        .map(|match_pos| {
            let selected = match_pos == search.selected_pos();
            let row_bg = if selected { selected_bg } else { surface_bg };
            let with_bg = |style: Style| row_bg.map_or(style, |bg| style.bg(bg));
            let marker_style = with_bg(if selected {
                semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD)
            } else {
                semantic_style(state, SemanticColor::Muted)
            });
            let text_style = with_bg(if selected {
                semantic_style(state, SemanticColor::Assistant).add_modifier(Modifier::BOLD)
            } else {
                semantic_style(state, SemanticColor::TextSecondary)
            });
            let highlight_style =
                with_bg(semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD));

            let marker = if selected {
                COMPOSER_SELECTED_MARKER
            } else {
                "  "
            };
            let prefix = format!("{pad}{marker}");
            let content_width =
                total_width.saturating_sub(UnicodeWidthStr::width(prefix.as_str()) + side_pad);
            let raw = entries
                .get(search.matches()[match_pos])
                .map(String::as_str)
                .unwrap_or("");
            let collapsed = raw.replace('\n', " ↵ ");
            let shown = truncate_columns(&collapsed, content_width);
            let used =
                UnicodeWidthStr::width(prefix.as_str()) + UnicodeWidthStr::width(shown.as_str());
            let trailing = " ".repeat(total_width.saturating_sub(used));

            let mut spans = vec![Span::styled(prefix, marker_style)];
            push_highlighted_query_spans(
                &mut spans,
                &shown,
                &query_lower,
                text_style,
                highlight_style,
            );
            spans.push(Span::styled(trailing, text_style));
            Line::from(spans)
        })
        .collect()
}

fn push_highlighted_query_spans(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    query_lower: &str,
    normal_style: Style,
    highlight_style: Style,
) {
    if query_lower.is_empty() {
        spans.push(Span::styled(text.to_owned(), normal_style));
        return;
    }
    let lowered = text.to_lowercase();
    // Guard against Unicode case-folding length changes so byte slices stay valid.
    if lowered.len() != text.len() {
        spans.push(Span::styled(text.to_owned(), normal_style));
        return;
    }
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(offset) = lowered[cursor..].find(query_lower) else {
            spans.push(Span::styled(text[cursor..].to_owned(), normal_style));
            break;
        };
        let start = cursor + offset;
        let end = start + query_lower.len();
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            spans.push(Span::styled(text[cursor..].to_owned(), normal_style));
            break;
        }
        if start > cursor {
            spans.push(Span::styled(text[cursor..start].to_owned(), normal_style));
        }
        spans.push(Span::styled(text[start..end].to_owned(), highlight_style));
        cursor = end;
    }
}
