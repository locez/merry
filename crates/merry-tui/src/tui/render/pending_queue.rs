//! Interactive pending-send dock rendered directly above the composer.
//!
//! Hidden completely (`height == 0`) when there are no pending items. Supports
//! keyboard navigation (`Alt+Up`, `Up`/`Down` across all items past
//! [`MAX_PENDING_VISIBLE_ITEMS`]), main-composer editing (`Enter`/`e`/click),
//! removal (`x`/`Backspace`/`Delete`/`[×]`), and `[Send]` when paused.

use crate::tui::{
    keymap::KeyAction,
    render::composer::{composer_side_pad_str, composer_side_padding},
    state::{MAX_PENDING_VISIBLE_ITEMS, StagedUserShell, TuiState},
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor,
    user_shell::UserShellId,
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use std::borrow::Cow;
use unicode_width::UnicodeWidthStr;

const SEND_CHIP_TEXT: &str = "[Send]";
const CLEAR_SHELL_CHIP_TEXT: &str = "[Clear shell]";
const EDIT_CHIP_TEXT: &str = "[edit]";
const VIEW_CHIP_TEXT: &str = "[view]";
const SAVE_CHIP_TEXT: &str = "[Save]";
const REMOVE_CHIP_TEXT: &str = "[×]";
const DOCK_SELECTED_MARKER: &str = "▸ ";

/// Clickable controls inside the pending-send dock strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingQueuePointer {
    Edit(u64),
    Remove(u64),
    SaveEdit,
    SendAll,
    InspectShell(UserShellId),
    UnstageShell(UserShellId),
    ClearShells,
}

/// Unified row model for the pending-send dock, keeping layout, scrolling, and
/// pointer hit-testing independent of specific item kinds.
enum PendingDockRow<'a> {
    Shell(&'a StagedUserShell),
    Message {
        id: u64,
        ordinal: usize,
        text: &'a str,
        is_editing: bool,
    },
}

impl PendingDockRow<'_> {
    fn is_editing(&self) -> bool {
        matches!(
            self,
            Self::Message {
                is_editing: true,
                ..
            }
        )
    }
}

fn collect_dock_rows(state: &TuiState) -> Vec<PendingDockRow<'_>> {
    let editing_id = state.editing_pending_id();
    let mut rows = Vec::with_capacity(state.pending_dock_len());
    for shell in state.staged_user_shells() {
        rows.push(PendingDockRow::Shell(shell));
    }
    for (index, item) in state.queue_preview().items.iter().enumerate() {
        rows.push(PendingDockRow::Message {
            id: item.id,
            ordinal: index + 1,
            text: item.text.as_str(),
            is_editing: editing_id == Some(item.id),
        });
    }
    rows
}

/// Desired row height for the pending-send dock (`0` when empty).
pub(crate) fn desired_pending_queue_height(state: &TuiState) -> u16 {
    let count = state.pending_dock_len();
    if count == 0 {
        return 0;
    }
    let visible = count.min(MAX_PENDING_VISIBLE_ITEMS);
    let overflow = usize::from(count > MAX_PENDING_VISIBLE_ITEMS);
    u16::try_from(1 + visible + overflow).unwrap_or(6)
}

