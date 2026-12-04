//! Left-pane time-grouped session list layout, card rendering, and hit placement.

use super::style::{Palette, render_scrollbar, truncate_display};
use crate::tui::session_picker::{
    model::{SessionPickerScope, session_display_title},
    state::{ListDisplayRow, SessionPickerOverlay, VisibleSession},
    time::relative_time_label,
};
use merry::events::SessionId;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use std::path::Path;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone)]
pub(super) struct VisibleCardPlacement<'a> {
    pub(super) row: ListDisplayRow<'a>,
    pub(super) y_offset: u16,
    pub(super) height: u16,
}

#[derive(Debug, Clone)]
pub(super) struct VisibleCardsWindow<'a> {
    pub(super) placements: Vec<VisibleCardPlacement<'a>>,
    pub(super) scroll_y: u16,
    pub(super) total_height: u16,
}

/// Computes non-overlapping, row-boundary-aligned placements for the visible
/// slice of `rows`, keeping the selected session (and its preceding bucket
/// header when it fits) within `list_height`.
pub(super) fn compute_visible_cards<'a>(
    rows: Vec<ListDisplayRow<'a>>,
    selected_id: Option<&SessionId>,
    list_height: u16,
) -> VisibleCardsWindow<'a> {
    if list_height == 0 || rows.is_empty() {
        return VisibleCardsWindow {
            placements: Vec::new(),
            scroll_y: 0,
            total_height: 0,
        };
    }
    let heights: Vec<u16> = rows
        .iter()
        .map(|row| match row {
            ListDisplayRow::BucketHeader(_) => 1,
            ListDisplayRow::Session(_) => 2,
        })
        .collect();
    let mut offsets = Vec::with_capacity(rows.len());
    let mut total_y: u16 = 0;
    for &h in &heights {
        offsets.push(total_y);
        total_y = total_y.saturating_add(h);
    }

    let selected_index = selected_id.and_then(|selected| {
        rows.iter().position(|row| {
            matches!(
                row,
                ListDisplayRow::Session(item) if &item.entry.metadata.session_id == selected
            )
        })
    });

    let start_index = if let Some(idx) = selected_index {
        let item_bottom = offsets[idx].saturating_add(heights[idx]);
        if item_bottom <= list_height {
            0
        } else {
            let min_scroll = item_bottom.saturating_sub(list_height);
            offsets
                .iter()
                .take(idx + 1)
                .position(|&offset| offset >= min_scroll)
                .unwrap_or(idx)
        }
    } else {
        0
    };
    let scroll_y = offsets[start_index];

    let mut placements = Vec::new();
    for ((row, offset), height) in rows.into_iter().zip(offsets).zip(heights).skip(start_index) {
        let rel_y = offset.saturating_sub(scroll_y);
        if rel_y >= list_height {
            break;
        }
        let visible_h = height.min(list_height.saturating_sub(rel_y));
        placements.push(VisibleCardPlacement {
            row,
            y_offset: rel_y,
            height: visible_h,
        });
    }
    VisibleCardsWindow {
        placements,
        scroll_y,
        total_height: total_y,
    }
}

