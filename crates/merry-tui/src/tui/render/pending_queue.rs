//! Interactive unified pending-send dock rendered directly above the composer.

use crate::tui::{
    keymap::KeyAction,
    render::composer::{composer_side_pad_str, composer_side_padding},
    state::{MAX_PENDING_VISIBLE_ITEMS, TuiState},
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor as C,
    user_shell::{LocalShellCapture, UserShellId},
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use unicode_width::UnicodeWidthStr;

const SEND_CHIP: &str = "[Send]";
const CLEAR_SHELL_CHIP: &str = "[Clear shell]";
const REMOVE_CHIP: &str = "[×]";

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

enum DockRow<'a> {
    Shell(&'a LocalShellCapture),
    Msg(u64, usize, &'a str, bool),
}

fn collect_rows(state: &TuiState) -> Vec<DockRow<'_>> {
    let edit = state.editing_pending_id();
    let shells = state.staged_user_shells().iter().map(|c| DockRow::Shell(c));
    let items = &state.queue_preview().items;
    let msgs = items
        .iter()
        .enumerate()
        .map(|(i, m)| DockRow::Msg(m.id, i + 1, m.text.as_str(), edit == Some(m.id)));
    shells.chain(msgs).collect()
}

/// Desired row height for the pending-send dock (`0` when empty).
pub(crate) fn desired_pending_queue_height(state: &TuiState) -> u16 {
    let n = state.pending_dock_len();
    if n == 0 {
        return 0;
    }
    let vis = n.min(MAX_PENDING_VISIBLE_ITEMS);
    u16::try_from(1 + vis + usize::from(n > MAX_PENDING_VISIBLE_ITEMS)).unwrap_or(6)
}

/// Renders the pending-send dock above the composer.
pub(crate) fn render_pending_queue(frame: &mut Frame<'_>, state: &TuiState, region: Rect) {
    let rows = collect_rows(state);
    if region.width == 0 || region.height == 0 || rows.is_empty() {
        return;
    }
    let bg = state.theme().bg_color(C::SurfaceSubtle);
    let surface = bg.map_or_else(Style::default, |b| Style::default().bg(b));
    frame.render_widget(Block::default().style(surface), region);
    let hdr = Rect::new(region.x, region.y, region.width, 1);
    render_header_row(frame, state, &rows, hdr, surface);

    let (start, end) = visible_dock_slice(state, &rows, region.height);
    let focused = state.is_pending_dock_focused();
    let sel = state.pending_dock_focus().selected;
    let marker = focused || state.is_editing_pending();
    for (off, item) in rows[start..end].iter().enumerate() {
        let y = region.y + 1 + off as u16;
        if y >= region.bottom() {
            break;
        }
        let r = Rect::new(region.x, y, region.width, 1);
        render_item_row(
            frame,
            state,
            r,
            item,
            focused && start + off == sel,
            marker,
            surface,
        );
    }

    let (above, below) = (start, rows.len().saturating_sub(end));
    let over_y = region.y + 1 + end.saturating_sub(start) as u16;
    if (above > 0 || below > 0) && over_y < region.bottom() {
        let pad = composer_side_pad_str(region.width);
        let text = match (above, below) {
            (a, b) if a > 0 && b > 0 => format!("{pad}↑ {a} above · ↓ +{b} more"),
            (a, _) if a > 0 => format!("{pad}↑ {a} above"),
            (_, b) => format!("{pad}↓ +{b} more pending"),
        };
        let st = semantic_style(state, C::Muted)
            .add_modifier(Modifier::DIM)
            .patch(surface);
        let line = Line::styled(truncate_columns(&text, usize::from(region.width)), st);
        frame.render_widget(
            Paragraph::new(line).style(surface),
            Rect::new(region.x, over_y, region.width, 1),
        );
    }
}

/// Maps a mouse click inside `region` to the corresponding pending-dock action.
pub(crate) fn pending_queue_pointer_at(
    state: &TuiState,
    region: Rect,
    pos: Position,
) -> Option<PendingQueuePointer> {
    use PendingQueuePointer as P;
    let rows = collect_rows(state);
    if !region.contains(pos) || rows.is_empty() {
        return None;
    }
    if pos.y == region.y {
        let (clear, send) = header_chip_rects(state, region);
        if send.is_some_and(|r| r.contains(pos)) {
            return Some(P::SendAll);
        }
        return clear.filter(|r| r.contains(pos)).map(|_| P::ClearShells);
    }
    let off = usize::from(pos.y - region.y - 1);
    let (start, end) = visible_dock_slice(state, &rows, region.height);
    let item = (off < end - start)
        .then(|| rows.get(start + off))
        .flatten()?;
    let (primary, rem) = row_action_rects(Rect::new(region.x, pos.y, region.width, 1));
    let hit_rem = rem.is_some_and(|r| r.contains(pos));
    match item {
        DockRow::Shell(c) if hit_rem => Some(P::UnstageShell(c.id)),
        DockRow::Shell(c) => Some(P::InspectShell(c.id)),
        DockRow::Msg(id, _, _, _) if hit_rem => Some(P::Remove(*id)),
        DockRow::Msg(_, _, _, true) => primary.filter(|r| r.contains(pos)).map(|_| P::SaveEdit),
        DockRow::Msg(id, _, _, false) => Some(P::Edit(*id)),
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

fn render_header_row(
    frame: &mut Frame<'_>,
    state: &TuiState,
    rows: &[DockRow<'_>],
    row: Rect,
    surface: Style,
) {
    let st = |c| semantic_style(state, c).patch(surface);
    let (msgs, shells) = (
        state.queue_preview().items.len(),
        state.staged_user_shells().len(),
    );
    let paused = state.queue_preview().paused && msgs > 0;
    let pad = composer_side_pad_str(row.width);
    let edit_pos = rows.iter().find_map(|r| match r {
        DockRow::Msg(_, ord, _, true) => Some(*ord),
        _ => None,
    });
    let title = match (msgs, shells) {
        (m, 0) => format!("{pad}Pending ({m})"),
        (0, s) => format!("{pad}Pending · {}", plural(s, "shell output")),
        (m, s) => format!(
            "{pad}Pending · {} · {}",
            plural(m, "message"),
            plural(s, "shell output")
        ),
    };
    let edit_lbl;
    let shell_selected = matches!(
        state.selected_pending_dock_item(),
        Some(crate::tui::state::PendingDockItemId::UserShell(_))
    );
    let (status, sc) = match (edit_pos, state.is_pending_dock_focused(), paused) {
        (Some(p), _, _) => {
            edit_lbl = format!(" · editing #{p} (paused)");
            (edit_lbl.as_str(), C::Warning)
        }
        (None, true, true) if shell_selected => (
            " · paused · ↑/↓ select · Enter view · x drop · s send · Esc back",
            C::Focus,
        ),
        (None, true, false) if shell_selected => {
            (" · ↑/↓ select · Enter view · x drop · Esc back", C::Focus)
        }
        (None, true, true) => (
            " · paused · ↑/↓ select · e edit · x drop · s send · Esc back",
            C::Focus,
        ),
        (None, true, false) => (" · ↑/↓ select · e edit · x drop · Esc back", C::Focus),
        (None, false, true) => (" · paused", C::Warning),
        (None, false, false) if msgs == 0 => (" · sent with next message", C::Muted),
        (None, false, false) => (" · sends together when ready", C::Muted),
    };

    let rpad = usize::from(composer_side_padding(row.width));
    let (clear_r, send_r) = header_chip_rects(state, row);
    let hint = if clear_r.is_some() || send_r.is_some() || state.is_pending_dock_focused() {
        None
    } else if edit_pos.is_some() {
        Some("Enter save · Esc cancel".to_owned())
    } else {
        let key = state
            .keymap()
            .binding_label_for(KeyAction::FocusPendingDock);
        Some(key.map_or_else(
            || "click to edit".into(),
            |k| format!("{k} / click to edit"),
        ))
    };

    let w = usize::from(row.width);
    let reserved = clear_r
        .or(send_r)
        .map(|r| w.saturating_sub(usize::from(r.x - row.x)) + 1)
        .or_else(|| hint.as_deref().map(|h| h.width() + rpad + 1))
        .unwrap_or(rpad);

    let left_lim = w.saturating_sub(reserved);
    let title_lim = if clear_r.is_some() || send_r.is_some() {
        left_lim
    } else {
        w
    };
    let shown_t = truncate_columns(&title, title_lim);
    let mut used = shown_t.width();
    let mut spans = vec![Span::styled(
        shown_t,
        st(C::Focus).add_modifier(Modifier::BOLD),
    )];
    if left_lim > used {
        let shown_s = truncate_columns(status, left_lim - used);
        used += shown_s.width();
        spans.push(Span::styled(shown_s, st(sc)));
    }

    let chip_bg = state.theme().bg_color(C::ChipBackground);
    for (rect, label, color, is_bold) in [
        (clear_r, CLEAR_SHELL_CHIP, C::Muted, false),
        (send_r, SEND_CHIP, C::Focus, true),
    ] {
        if let Some(r) = rect {
            let off = usize::from(r.x - row.x);
            if off > used {
                spans.push(Span::styled(" ".repeat(off - used), surface));
                used = off;
            }
            let base = if is_bold {
                st(color).add_modifier(Modifier::BOLD)
            } else {
                st(color)
            };
            spans.push(Span::styled(label, chip_bg.map_or(base, |b| base.bg(b))));
            used += label.width();
        }
    }
    if clear_r.is_none()
        && send_r.is_none()
        && let Some(h) = hint
    {
        let hw = h.width();
        if w >= used + 1 + hw + rpad {
            spans.push(Span::styled(" ".repeat(w - used - hw - rpad), surface));
            spans.push(Span::styled(h, st(C::Muted).add_modifier(Modifier::DIM)));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(surface), row);
}

fn render_item_row(
    frame: &mut Frame<'_>,
    state: &TuiState,
    row: Rect,
    item: &DockRow<'_>,
    selected: bool,
    show_marker: bool,
    surface: Style,
) {
    let hi = selected || matches!(item, DockRow::Msg(_, _, _, true));
    let pad = composer_side_pad_str(row.width);
    let (primary_r, remove_r) = row_action_rects(row);
    let right_x = primary_r
        .or(remove_r)
        .map_or(row.right(), |r| r.x.saturating_sub(1));
    let sel_bg = hi
        .then(|| state.theme().bg_color(C::SelectionBackground))
        .flatten();
    let row_st = sel_bg.map_or(surface, |bg| Style::default().bg(bg));
    let st = |c| semantic_style(state, c).patch(row_st);
    let bold = |c| st(c).add_modifier(Modifier::BOLD);
    let mark = if hi {
        "▸ "
    } else if show_marker {
        "  "
    } else {
        ""
    };

    let (prefix, pre_st, body, meta, chip_lbl, chip_st) = match item {
        DockRow::Shell(c) => {
            let cmd = crate::text::single_line_command_preview(&c.command);
            let out_lbl = match c.line_count() {
                0 => "no output".to_owned(),
                n => plural(n, "line"),
            };
            let meta = format!(" ({} · {out_lbl})", c.status_label());
            let bang_st = if hi { bold(C::Focus) } else { st(C::Focus) };
            (
                format!("{pad}{mark}! "),
                bang_st,
                cmd,
                Some(meta),
                "[view]",
                st(C::Focus),
            )
        }
        DockRow::Msg(_, ord, txt, ed) => {
            let txt = txt.replace('\n', " ↵ ");
            let body = if *ed { format!("{txt} (editing)") } else { txt };
            let pre_st = bold(if hi { C::Focus } else { C::Muted });
            let (lbl, cst) = if *ed {
                ("[Save]", bold(C::Focus))
            } else {
                ("[edit]", st(C::Muted))
            };
            (format!("{pad}{mark}{ord}. "), pre_st, body, None, lbl, cst)
        }
    };
    let pre_w = u16::try_from(prefix.width()).unwrap_or(row.width);
    let body_w = usize::from(right_x.saturating_sub(row.x.saturating_add(pre_w)));
    let txt_st = if hi {
        bold(C::Assistant)
    } else {
        st(C::TextSecondary)
    };
    let mut spans = vec![Span::styled(prefix, pre_st)];
    match meta {
        Some(m) if m.width() + 4 <= body_w => {
            let cmd_w = body_w.saturating_sub(m.width());
            spans.push(Span::styled(truncate_columns(&body, cmd_w), txt_st));
            spans.push(Span::styled(m, st(C::Muted)));
        }
        _ => spans.push(Span::styled(truncate_columns(&body, body_w), txt_st)),
    }
    let line = Line::from(spans);
    frame.render_widget(Paragraph::new(line).style(row_st), row);
    if let Some(r) = primary_r {
        frame.render_widget(Paragraph::new(Span::styled(chip_lbl, chip_st)), r);
    }
    if let Some(r) = remove_r {
        frame.render_widget(Paragraph::new(Span::styled(REMOVE_CHIP, st(C::Muted))), r);
    }
}

fn place_right_chip(cursor: &mut u16, min_x: u16, y: u16, label: &str, gap: u16) -> Option<Rect> {
    let w = u16::try_from(label.width()).ok()?;
    if *cursor < min_x.saturating_add(w) {
        return None;
    }
    let x = cursor.saturating_sub(w);
    *cursor = x.saturating_sub(gap);
    Some(Rect::new(x, y, w, 1))
}

fn header_chip_rects(state: &TuiState, region: Rect) -> (Option<Rect>, Option<Rect>) {
    if state.is_editing_pending() {
        return (None, None);
    }
    let mut cur = region
        .right()
        .saturating_sub(composer_side_padding(region.width));
    let min_x = region.x.saturating_add(14);
    let send = (state.queue_preview().paused && !state.queue_preview().is_empty())
        .then(|| place_right_chip(&mut cur, min_x, region.y, SEND_CHIP, 2))
        .flatten();
    let clear = (!state.staged_user_shells().is_empty())
        .then(|| place_right_chip(&mut cur, min_x, region.y, CLEAR_SHELL_CHIP, 2))
        .flatten();
    (clear, send)
}

fn row_action_rects(row: Rect) -> (Option<Rect>, Option<Rect>) {
    let mut cur = row.right().saturating_sub(composer_side_padding(row.width));
    let min_x = row.x.saturating_add(12);
    let Some(rem) = place_right_chip(&mut cur, min_x + 7, row.y, REMOVE_CHIP, 1) else {
        return (None, None);
    };
    (
        place_right_chip(&mut cur, min_x, row.y, "[edit]", 0),
        Some(rem),
    )
}

fn visible_dock_slice(state: &TuiState, rows: &[DockRow<'_>], height: u16) -> (usize, usize) {
    let total = rows.len();
    let avail = usize::from(height.saturating_sub(1));
    let max_r = avail.min(MAX_PENDING_VISIBLE_ITEMS);
    let shown = if total > max_r && avail <= max_r && max_r > 1 {
        max_r - 1
    } else {
        total.min(max_r)
    };
    if shown == 0 {
        return (0, 0);
    }
    let f = state.pending_dock_focus();
    let edit = rows
        .iter()
        .position(|r| matches!(r, DockRow::Msg(_, _, _, true)));
    let mut start = f.scroll_offset.min(total.saturating_sub(shown));
    if let Some(a) = edit
        .or_else(|| f.focused.then_some(f.selected))
        .map(|i| i.min(total - 1))
    {
        start = if a < start {
            a
        } else if a >= start + shown {
            a + 1 - shown
        } else {
            start
        };
    }
    (start, start + shown)
}
