//! Single-pass 3-breakpoint responsive renderer & hit-tester for Session Picker.

use super::{
    model::{
        PreviewState, SessionOriginFilter, SessionPickerEntry, SessionPickerPointer as P,
        SessionPickerScope, session_display_title,
    },
    render_chrome::{
        Hit, Pal, center, dir_name, draw_container, draw_rule, draw_scrollbar, path_s, pick,
        place_chips, push_at, put, put_wrap, r, render_dialog, short_id, split, st, sw,
    },
    state::{ListDisplayRow, PickerMode, SessionPickerOverlay, VisibleSession},
    time::{detail_timestamp_label, relative_time_label},
};
use crate::tui::{
    text_wrap::truncate_columns,
    theme::{SemanticColor, TuiTheme},
};
use merry::{SessionPreviewRole, events::SessionId};
use ratatui::{
    Frame,
    layout::{Constraint, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayoutMode {
    Wide,
    Stacked,
    Compact,
}

struct PassOut {
    is_compact: bool,
    region: Rect,
    dialog_popup: Option<Rect>,
    detail_pane: Rect,
    preview_max_scroll: u16,
    hits: Vec<Hit>,
}

struct Ctx<'p, 'f, 'a> {
    frame: Option<&'f mut Frame<'a>>,
    picker: &'p SessionPickerOverlay,
    p: Pal,
    now_ms: u128,
}

pub(crate) fn render_session_picker(
    frame: &mut Frame<'_>,
    area: Rect,
    picker: &SessionPickerOverlay,
    theme: &TuiTheme,
    badge: &str,
    now_ms: u128,
) {
    let _ = run_pass(Some(frame), area, picker, theme, badge, now_ms);
}

pub(crate) fn session_picker_viewport_metrics(
    area: Rect,
    picker: &SessionPickerOverlay,
    now_ms: u128,
) -> (bool, u16) {
    let out = run_pass(None, area, picker, &TuiTheme::default(), "", now_ms);
    (out.is_compact, out.preview_max_scroll)
}

pub(crate) fn session_picker_is_detail_pane(
    area: Rect,
    picker: &SessionPickerOverlay,
    pos: Position,
) -> bool {
    matches!(picker.mode, PickerMode::Browse) && {
        let dp = run_pass(None, area, picker, &TuiTheme::default(), "", 0).detail_pane;
        !dp.is_empty() && dp.contains(pos)
    }
}

pub(crate) fn session_picker_pointer(
    area: Rect,
    picker: &SessionPickerOverlay,
    pos: Position,
    now_ms: u128,
) -> Option<P> {
    let out = run_pass(None, area, picker, &TuiTheme::default(), "", now_ms);
    if !out.dialog_popup.unwrap_or(out.region).contains(pos) {
        return Some(P::DismissBackdrop);
    }
    out.hits
        .into_iter()
        .rev()
        .find_map(|(rect, ptr)| rect.contains(pos).then_some(ptr))
}

fn run_pass(
    frame: Option<&mut Frame<'_>>,
    area: Rect,
    picker: &SessionPickerOverlay,
    theme: &TuiTheme,
    badge: &str,
    now_ms: u128,
) -> PassOut {
    let p = Pal::from(theme);
    let profile = crate::tui::layout::ViewportProfile::for_area(area);
    let mode = if area.width >= 92 {
        LayoutMode::Wide
    } else if !matches!(profile.width, crate::tui::layout::WidthClass::Compact)
        && !matches!(profile.height, crate::tui::layout::HeightClass::Cramped)
    {
        LayoutMode::Stacked
    } else {
        LayoutMode::Compact
    };
    let compact_detail = mode == LayoutMode::Compact
        && picker.compact_detail_open
        && picker.selected_entry().is_some();
    let (region, h_pad) = match mode {
        LayoutMode::Compact => (area, 1),
        LayoutMode::Stacked => (
            center(
                area,
                area.width.saturating_sub(2).clamp(1, 148),
                area.height.saturating_sub(2).clamp(1, 44),
            ),
            2,
        ),
        LayoutMode::Wide => {
            let (mw, mh) = (
                area.width.saturating_sub(4).max(1),
                area.height.saturating_sub(2).max(1),
            );
            let w = ((u32::from(area.width) * 90 / 100) as u16)
                .clamp(mw.min(96), mw)
                .min(148);
            let h = ((u32::from(area.height) * 88 / 100) as u16)
                .clamp(mh.min(30), mh)
                .min(44);
            (center(area, w, h), 3)
        }
    };
    let inner = r(
        region.x + h_pad.min(region.width / 2),
        region.y + 1u16.min(region.height / 2),
        region.width.saturating_sub(h_pad * 2),
        region.height.saturating_sub(2),
    );
    let has_dialog = matches!(
        picker.mode,
        PickerMode::ConfirmDelete { .. }
            | PickerMode::ConfirmSwitchWorkspace { .. }
            | PickerMode::Notice(_)
    );
    let is_rename = matches!(picker.mode, PickerMode::Rename { .. });
    let mut ctx = Ctx {
        frame,
        picker,
        p,
        now_ms,
    };

    if let Some(f) = ctx.frame.as_deref_mut() {
        if picker.standalone {
            f.render_widget(Clear, area);
            f.render_widget(
                Block::default().style(theme.bg_style(SemanticColor::Background)),
                area,
            );
        }
        draw_container(f, region, compact_detail, picker, theme, p, badge);
    }
    let mut hits = Vec::new();
    if !has_dialog && region.width >= 16 && region.height >= 3 {
        hits.push((
            r(region.right().saturating_sub(5), region.y, 3, 1),
            P::Close,
        ));
        if compact_detail && !is_rename {
            hits.push((r(region.x + 1, region.y, 8, 1), P::CloseDetail));
        }
    }

    let mut out = PassOut {
        is_compact: mode == LayoutMode::Compact,
        region,
        dialog_popup: None,
        detail_pane: Rect::default(),
        preview_max_scroll: 0,
        hits,
    };
    if inner.is_empty() {
        out.dialog_popup = render_dialog(&mut ctx.frame, &mut out.hits, area, picker, p);
        return out;
    }

    let top_h: u16 = match (is_rename, compact_detail, mode) {
        (true, _, _) => 3,
        (_, true, _) => 0,
        (_, _, LayoutMode::Compact) => 2,
        _ => 1,
    };
    let has_div = inner.height >= top_h + 4;
    let [top, top_div, body, foot_div, foot] = split(
        inner,
        false,
        [
            Constraint::Length(top_h),
            Constraint::Length(u16::from(top_h > 0 && has_div)),
            Constraint::Min(1),
            Constraint::Length(u16::from(has_div)),
            Constraint::Length(1),
        ],
    );
    let (list_pane, mid_div, detail_pane) = match mode {
        LayoutMode::Wide if !body.is_empty() => {
            let max_lw = u32::from(body.width.saturating_sub(34)).clamp(34, 58);
            let lw = (u32::from(body.width) * 44 / 100).clamp(34, max_lw) as u16;
            let [l, g, rt] = split(
                body,
                true,
                [
                    Constraint::Length(lw),
                    Constraint::Length(3),
                    Constraint::Min(1),
                ],
            );
            (l, r(g.x + 1, g.y, 1, g.height), rt)
        }
        LayoutMode::Stacked if !body.is_empty() => {
            let max_lh = u32::from(body.height.saturating_sub(7)).max(6);
            let lh = (u32::from(body.height) * 56 / 100).clamp(6, max_lh) as u16;
            split(
                body,
                false,
                [
                    Constraint::Length(lh),
                    Constraint::Length(1),
                    Constraint::Min(1),
                ],
            )
            .into()
        }
        _ if compact_detail => (Rect::default(), Rect::default(), body),
        _ => (body, Rect::default(), Rect::default()),
    };
    out.detail_pane = detail_pane;

    let mut browse_hits = Vec::new();
    match &picker.mode {
        PickerMode::Rename { session_id, input } => {
            ctx.rename_bar(top, session_id, input, &mut out.hits)
        }
        _ if !compact_detail => ctx.search_bar(top, mode, &mut browse_hits),
        _ => {}
    }
    draw_rule(&mut ctx.frame, top_div, true, p);
    if !list_pane.is_empty() {
        ctx.list_pane(list_pane, &mut browse_hits);
    }
    if !detail_pane.is_empty() {
        draw_rule(&mut ctx.frame, mid_div, mode == LayoutMode::Stacked, p);
        out.preview_max_scroll = ctx.detail_pane(detail_pane, !compact_detail);
    }
    draw_rule(&mut ctx.frame, foot_div, true, p);
    ctx.footer(foot, mode, compact_detail, &mut browse_hits);

    if matches!(picker.mode, PickerMode::Browse) {
        out.hits.extend(browse_hits);
    }
    if has_dialog {
        out.hits.clear();
        out.dialog_popup = render_dialog(&mut ctx.frame, &mut out.hits, area, picker, p);
    }
    out
}

impl Ctx<'_, '_, '_> {
    fn cursor(&mut self, x: u16, y: u16) {
        if let Some(f) = self.frame.as_deref_mut() {
            f.set_cursor_position(Position::new(x, y));
        }
    }

    fn search_bar(&mut self, area: Rect, mode: LayoutMode, hits: &mut Vec<Hit>) {
        if area.is_empty() {
            return;
        }
        let (p, picker) = (self.p, self.picker);
        let (v, t) = (picker.visible_sessions().len(), picker.scoped_total_count());
        let cnt = pick(v == t, t.to_string(), format!("{v}/{t}"));
        let cnt_w = sw(&cnt) as u16;
        let two_row = mode == LayoutMode::Compact && area.height >= 2;
        let show_orig = picker.has_headless_sessions() || picker.origin != SessionOriginFilter::All;
        let (sc_lbl, or_lbl) = (
            format!("[{}]", picker.scope.label()),
            format!("[{}]", picker.origin.label()),
        );
        let (sc_w, or_w) = (sw(&sc_lbl) as u16, sw(&or_lbl) as u16);
        let orig_w = pick(show_orig, 1 + or_w, 0);
        let row0 = r(area.x, area.y, area.width, 1);

        let chips_w = sc_w + orig_w + 2 + cnt_w;
        let inline = !two_row && chips_w + 10 <= row0.width;
        let rx = row0.right().saturating_sub(pick(inline, chips_w, cnt_w));
        let has_clear = !picker.query().is_empty() && rx > row0.x + 6;
        let in_w = rx.saturating_sub(row0.x + pick(has_clear, 4, 2)).max(4);
        let vp_w = usize::from(in_w.saturating_sub(2)).max(1);
        let vp = picker.query_viewport(vp_w);

        let mut spans = vec![p.sb("❯ ", p.accent)];
        if picker.query().is_empty() {
            let ph = truncate_columns(pick(two_row, "Search…", "Search sessions…"), vp_w);
            spans.push(Span::styled(ph, p.fg(p.muted).add_modifier(Modifier::DIM)));
        } else {
            spans.push(p.sp(vp.text, p.text));
        }
        if has_clear {
            let cx = rx.saturating_sub(3);
            hits.push((r(cx, row0.y, 1, 1), P::ClearSearch));
            push_at(&mut spans, row0.x, cx, p.sb("×", p.muted), p);
        }
        if inline {
            hits.push((r(rx, row0.y, sc_w, 1), P::ToggleScope));
            push_at(&mut spans, row0.x, rx, p.sb(sc_lbl.clone(), p.accent), p);
            if show_orig {
                let ox = rx + sc_w + 1;
                hits.push((r(ox, row0.y, or_w, 1), P::CycleOrigin));
                push_at(&mut spans, row0.x, ox, p.sp(or_lbl.clone(), p.text), p);
            }
            spans.extend([p.gap(2), p.sp(cnt, p.muted)]);
        } else {
            push_at(&mut spans, row0.x, rx, p.sp(cnt, p.muted), p);
        }
        put(&mut self.frame, row0, Line::from(spans), p.bg());
        if matches!(picker.mode, PickerMode::Browse) {
            self.cursor(
                (row0.x + 2 + vp.cursor_column as u16).min(row0.x + in_w - 1),
                row0.y,
            );
        }
        if two_row {
            let row1 = r(area.x, area.y + 1, area.width, 1);
            let (mut r1, mut lx) = (Vec::new(), row1.x);
            if sc_w <= row1.width {
                hits.push((r(lx, row1.y, sc_w, 1), P::ToggleScope));
                r1.push(p.sb(sc_lbl, p.accent));
                lx += sc_w;
            }
            if show_orig && lx + 1 + or_w <= row1.right() {
                hits.push((r(lx + 1, row1.y, or_w, 1), P::CycleOrigin));
                r1.extend([p.gap(1), p.sp(or_lbl, p.text)]);
                lx += 1 + or_w;
            }
            let dw = sw("[Detail ›]") as u16;
            if picker.selected_entry().is_some() && lx + 1 + dw <= row1.right() {
                let dx = row1.right() - dw;
                hits.push((r(dx, row1.y, dw, 1), P::OpenDetail));
                push_at(&mut r1, row1.x, dx, p.sb("[Detail ›]", p.heading), p);
            }
            put(&mut self.frame, row1, Line::from(r1), p.bg());
        }
    }

    fn rename_bar(
        &mut self,
        area: Rect,
        id: &SessionId,
        input: &crate::tui::input::TextInput,
        hits: &mut Vec<Hit>,
    ) {
        if area.is_empty() {
            return;
        }
        let p = self.p;
        let vp = input.viewport(usize::from(area.width).saturating_sub(2).max(1));
        let act = if area.height >= 3 && area.width >= 23 {
            let c = area.width < 30;
            let items = [
                ("[Save]", P::RenameSave, p.btn(true, p.heading, p.heading)),
                (
                    pick(c, "[Reset]", "[Reset auto]"),
                    P::RenameReset,
                    p.fg(p.accent),
                ),
                ("[Cancel]", P::RenameCancel, p.fg(p.muted)),
            ];
            Line::from(
                place_chips(
                    hits,
                    r(area.x, area.y + 2, area.width, 1),
                    &items,
                    pick(c, 1, 2),
                    p,
                )
                .1,
            )
        } else {
            p.ln("Enter save · Esc cancel", p.muted)
        };
        let lines = vec![
            Line::from(vec![
                p.sb("Rename session ", p.warning),
                p.sp(format!("({})", short_id(id)), p.muted),
            ]),
            Line::from(vec![p.sb("▌ ", p.focus), p.sb(vp.text, p.text)]),
            act,
        ];
        put(&mut self.frame, area, lines, p.bg());
        if area.height >= 2 {
            self.cursor(
                (area.x + 2 + vp.cursor_column as u16).min(area.right() - 1),
                area.y + 1,
            );
        }
    }

    fn list_pane(&mut self, area: Rect, hits: &mut Vec<Hit>) {
        let (p, picker, now_ms) = (self.p, self.picker, self.now_ms);
        let rows = picker.display_rows(now_ms);
        if rows.is_empty() {
            let mut lines = vec![Line::from("")];
            let q = picker.query().trim();
            if !q.is_empty() {
                lines.extend([
                    p.ln(format!("No sessions match \"{q}\"."), p.text),
                    p.ln("Press Esc to clear search.", p.muted),
                ]);
            } else {
                lines.extend([
                    p.ln("No saved sessions in this directory.", p.text),
                    p.ln("Press Enter or Alt+N to start a new session.", p.muted),
                ]);
                if picker.has_other_workspace_sessions() {
                    lines.push(p.ln("Press Tab to view sessions from all directories.", p.accent));
                }
            }
            return put_wrap(&mut self.frame, area, lines, p.bg());
        }
        let heights: Vec<u16> = rows
            .iter()
            .map(|row| pick(matches!(row, ListDisplayRow::BucketHeader(_)), 1, 2))
            .collect();
        let (mut offs, mut total_h) = (Vec::with_capacity(rows.len()), 0u16);
        for &h in &heights {
            offs.push(total_h);
            total_h = total_h.saturating_add(h);
        }
        let sel_i = picker.selected_id.as_ref().and_then(|s| {
            rows.iter().position(|row| matches!(row, ListDisplayRow::Session(i) if &i.entry.metadata.session_id == s))
        });
        let start = sel_i.map_or(0, |i| {
            let bot = offs[i] + heights[i];
            if bot <= area.height {
                0
            } else {
                offs.iter()
                    .take(i + 1)
                    .position(|&o| o >= bot - area.height)
                    .unwrap_or(i)
            }
        });
        let scroll_y = offs[start];
        let has_sb = total_h > area.height && area.width >= 16;
        let cw = pick(has_sb, area.width.saturating_sub(2), area.width);
        let show_dir = picker.scope == SessionPickerScope::AllWorkspaces;

        for ((row, off), h) in rows.into_iter().zip(offs).zip(heights).skip(start) {
            let ry = off - scroll_y;
            if ry >= area.height {
                break;
            }
            let rect = r(area.x, area.y + ry, cw, h.min(area.height - ry));
            match row {
                ListDisplayRow::BucketHeader(b) => {
                    put(&mut self.frame, rect, p.lb(b.heading(), p.muted), p.bg())
                }
                ListDisplayRow::Session(item) => {
                    let id = &item.entry.metadata.session_id;
                    hits.push((rect, P::SelectRow(id.clone())));
                    let sel = picker.selected_id.as_ref() == Some(id);
                    let bg = pick(sel, Style::default().bg(p.sel_bg), p.bg());
                    put(
                        &mut self.frame,
                        rect,
                        card_lines(&item, sel, show_dir, usize::from(cw), now_ms, p, bg),
                        bg,
                    );
                }
            }
        }
        if has_sb && let Some(f) = self.frame.as_deref_mut() {
            draw_scrollbar(
                f,
                r(area.right() - 1, area.y, 1, area.height),
                scroll_y as usize,
                area.height as usize,
                total_h as usize,
                p,
            );
        }
    }

    fn detail_pane(&mut self, area: Rect, show_id: bool) -> u16 {
        let (p, picker, now_ms) = (self.p, self.picker, self.now_ms);
        let Some(entry) = picker.selected_entry() else {
            put_wrap(
                &mut self.frame,
                area,
                p.ln("Select a session to inspect its preview.", p.muted),
                p.bg(),
            );
            return 0;
        };
        let w = usize::from(area.width);
        let cross = entry.metadata.workspace_root != picker.workspace_root;
        let sub = detail_subtitle(picker, entry, now_ms);
        let status = if picker.is_current(&entry.metadata.session_id) {
            Some(("current", p.status))
        } else if entry.in_use {
            Some(("in use", p.warning))
        } else {
            None
        };
        let right_tag = if area.height <= 9 {
            (!sub.is_empty() && w >= 36).then(|| truncate_columns(&sub, w / 2))
        } else {
            show_id.then(|| short_id(&entry.metadata.session_id))
        };
        let s_w = status.map_or(0, |(s, _)| s.len() + 2);
        let r_w = right_tag.as_deref().map_or(0, |t| sw(t) + 2);
        let show_tag = right_tag.is_some() && w >= s_w + r_w + 12;
        let t_txt = truncate_columns(
            session_display_title(&entry.metadata),
            w.saturating_sub(s_w + pick(show_tag, r_w, 0)).max(8),
        );
        let mut used = sw(&t_txt);
        let mut l0 = vec![p.sb(t_txt, p.heading)];
        if let Some((s, c)) = status {
            l0.extend([p.gap(2), p.sb(s, c)]);
            used += s_w;
        }
        if show_tag && let Some(tag) = right_tag {
            l0.extend([
                p.gap(w.saturating_sub(used + sw(&tag)).max(2)),
                p.sp(tag, p.muted),
            ]);
        }
        let mut hdr = vec![Line::from(l0)];
        if area.height > 9 && !sub.is_empty() {
            hdr.push(p.ln(truncate_columns(&sub, w), p.muted));
        }
        if let Some(source_id) = &entry.metadata.handed_off_from
            && area.height >= 6
        {
            hdr.push(Line::from(vec![
                p.sp("↳ ", p.status),
                p.sp(
                    truncate_columns(
                        &format!("Handed off from {}", short_id(source_id)),
                        w.saturating_sub(2).max(8),
                    ),
                    p.muted,
                ),
            ]));
        }
        if cross && area.height >= 6 {
            hdr.push(Line::from(vec![
                p.sp("Dir  ", p.muted),
                p.sp(
                    path_s(&entry.metadata.workspace_root, w.saturating_sub(5).max(8)),
                    p.accent,
                ),
            ]));
        }
        let hh = hdr.len().min(usize::from(area.height)) as u16;
        let [ha, da, pa] = split(
            area,
            false,
            [
                Constraint::Length(hh),
                Constraint::Length(u16::from(area.height > hh + 1)),
                Constraint::Min(0),
            ],
        );
        put(&mut self.frame, ha, hdr, p.bg());
        draw_rule(&mut self.frame, da, true, p);
        if pa.is_empty() {
            return 0;
        }

        let lines = preview_lines(picker, entry, p);
        let cw = usize::from(pa.width.saturating_sub(2).max(1));
        let wrapped: usize = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| sw(s.content.as_ref()))
                    .sum::<usize>()
                    .max(1)
                    .div_ceil(cw)
            })
            .sum();
        let vp = usize::from(pa.height);
        let max_s = wrapped.saturating_sub(vp);
        if let Some(f) = self.frame.as_deref_mut() {
            let has_sb = wrapped > vp && pa.width >= 16;
            let tw = pick(has_sb, pa.width.saturating_sub(2), pa.width);
            let sc = usize::from(picker.preview_scroll).min(max_s);
            let para = Paragraph::new(lines)
                .style(p.bg())
                .wrap(Wrap { trim: false })
                .scroll((sc as u16, 0));
            f.render_widget(para, r(pa.x, pa.y, tw, pa.height));
            if has_sb {
                draw_scrollbar(f, r(pa.right() - 1, pa.y, 1, pa.height), sc, vp, wrapped, p);
            }
        }
        max_s.min(usize::from(u16::MAX)) as u16
    }

    fn footer(&mut self, area: Rect, mode: LayoutMode, compact_detail: bool, hits: &mut Vec<Hit>) {
        if area.is_empty() {
            return;
        }
        let (p, picker) = (self.p, self.picker);
        let (wide, compact) = (mode == LayoutMode::Wide, mode == LayoutMode::Compact);
        let mut items = vec![(
            pick(wide, " ↵ Resume ", " Resume "),
            P::FooterResume,
            p.btn(true, p.heading, p.heading),
        )];
        if !(compact && compact_detail) {
            items.push((pick(wide, "Alt+N New", "New"), P::FooterNew, p.fg(p.text)));
        }
        if !compact {
            items.push((
                pick(
                    picker.scope == SessionPickerScope::CurrentWorkspace,
                    "Tab All dirs",
                    "Tab This dir",
                ),
                P::ToggleScope,
                p.fg(p.text),
            ));
        }
        items.push((
            pick(wide, "F2 Rename", "Rename"),
            P::FooterRename,
            p.fg(p.text),
        ));
        if !(compact && !compact_detail) {
            items.push((
                pick(wide, "Ctrl+Y Copy ID", "Copy ID"),
                P::FooterCopyId,
                p.fg(p.text),
            ));
        }
        items.push((
            pick(wide, "Del Delete", "Delete"),
            P::FooterDelete,
            p.fg(p.error),
        ));

        let mut chip_hits = Vec::new();
        let (right, mut spans) = place_chips(&mut chip_hits, area, &items, pick(compact, 2, 3), p);
        if let Some(fb) = &picker.feedback {
            let rem = area.right().saturating_sub(right);
            let col = pick(fb.is_error, p.error, p.status);
            if rem >= (sw(&fb.message) as u16).min(18) + 2 {
                hits.extend(chip_hits);
                let txt = truncate_columns(&fb.message, usize::from(rem - 2));
                spans.extend([
                    p.gap(usize::from(rem).saturating_sub(sw(&txt)).max(2)),
                    p.sb(txt, col),
                ]);
            } else {
                spans = vec![p.sb(truncate_columns(&fb.message, usize::from(area.width)), col)];
            }
        } else {
            hits.extend(chip_hits);
        }
        put(&mut self.frame, area, Line::from(spans), p.bg());
    }
}