pub(super) fn render_list_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    picker: &SessionPickerOverlay,
    palette: Palette,
    now_unix_ms: u128,
) {
    if area.is_empty() {
        return;
    }
    let surface = palette.surface_style();
    let rows = picker.display_rows(now_unix_ms);
    if rows.is_empty() {
        let mut lines = vec![Line::from("")];
        if !picker.query().trim().is_empty() {
            lines.push(Line::from(Span::styled(
                format!("No sessions match \"{}\".", picker.query().trim()),
                Style::default().fg(palette.text).patch(surface),
            )));
            lines.push(Line::from(Span::styled(
                "Press Esc to clear search.",
                Style::default().fg(palette.muted).patch(surface),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "No saved sessions in this directory.",
                Style::default().fg(palette.text).patch(surface),
            )));
            lines.push(Line::from(Span::styled(
                "Press Enter or Alt+N to start a new session.",
                Style::default().fg(palette.muted).patch(surface),
            )));
            if picker.has_other_workspace_sessions() {
                lines.push(Line::from(Span::styled(
                    "Press Tab to view sessions from all directories.",
                    Style::default().fg(palette.accent).patch(surface),
                )));
            }
        }
        frame.render_widget(
            Paragraph::new(lines)
                .style(surface)
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }

    let window = compute_visible_cards(rows, picker.selected_session_id(), area.height);
    let has_scrollbar = window.total_height > area.height && area.width >= 16;
    let content_width = if has_scrollbar {
        area.width.saturating_sub(2)
    } else {
        area.width
    };
    let show_dir_tag = picker.scope() == SessionPickerScope::AllWorkspaces;
    let width = usize::from(content_width);

    for placement in window.placements {
        let row_rect = Rect::new(
            area.x,
            area.y.saturating_add(placement.y_offset),
            content_width,
            placement.height,
        );
        match placement.row {
            ListDisplayRow::BucketHeader(bucket) => {
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        bucket.heading(),
                        Style::default()
                            .fg(palette.muted)
                            .add_modifier(Modifier::BOLD)
                            .patch(surface),
                    )))
                    .style(surface),
                    row_rect,
                );
            }
            ListDisplayRow::Session(item) => {
                let selected = picker
                    .selected_session_id()
                    .is_some_and(|id| id == &item.entry.metadata.session_id);
                let lines = render_session_card_lines(
                    &item,
                    selected,
                    show_dir_tag,
                    width,
                    now_unix_ms,
                    palette,
                );
                let card_bg = if selected {
                    Style::default().bg(palette.selection_bg)
                } else {
                    surface
                };
                frame.render_widget(Paragraph::new(lines).style(card_bg), row_rect);
            }
        }
    }

    if has_scrollbar {
        let bar_rect = Rect::new(area.right().saturating_sub(1), area.y, 1, area.height);
        render_scrollbar(
            frame,
            bar_rect,
            usize::from(window.scroll_y),
            usize::from(area.height),
            usize::from(window.total_height),
            palette,
        );
    }
}