/// Renders the pending-send dock above the composer.
pub(crate) fn render_pending_queue(frame: &mut Frame<'_>, state: &TuiState, region: Rect) {
    let rows = collect_dock_rows(state);
    if region.width == 0 || region.height == 0 || rows.is_empty() {
        return;
    }

    let surface_bg = state.theme().bg_color(SemanticColor::SurfaceSubtle);
    let surface_style = surface_bg.map_or_else(Style::default, |bg| Style::default().bg(bg));
    frame.render_widget(Block::default().style(surface_style), region);

    render_header_row(
        frame,
        state,
        &rows,
        Rect::new(region.x, region.y, region.width, 1),
        surface_style,
    );

    let (start, end) = visible_dock_slice(state, &rows, region.height);
    let focus = state.pending_dock_focus();
    let show_marker_column = state.is_pending_dock_focused() || state.is_editing_pending();

    for (offset, item) in rows[start..end].iter().enumerate() {
        let row_y = region.y.saturating_add(1 + offset as u16);
        if row_y >= region.bottom() {
            break;
        }
        let item_index = start + offset;
        let is_selected = state.is_pending_dock_focused() && item_index == focus.selected;
        render_item_row(
            frame,
            state,
            Rect::new(region.x, row_y, region.width, 1),
            item,
            is_selected,
            show_marker_column,
            surface_style,
        );
    }

    let above = start;
    let below = rows.len().saturating_sub(end);
    if above > 0 || below > 0 {
        let rendered_rows = end.saturating_sub(start);
        let overflow_y = region.y.saturating_add(1 + rendered_rows as u16);
        if overflow_y < region.bottom() {
            let pad = composer_side_pad_str(region.width);
            let text = match (above, below) {
                (a, b) if a > 0 && b > 0 => format!("{pad}↑ {a} above · ↓ +{b} more"),
                (a, _) if a > 0 => format!("{pad}↑ {a} above"),
                (_, b) => format!("{pad}↓ +{b} more pending"),
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate_columns(&text, usize::from(region.width)),
                    semantic_style(state, SemanticColor::Muted)
                        .add_modifier(Modifier::DIM)
                        .patch(surface_style),
                )))
                .style(surface_style),
                Rect::new(region.x, overflow_y, region.width, 1),
            );
        }
    }
}

/// Maps a mouse click inside `region` to the corresponding pending-dock action.
pub(crate) fn pending_queue_pointer_at(
    state: &TuiState,
    region: Rect,
    position: Position,
) -> Option<PendingQueuePointer> {
    let rows = collect_dock_rows(state);
    if !region.contains(position) || rows.is_empty() {
        return None;
    }

    if position.y == region.y {
        let (clear_shell_rect, send_rect) = header_chip_rects(state, region);
        if let Some(rect) = send_rect
            && rect.contains(position)
        {
            return Some(PendingQueuePointer::SendAll);
        }
        if let Some(rect) = clear_shell_rect
            && rect.contains(position)
        {
            return Some(PendingQueuePointer::ClearShells);
        }
        return None;
    }

    let row_offset = usize::from(position.y.saturating_sub(region.y.saturating_add(1)));
    let (start, end) = visible_dock_slice(state, &rows, region.height);
    if row_offset >= end.saturating_sub(start) {
        return None;
    }
    let item = rows.get(start + row_offset)?;

    let row_rect = Rect::new(region.x, position.y, region.width, 1);
    let (primary_chip, remove_chip) = row_action_rects(row_rect);

    match item {
        PendingDockRow::Shell(shell) => {
            if let Some(remove) = remove_chip
                && remove.contains(position)
            {
                return Some(PendingQueuePointer::UnstageShell(shell.id));
            }
            Some(PendingQueuePointer::InspectShell(shell.id))
        }
        PendingDockRow::Message { id, is_editing, .. } => {
            if let Some(remove) = remove_chip
                && remove.contains(position)
            {
                return Some(PendingQueuePointer::Remove(*id));
            }
            if *is_editing {
                if let Some(save) = primary_chip
                    && save.contains(position)
                {
                    return Some(PendingQueuePointer::SaveEdit);
                }
                return None;
            }
            Some(PendingQueuePointer::Edit(*id))
        }
    }
}