fn card_lines(
    item: &VisibleSession<'_>,
    sel: bool,
    show_dir: bool,
    w: usize,
    now_ms: u128,
    p: Pal,
    bg: Style,
) -> Vec<Line<'static>> {
    let m = &item.entry.metadata;
    let ts = relative_time_label(m.last_active_at_unix_ms, now_ms);
    let tw = sw(&ts);
    let tspans = hl_spans(
        session_display_title(m),
        &item.title_positions,
        w.saturating_sub(tw + 4).max(6),
        sel,
        p,
        bg,
    );
    let t_used: usize = tspans.iter().map(|s| sw(s.content.as_ref())).sum();
    let mut l1 = vec![Span::styled(
        pick(sel, "▌ ", "  "),
        st(pick(sel, p.focus, p.muted), true, bg),
    )];
    l1.extend(tspans);
    l1.extend([
        Span::styled(" ".repeat(w.saturating_sub(2 + t_used + tw).max(1)), bg),
        Span::styled(ts, st(p.muted, false, bg)),
    ]);

    let mut l2 = vec![Span::styled("  ", bg)];
    let mut l2_used = 2usize;
    let mut push = |txt: String, c: Color, bold: bool| {
        let sep = if l2.len() > 1 { 3 } else { 0 };
        let avail = w.saturating_sub(l2_used + sep);
        if avail == 0 {
            return;
        }
        let fitted = truncate_columns(&txt, avail);
        if sep > 0 {
            l2.push(Span::styled(" · ", st(p.muted, false, bg)));
        }
        l2_used += sep + sw(&fitted);
        l2.push(Span::styled(fitted, st(c, bold, bg)));
    };
    if let Some(model) = m.model.as_deref().filter(|s| !s.is_empty()) {
        let lbl = match m.reasoning_effort.as_deref().filter(|s| !s.is_empty()) {
            Some(e) => format!("{model} · {e}"),
            None => model.into(),
        };
        let reserve = if m.handed_off_from.is_some() { 24 } else { 14 };
        push(
            truncate_columns(&lbl, w.saturating_sub(reserve).max(8)),
            p.accent,
            false,
        );
    }
    if m.handed_off_from.is_some() {
        push("↳ handoff".into(), p.status, false);
    }
    if m.headless {
        push("CLI".into(), p.muted, false);
    }
    if item.is_current {
        push("current".into(), p.status, true);
    } else if item.entry.in_use {
        push("in use".into(), p.warning, true);
    }
    if item.matched_in_messages {
        push("in messages".into(), p.focus, false);
    } else if show_dir && let Some(d) = dir_name(&m.workspace_root) {
        push(truncate_columns(&d, 16), p.muted, false);
    }
    vec![Line::from(l1), Line::from(l2)]
}