fn render_session_card_lines(
    item: &VisibleSession<'_>,
    selected: bool,
    show_dir_tag: bool,
    width: usize,
    now_unix_ms: u128,
    palette: Palette,
) -> Vec<Line<'static>> {
    let bg = if selected {
        Style::default().bg(palette.selection_bg)
    } else {
        palette.surface_style()
    };
    let indicator = if selected { "▌ " } else { "  " };
    let indicator_style = Style::default()
        .fg(if selected {
            palette.focus
        } else {
            palette.muted
        })
        .add_modifier(Modifier::BOLD)
        .patch(bg);

    let time_label = relative_time_label(item.entry.metadata.last_active_at_unix_ms, now_unix_ms);
    let time_w = UnicodeWidthStr::width(time_label.as_str());
    let title_budget = width.saturating_sub(2 + time_w + 2).max(6);
    let title = session_display_title(&item.entry.metadata);
    let title_spans = highlighted_title_spans(
        title,
        &item.title_positions,
        title_budget,
        selected,
        palette,
        bg,
    );
    let title_used: usize = title_spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let pad = width.saturating_sub(2 + title_used + time_w).max(1);

    let mut line1 = Vec::with_capacity(title_spans.len() + 3);
    line1.push(Span::styled(indicator, indicator_style));
    line1.extend(title_spans);
    line1.push(Span::styled(" ".repeat(pad), bg));
    line1.push(Span::styled(
        time_label,
        Style::default().fg(palette.muted).patch(bg),
    ));

    let mut line2 = vec![Span::styled("  ", bg)];
    let mut has_meta_token = false;
    if let Some(model) = item
        .entry
        .metadata
        .model
        .as_deref()
        .filter(|m| !m.is_empty())
    {
        let effort = item
            .entry
            .metadata
            .reasoning_effort
            .as_deref()
            .filter(|e| !e.is_empty());
        let model_label = match effort {
            Some(effort) => format!("{model} · {effort}"),
            None => model.to_owned(),
        };
        line2.push(Span::styled(
            truncate_display(&model_label, width.saturating_sub(14).max(8)),
            Style::default().fg(palette.accent).patch(bg),
        ));
        has_meta_token = true;
    }
    if item.entry.metadata.headless {
        if has_meta_token {
            line2.push(Span::styled(
                " · ",
                Style::default().fg(palette.muted).patch(bg),
            ));
        }
        line2.push(Span::styled(
            "CLI",
            Style::default().fg(palette.muted).patch(bg),
        ));
        has_meta_token = true;
    }
    if item.is_current {
        if has_meta_token {
            line2.push(Span::styled(
                " · ",
                Style::default().fg(palette.muted).patch(bg),
            ));
        }
        line2.push(Span::styled(
            "current",
            Style::default()
                .fg(palette.status)
                .add_modifier(Modifier::BOLD)
                .patch(bg),
        ));
        has_meta_token = true;
    } else if item.entry.in_use {
        if has_meta_token {
            line2.push(Span::styled(
                " · ",
                Style::default().fg(palette.muted).patch(bg),
            ));
        }
        line2.push(Span::styled(
            "in use",
            Style::default()
                .fg(palette.warning)
                .add_modifier(Modifier::BOLD)
                .patch(bg),
        ));
        has_meta_token = true;
    }
    if item.matched_in_messages {
        if has_meta_token {
            line2.push(Span::styled(
                " · ",
                Style::default().fg(palette.muted).patch(bg),
            ));
        }
        line2.push(Span::styled(
            "in messages",
            Style::default().fg(palette.focus).patch(bg),
        ));
    } else if show_dir_tag
        && let Some(dir_name) = workspace_basename(&item.entry.metadata.workspace_root)
    {
        if has_meta_token {
            line2.push(Span::styled(
                " · ",
                Style::default().fg(palette.muted).patch(bg),
            ));
        }
        line2.push(Span::styled(
            truncate_display(&dir_name, 16),
            Style::default().fg(palette.muted).patch(bg),
        ));
    }

    vec![Line::from(line1), Line::from(line2)]
}

/// Renders `title` with fuzzy match highlights bounded strictly within `max_width`
/// display columns (including wide CJK characters) in O(n) time.
pub(super) fn highlighted_title_spans(
    title: &str,
    positions: &[usize],
    max_width: usize,
    selected: bool,
    palette: Palette,
    bg: Style,
) -> Vec<Span<'static>> {
    let base = Style::default()
        .fg(if selected {
            palette.heading
        } else {
            palette.text
        })
        .add_modifier(if selected {
            Modifier::BOLD
        } else {
            Modifier::empty()
        })
        .patch(bg);
    let highlight = Style::default()
        .fg(palette.focus)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        .patch(bg);

    if positions.is_empty() {
        return vec![Span::styled(truncate_display(title, max_width), base)];
    }
    if max_width == 0 {
        return Vec::new();
    }

    let fits = UnicodeWidthStr::width(title) <= max_width;
    let limit = if fits {
        max_width
    } else {
        max_width.saturating_sub(1)
    };
    let mut spans = Vec::new();
    let mut current = String::new();
    let mut current_hl = false;
    let mut used = 0usize;
    let mut truncated = false;
    for (char_idx, ch) in title.chars().enumerate() {
        let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_w > limit {
            truncated = !fits;
            break;
        }
        let is_hl = positions.contains(&char_idx);
        if !current.is_empty() && is_hl != current_hl {
            spans.push(Span::styled(
                std::mem::take(&mut current),
                if current_hl { highlight } else { base },
            ));
        }
        current_hl = is_hl;
        current.push(ch);
        used += ch_w;
    }
    if !current.is_empty() {
        spans.push(Span::styled(
            current,
            if current_hl { highlight } else { base },
        ));
    }
    if truncated {
        spans.push(Span::styled("…", base));
    }
    spans
}

fn workspace_basename(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
}