fn render_header_row(
    frame: &mut Frame<'_>,
    state: &TuiState,
    rows: &[PendingDockRow<'_>],
    row: Rect,
    surface_style: Style,
) {
    let queue = state.queue_preview();
    let msg_count = queue.items.len();
    let shell_count = state.staged_user_shells().len();
    let pad = composer_side_pad_str(row.width);
    let editing_position = rows.iter().find_map(|item| match item {
        PendingDockRow::Message {
            ordinal,
            is_editing: true,
            ..
        } => Some(*ordinal),
        _ => None,
    });

    let title = match (msg_count, shell_count) {
        (m, 0) => format!("{pad}Pending ({m})"),
        (0, s) => {
            let noun = if s == 1 {
                "shell output"
            } else {
                "shell outputs"
            };
            format!("{pad}Pending · {s} {noun}")
        }
        (m, s) => {
            let msg_noun = if m == 1 { "message" } else { "messages" };
            let shell_noun = if s == 1 {
                "shell output"
            } else {
                "shell outputs"
            };
            format!("{pad}Pending · {m} {msg_noun} · {s} {shell_noun}")
        }
    };
    let title_style = semantic_style(state, SemanticColor::Focus)
        .add_modifier(Modifier::BOLD)
        .patch(surface_style);

    let (status_text, status_color): (Cow<'static, str>, SemanticColor) =
        if let Some(pos) = editing_position {
            (
                Cow::Owned(format!(" · editing #{pos} (paused)")),
                SemanticColor::Warning,
            )
        } else if state.is_pending_dock_focused() {
            if queue.paused && msg_count > 0 {
                (
                    Cow::Borrowed(" · paused · ↑↓ nav · Enter open/edit · x del · s send · Esc"),
                    SemanticColor::Warning,
                )
            } else {
                (
                    Cow::Borrowed(" · ↑↓ nav · Enter open/edit · x del · Esc"),
                    SemanticColor::Focus,
                )
            }
        } else if queue.paused && msg_count > 0 {
            (Cow::Borrowed(" · paused"), SemanticColor::Warning)
        } else if msg_count == 0 {
            (
                Cow::Borrowed(" · sent with next message"),
                SemanticColor::Muted,
            )
        } else {
            (
                Cow::Borrowed(" · sends together when ready"),
                SemanticColor::Muted,
            )
        };
    let status_style = semantic_style(state, status_color).patch(surface_style);

    let right_pad = usize::from(composer_side_padding(row.width));
    let (clear_shell_rect, send_rect) = header_chip_rects(state, row);
    let has_chips = clear_shell_rect.is_some() || send_rect.is_some();

    let right_hint: Option<Cow<'static, str>> = if has_chips {
        None
    } else if editing_position.is_some() {
        Some(Cow::Borrowed("Enter save · Esc cancel"))
    } else if state.is_pending_dock_focused() {
        None
    } else {
        Some(
            state
                .keymap()
                .binding_label_for(KeyAction::FocusPendingDock)
                .map_or(Cow::Borrowed("click to edit"), |key| {
                    Cow::Owned(format!("{key} / click to edit"))
                }),
        )
    };

    let leftmost_chip_x = clear_shell_rect
        .map(|r| r.x)
        .into_iter()
        .chain(send_rect.map(|r| r.x))
        .min();
    let total_width = usize::from(row.width);
    let right_reserved = if let Some(chip_x) = leftmost_chip_x {
        total_width
            .saturating_sub(usize::from(chip_x.saturating_sub(row.x)))
            .saturating_add(1)
    } else if let Some(hint) = right_hint.as_deref() {
        UnicodeWidthStr::width(hint)
            .saturating_add(right_pad)
            .saturating_add(1)
    } else {
        right_pad
    };

    let left_limit = total_width.saturating_sub(right_reserved);
    let title_w = UnicodeWidthStr::width(title.as_str());
    let mut spans = Vec::new();
    let mut used = 0usize;

    let shown_title = truncate_columns(&title, total_width);
    used += UnicodeWidthStr::width(shown_title.as_str());
    spans.push(Span::styled(shown_title, title_style));

    if left_limit > title_w {
        let shown_status = truncate_columns(&status_text, left_limit.saturating_sub(used));
        used += UnicodeWidthStr::width(shown_status.as_str());
        spans.push(Span::styled(shown_status, status_style));
    }

    if has_chips {
        let mut paint_chip = |rect: Rect, text: &'static str, color: SemanticColor| {
            let offset = usize::from(rect.x.saturating_sub(row.x));
            if offset > used {
                spans.push(Span::styled(" ".repeat(offset - used), surface_style));
                used = offset;
            }
            let mut chip_style = semantic_style(state, color)
                .add_modifier(Modifier::BOLD)
                .patch(surface_style);
            if let Some(bg) = state.theme().bg_color(SemanticColor::ChipBackground) {
                chip_style = chip_style.bg(bg);
            }
            spans.push(Span::styled(text, chip_style));
            used = used.saturating_add(UnicodeWidthStr::width(text));
        };
        if let Some(rect) = clear_shell_rect {
            paint_chip(rect, CLEAR_SHELL_CHIP_TEXT, SemanticColor::Warning);
        }
        if let Some(rect) = send_rect {
            paint_chip(rect, SEND_CHIP_TEXT, SemanticColor::Focus);
        }
    } else if let Some(hint) = right_hint.as_deref() {
        let hint_w = UnicodeWidthStr::width(hint);
        if total_width >= used + 1 + hint_w + right_pad {
            let gap = total_width - used - hint_w - right_pad;
            spans.push(Span::styled(" ".repeat(gap), surface_style));
            spans.push(Span::styled(
                hint.to_owned(),
                semantic_style(state, SemanticColor::Muted)
                    .add_modifier(Modifier::DIM)
                    .patch(surface_style),
            ));
        }
    }

    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface_style), row);
}