fn hl_spans(
    title: &str,
    pos: &[usize],
    max_w: usize,
    sel: bool,
    p: Pal,
    bg: Style,
) -> Vec<Span<'static>> {
    let base = st(pick(sel, p.heading, p.text), sel, bg);
    if max_w == 0 || pos.is_empty() {
        return pick(
            max_w == 0,
            Vec::new(),
            vec![Span::styled(truncate_columns(title, max_w), base)],
        );
    }
    let hl = st(p.focus, true, bg).add_modifier(Modifier::UNDERLINED);
    let fits = sw(title) <= max_w;
    let lim = pick(fits, max_w, max_w.saturating_sub(1));
    let (mut out, mut cur, mut cur_hl, mut used, mut cut) =
        (Vec::new(), String::new(), false, 0, false);
    for (i, ch) in title.chars().enumerate() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > lim {
            cut = !fits;
            break;
        }
        let is_hl = pos.contains(&i);
        if !cur.is_empty() && is_hl != cur_hl {
            out.push(Span::styled(
                std::mem::take(&mut cur),
                pick(cur_hl, hl, base),
            ));
        }
        cur_hl = is_hl;
        cur.push(ch);
        used += cw;
    }
    if !cur.is_empty() {
        out.push(Span::styled(cur, pick(cur_hl, hl, base)));
    }
    if cut {
        out.push(Span::styled("…", base));
    }
    out
}