fn render_item_row(
    frame: &mut Frame<'_>,
    state: &TuiState,
    row: Rect,
    item: &PendingDockRow<'_>,
    is_selected: bool,
    show_marker_column: bool,
    surface_style: Style,
) {
    let highlighted = item.is_editing() || is_selected;
    let pad = composer_side_pad_str(row.width);
    let (primary_chip, remove_chip) = row_action_rects(row);
    let right_edge = primary_chip
        .or(remove_chip)
        .map_or(row.right(), |rect| rect.x.saturating_sub(1));

    let row_bg = if highlighted {
        state
            .theme()
            .bg_color(SemanticColor::SelectionBackground)
            .or_else(|| state.theme().bg_color(SemanticColor::SurfaceSubtle))
    } else {
        state.theme().bg_color(SemanticColor::SurfaceSubtle)
    };
    let row_style = row_bg.map_or(surface_style, |bg| Style::default().bg(bg));

    let marker = if highlighted {
        DOCK_SELECTED_MARKER
    } else if show_marker_column {
        "  "
    } else {
        ""
    };

    let (prefix, prefix_color, body, primary_label, primary_color, primary_bold) = match item {
        PendingDockRow::Shell(shell) => {
            let cmd = shell.command.replace('\n', " ↵ ");
            let line_noun = if shell.line_count == 1 {
                "line"
            } else {
                "lines"
            };
            (
                format!("{pad}{marker}! "),
                SemanticColor::Warning,
                format!(
                    "{cmd} ({} · {} {line_noun})",
                    shell.status_label, shell.line_count
                ),
                VIEW_CHIP_TEXT,
                SemanticColor::Focus,
                false,
            )
        }
        PendingDockRow::Message {
            ordinal,
            text,
            is_editing,
            ..
        } => {
            let collapsed = text.replace('\n', " ↵ ");
            let body = if *is_editing {
                format!("{collapsed} (editing)")
            } else {
                collapsed
            };
            (
                format!("{pad}{marker}{ordinal}. "),
                if highlighted {
                    SemanticColor::Focus
                } else {
                    SemanticColor::Muted
                },
                body,
                if *is_editing {
                    SAVE_CHIP_TEXT
                } else {
                    EDIT_CHIP_TEXT
                },
                if *is_editing {
                    SemanticColor::Focus
                } else {
                    SemanticColor::Muted
                },
                *is_editing,
            )
        }
    };
    let prefix_w = UnicodeWidthStr::width(prefix.as_str());
    let content_x = row
        .x
        .saturating_add(u16::try_from(prefix_w).unwrap_or(row.width));
    let content_width = usize::from(right_edge.saturating_sub(content_x));

    let prefix_style = semantic_style(state, prefix_color)
        .add_modifier(Modifier::BOLD)
        .patch(row_style);
    let shown_text = truncate_columns(&body, content_width);
    let mut text_style = semantic_style(
        state,
        if highlighted {
            SemanticColor::Assistant
        } else {
            SemanticColor::TextSecondary
        },
    )
    .patch(row_style);
    if highlighted {
        text_style = text_style.add_modifier(Modifier::BOLD);
    }

    let line = Line::from(vec![
        Span::styled(prefix, prefix_style),
        Span::styled(shown_text, text_style),
    ]);
    frame.render_widget(Paragraph::new(line).style(row_style), row);
    if let Some(rect) = primary_chip {
        let mut style = semantic_style(state, primary_color).patch(row_style);
        if primary_bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        frame.render_widget(Paragraph::new(Span::styled(primary_label, style)), rect);
    }
    if let Some(rect) = remove_chip {
        let style = semantic_style(state, SemanticColor::Muted).patch(row_style);
        frame.render_widget(Paragraph::new(Span::styled(REMOVE_CHIP_TEXT, style)), rect);
    }
}