fn detail_subtitle(picker: &SessionPickerOverlay, e: &SessionPickerEntry, now_ms: u128) -> String {
    let mut parts: Vec<String> = [
        e.metadata.model.as_deref(),
        e.metadata.reasoning_effort.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .map(str::to_owned)
    .collect();
    if e.metadata.headless {
        parts.push("CLI".into());
    }
    let ts = detail_timestamp_label(e.metadata.last_active_at_unix_ms, now_ms);
    if ts != "-" {
        parts.push(ts);
    }
    if let Some(PreviewState::Loaded(pr)) = picker.preview_for(&e.metadata.session_id)
        && pr.compatible
    {
        parts.push(format!(
            "{} {}",
            pr.turn_count,
            pick(pr.turn_count == 1, "turn", "turns")
        ));
    }
    parts.join(" · ")
}

fn preview_lines(
    picker: &SessionPickerOverlay,
    e: &SessionPickerEntry,
    p: Pal,
) -> Vec<Line<'static>> {
    match picker.preview_for(&e.metadata.session_id) {
        None | Some(PreviewState::Loading) => vec![p.ln("Loading preview…", p.muted)],
        Some(PreviewState::Unavailable(r)) => {
            vec![p.ln(format!("Preview unavailable: {r}"), p.muted)]
        }
        Some(PreviewState::Loaded(pr)) if !pr.compatible => vec![p.ln(
            "Incompatible legacy format; cannot be resumed directly.",
            p.warning,
        )],
        Some(PreviewState::Loaded(pr)) if pr.messages.is_empty() => {
            vec![p.ln("No conversation messages recorded yet.", p.muted)]
        }
        Some(PreviewState::Loaded(pr)) => {
            let shown_turns = pr
                .messages
                .iter()
                .filter(|m| m.role == SessionPreviewRole::User)
                .count();
            let hidden = pr.turn_count.saturating_sub(shown_turns);
            let mut out = Vec::new();
            if hidden > 0 {
                let lbl = format!("… {hidden} earlier {}", pick(hidden == 1, "turn", "turns"));
                out.extend([p.ln(lbl, p.muted), Line::from("")]);
            }
            for (i, m) in pr.messages.iter().enumerate() {
                if i > 0 {
                    out.push(Line::from(""));
                }
                let (spk, col, excerpt) = match m.role {
                    SessionPreviewRole::User => (
                        "You: ",
                        p.accent,
                        crate::tui::handoff_launch::display_preview_message_text(m.excerpt.clone()),
                    ),
                    SessionPreviewRole::Assistant => ("Merry: ", p.status, m.excerpt.clone()),
                };
                out.push(Line::from(vec![p.sb(spk, col), p.sp(excerpt, p.text)]));
            }
            out
        }
    }
}