fn header_chip_rects(state: &TuiState, region: Rect) -> (Option<Rect>, Option<Rect>) {
    if state.is_editing_pending() {
        return (None, None);
    }
    let right_pad = composer_side_padding(region.width);
    let mut cursor_right = region.right().saturating_sub(right_pad);
    let min_left_title = region.x.saturating_add(14);

    let send_rect = if state.queue_preview().paused && state.has_queue_preview_items() {
        let chip_w = u16::try_from(UnicodeWidthStr::width(SEND_CHIP_TEXT)).unwrap_or(6);
        if cursor_right >= min_left_title.saturating_add(chip_w) {
            let x = cursor_right.saturating_sub(chip_w);
            cursor_right = x.saturating_sub(2);
            Some(Rect::new(x, region.y, chip_w, 1))
        } else {
            None
        }
    } else {
        None
    };

    let clear_shell_rect = if state.has_staged_user_shells() {
        let chip_w = u16::try_from(UnicodeWidthStr::width(CLEAR_SHELL_CHIP_TEXT)).unwrap_or(13);
        if cursor_right >= min_left_title.saturating_add(chip_w) {
            let x = cursor_right.saturating_sub(chip_w);
            Some(Rect::new(x, region.y, chip_w, 1))
        } else {
            None
        }
    } else {
        None
    };

    (clear_shell_rect, send_rect)
}

fn row_action_rects(row: Rect) -> (Option<Rect>, Option<Rect>) {
    let right_pad = composer_side_padding(row.width);
    let remove_w = u16::try_from(UnicodeWidthStr::width(REMOVE_CHIP_TEXT)).unwrap_or(3);
    let primary_w = u16::try_from(UnicodeWidthStr::width(EDIT_CHIP_TEXT)).unwrap_or(6);
    if row.width < primary_w + 1 + remove_w + right_pad + 12 {
        return (None, None);
    }
    let remove_x = row
        .right()
        .saturating_sub(right_pad)
        .saturating_sub(remove_w);
    let primary_x = remove_x.saturating_sub(1).saturating_sub(primary_w);
    (
        Some(Rect::new(primary_x, row.y, primary_w, 1)),
        Some(Rect::new(remove_x, row.y, remove_w, 1)),
    )
}

fn visible_item_count(total: usize, region_height: u16) -> usize {
    let available_rows = usize::from(region_height.saturating_sub(1));
    let max_item_rows = available_rows.min(MAX_PENDING_VISIBLE_ITEMS);
    let has_dedicated_overflow_row = total > max_item_rows && available_rows > max_item_rows;
    if total > max_item_rows && !has_dedicated_overflow_row && max_item_rows > 1 {
        max_item_rows - 1
    } else {
        total.min(max_item_rows)
    }
}

/// Computes the inclusive-start, exclusive-end slice `[start, end)` of dock
/// rows to display, keeping any focused or edited row visible even at height 2.
fn visible_dock_slice(
    state: &TuiState,
    rows: &[PendingDockRow<'_>],
    region_height: u16,
) -> (usize, usize) {
    let total = rows.len();
    let shown = visible_item_count(total, region_height).min(total);
    if shown == 0 {
        return (0, 0);
    }
    let focus = state.pending_dock_focus();
    let editing_index = rows.iter().position(PendingDockRow::is_editing);
    let mut start = focus.scroll_offset.min(total.saturating_sub(shown));
    let anchor = editing_index.or_else(|| focus.focused.then_some(focus.selected));
    if let Some(anchor) = anchor.map(|index| index.min(total - 1)) {
        if anchor < start {
            start = anchor;
        } else if anchor >= start + shown {
            start = anchor + 1 - shown;
        }
    }
    (start, start + shown)
}
