//! Shared styling, chrome, modal dialogs, and CJK-safe truncation helpers for Session Picker.

use super::{
    model::{SessionPickerNotice, SessionPickerPointer as P, SessionPickerScope},
    state::{PickerMode, SessionPickerOverlay},
};
use crate::tui::{
    modal_frame::render_modal_container,
    theme::{SemanticColor as Sc, TuiTheme},
};
use merry::{coding::CodingSessionResumeFailure, events::SessionId};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};
use std::{borrow::Cow, path::Path};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) type Hit = (Rect, P);
pub(super) type Chip<'a> = (&'a str, P, Style);

#[derive(Clone, Copy)]
pub(super) struct Pal {
    pub(super) surface: Style,
    pub(super) focus: Color,
    pub(super) border: Color,
    pub(super) text: Color,
    pub(super) heading: Color,
    pub(super) muted: Color,
    pub(super) accent: Color,
    pub(super) status: Color,
    pub(super) warning: Color,
    pub(super) error: Color,
    pub(super) sel_bg: Color,
}

impl Pal {
    pub(super) fn from(t: &TuiTheme) -> Self {
        let c = |s, fb| t.color(s).unwrap_or(fb);
        let focus = t.color(Sc::BorderFocus).or_else(|| t.color(Sc::Focus));
        let head = t.color(Sc::Heading).or_else(|| t.color(Sc::Assistant));
        Self {
            surface: t.bg_style(Sc::Surface),
            focus: focus.unwrap_or(Color::LightMagenta),
            border: c(Sc::Border, Color::DarkGray),
            text: c(Sc::Assistant, Color::White),
            heading: head.unwrap_or(Color::White),
            muted: c(Sc::Muted, Color::DarkGray),
            accent: c(Sc::ToolKeyword, Color::LightCyan),
            status: c(Sc::Status, Color::LightMagenta),
            warning: c(Sc::Warning, Color::LightYellow),
            error: c(Sc::Error, Color::LightRed),
            sel_bg: c(Sc::SelectionBackground, Color::Rgb(54, 26, 58)),
        }
    }
    pub(super) fn bg(self) -> Style {
        self.surface
    }
    pub(super) fn fg(self, c: Color) -> Style {
        self.surface.fg(c)
    }
    pub(super) fn bold(self, c: Color) -> Style {
        self.fg(c).add_modifier(Modifier::BOLD)
    }
    pub(super) fn btn(self, on: bool, hi: Color, lo: Color) -> Style {
        if on {
            Style::default()
                .fg(hi)
                .bg(self.sel_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            self.fg(lo)
        }
    }
    pub(super) fn sp(self, s: impl Into<Cow<'static, str>>, c: Color) -> Span<'static> {
        Span::styled(s, self.fg(c))
    }
    pub(super) fn sb(self, s: impl Into<Cow<'static, str>>, c: Color) -> Span<'static> {
        Span::styled(s, self.bold(c))
    }
    pub(super) fn ln(self, s: impl Into<Cow<'static, str>>, c: Color) -> Line<'static> {
        Line::styled(s, self.fg(c))
    }
    pub(super) fn lb(self, s: impl Into<Cow<'static, str>>, c: Color) -> Line<'static> {
        Line::styled(s, self.bold(c))
    }
    pub(super) fn gap(self, n: usize) -> Span<'static> {
        Span::styled(" ".repeat(n), self.bg())
    }
}

pub(super) fn draw_container(
    f: &mut Frame<'_>,
    region: Rect,
    compact_detail: bool,
    picker: &SessionPickerOverlay,
    theme: &TuiTheme,
    p: Pal,
    badge: &str,
) {
    let sp = |s: Cow<'static, str>, c: Color| Span::styled(s, Style::default().fg(c));
    let sb = |s: Cow<'static, str>, c: Color| {
        Span::styled(s, Style::default().fg(c).add_modifier(Modifier::BOLD))
    };

    let title = if compact_detail {
        Line::from(vec![sb(" ‹ Back ".into(), p.accent), Span::raw(" ")])
    } else {
        let ctx = match picker.scope {
            SessionPickerScope::AllWorkspaces => Some("All dirs".to_owned()),
            SessionPickerScope::CurrentWorkspace => dir_name(&picker.workspace_root),
        };
        let mut s = vec![
            sb(badge.to_owned().into(), p.status),
            sb("Sessions".into(), p.heading),
        ];
        if let Some(c) = ctx
            && usize::from(region.width) >= 24
        {
            s.push(sp(
                format!(" · {}", trunc(&c, usize::from(region.width) - 20)).into(),
                p.muted,
            ));
        }
        s.push(Span::raw(" "));
        Line::from(s)
    };
    let mut blk = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.focus).add_modifier(Modifier::BOLD));
    if region.width >= 16 && region.height >= 3 {
        let mut right = Vec::new();
        if compact_detail && let Some(e) = picker.selected_entry() {
            right.push(sp(
                format!("{} ", short_id(&e.metadata.session_id)).into(),
                p.muted,
            ));
        }
        right.extend([sb(" × ".into(), p.muted), Span::raw(" ")]);
        blk = blk.title(Line::from(right).alignment(Alignment::Right));
    }
    render_modal_container(f, theme, region, blk);
}

pub(super) fn draw_rule(frame: &mut Option<&mut Frame<'_>>, area: Rect, horizontal: bool, p: Pal) {
    if area.is_empty() {
        return;
    }
    if horizontal {
        put(
            frame,
            area,
            p.ln("─".repeat(usize::from(area.width)), p.border),
            p.bg(),
        );
    } else {
        let lines: Vec<_> = (0..area.height).map(|_| p.ln("│", p.border)).collect();
        put(frame, area, lines, p.bg());
    }
}

pub(super) fn draw_scrollbar(
    f: &mut Frame<'_>,
    area: Rect,
    scroll: usize,
    vp: usize,
    total: usize,
    p: Pal,
) {
    if area.is_empty() || vp == 0 || total <= vp {
        return;
    }
    let h = usize::from(area.height);
    let thumb = ((vp * h) / total).clamp(1, h);
    let max_s = total.saturating_sub(vp).max(1);
    let top = (scroll.min(max_s) * h.saturating_sub(thumb)) / max_s;
    let lines: Vec<_> = (0..h)
        .map(|row| {
            let on = row >= top && row < top + thumb;
            p.ln(pick(on, "┃", "│"), pick(on, p.focus, p.border))
        })
        .collect();
    f.render_widget(Paragraph::new(lines), area);
}

pub(super) fn render_dialog(
    frame: &mut Option<&mut Frame<'_>>,
    hits: &mut Vec<Hit>,
    area: Rect,
    picker: &SessionPickerOverlay,
    p: Pal,
) -> Option<Rect> {
    if area.is_empty() {
        return None;
    }
    let iw = area.width.saturating_sub(pick(area.width < 60, 6, 8));
    let w = usize::from(iw.min(70));
    let vw = w.saturating_sub(10).max(8);
    let kv = |k: &str, v: &str, c: Color| {
        Line::from(vec![
            p.sp(format!("{k:<9} "), p.muted),
            p.sp(trunc(v, vw), c),
        ])
    };
    let (title, border, max_w, max_h, body, btns, gap) = match &picker.mode {
        PickerMode::ConfirmDelete {
            session_id,
            title,
            meta_summary,
            confirm_focused,
        } => {
            let c = iw < 34;
            (
                " Delete Session ",
                p.error,
                68,
                12,
                vec![
                    p.lb(
                        "Permanently delete this session and its local history?",
                        p.heading,
                    ),
                    Line::from(""),
                    kv("Title", title, p.text),
                    kv("Session", session_id.as_str(), p.accent),
                    kv("Info", meta_summary, p.muted),
                    p.ln("This cannot be undone.", p.warning),
                ],
                vec![
                    (
                        pick(c, "[Cancel]", "[Cancel (Esc)]"),
                        P::ConfirmDeleteCancel,
                        p.btn(!confirm_focused, p.heading, p.muted),
                    ),
                    (
                        pick(c, "[Delete]", "[Delete (Enter)]"),
                        P::ConfirmDeleteAccept,
                        p.btn(*confirm_focused, p.error, p.error),
                    ),
                ],
                pick(c, 3, 4),
            )
        }
        PickerMode::ConfirmSwitchWorkspace {
            metadata,
            title,
            confirm_focused,
        } => {
            let c = iw < 43;
            let msg = pick(
                c,
                "Open this session in its directory?",
                "This session belongs to another directory. Switch workspace and resume?",
            );
            (
                " Switch Directory & Resume ",
                p.focus,
                74,
                13,
                vec![
                    p.lb(msg, p.heading),
                    Line::from(""),
                    kv("From", &path_s(&picker.workspace_root, vw), p.muted),
                    kv("To", &path_s(&metadata.workspace_root, vw), p.accent),
                    kv("Title", title, p.text),
                    kv("Session", metadata.session_id.as_str(), p.muted),
                ],
                vec![
                    (
                        pick(c, "[Switch]", "[Switch & Resume (Enter)]"),
                        P::ConfirmSwitchAccept,
                        p.btn(*confirm_focused, p.heading, p.accent),
                    ),
                    (
                        pick(c, "[Cancel]", "[Cancel (Esc)]"),
                        P::ConfirmSwitchCancel,
                        p.btn(!confirm_focused, p.heading, p.muted),
                    ),
                ],
                pick(c, 3, 4),
            )
        }
        PickerMode::Notice(SessionPickerNotice { kind, session_dir }) => {
            let c = iw < pick(picker.standalone, 49, 36);
            let (t, h, g) = match kind {
                CodingSessionResumeFailure::IncompatibleFormat => (
                    " Incompatible Session ",
                    "This session uses a different format and cannot be resumed directly.",
                    "Start a new session and ask Merry to read key context from:",
                ),
                CodingSessionResumeFailure::AlreadyOpen => (
                    " Session In Use ",
                    "This session is currently open in another Merry window.",
                    "Close it there to resume, or start a new session to read from:",
                ),
            };
            let mut b = vec![
                (
                    pick(c, "[New]", "n New session"),
                    P::NoticeNew,
                    p.bold(p.warning),
                ),
                (
                    pick(c, "[Back]", "Enter / Esc Back"),
                    P::NoticeBack,
                    p.fg(p.text),
                ),
            ];
            if picker.standalone {
                b.push((pick(c, "[Quit]", "q Quit"), P::NoticeQuit, p.fg(p.muted)));
            }
            let dir = format!("  {}", path_s(session_dir, w.saturating_sub(2).max(8)));
            (
                t,
                p.warning,
                72,
                13,
                vec![
                    p.lb(h, p.heading),
                    Line::from(""),
                    p.ln(g, p.muted),
                    p.ln(dir, p.accent),
                ],
                b,
                pick(c, 2, 4),
            )
        }
        _ => return None,
    };
    let pw = area
        .width
        .saturating_sub(pick(area.width < 60, 2, 4))
        .clamp(1, max_w);
    let ph = area.height.saturating_sub(2).clamp(1, max_h);
    let popup = center(area, pw, ph);
    let inner = r(
        popup.x + 2u16.min(popup.width / 2),
        popup.y + 1u16.min(popup.height / 2),
        popup.width.saturating_sub(4).clamp(1, popup.width),
        popup.height.saturating_sub(2).clamp(1, popup.height),
    );
    let [body_r, rule_r, act_r] = split(
        inner,
        false,
        [
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ],
    );
    let (_, btn_spans) = place_chips(hits, act_r, &btns, gap, p);
    if let Some(f) = frame.as_deref_mut() {
        f.render_widget(Clear, popup);
        let blk = Block::default()
            .title(title)
            .title_style(p.bold(border))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border))
            .style(p.bg());
        f.render_widget(blk, popup);
    }
    put_wrap(frame, body_r, body, p.bg());
    draw_rule(frame, rule_r, true, p);
    put(frame, act_r, Line::from(btn_spans), p.bg());
    Some(popup)
}

pub(super) fn put(
    f: &mut Option<&mut Frame<'_>>,
    area: Rect,
    text: impl Into<Text<'static>>,
    bg: Style,
) {
    if let Some(frame) = f.as_deref_mut() {
        frame.render_widget(Paragraph::new(text).style(bg), area);
    }
}

pub(super) fn put_wrap(
    f: &mut Option<&mut Frame<'_>>,
    area: Rect,
    text: impl Into<Text<'static>>,
    bg: Style,
) {
    if let Some(frame) = f.as_deref_mut() {
        frame.render_widget(
            Paragraph::new(text).style(bg).wrap(Wrap { trim: false }),
            area,
        );
    }
}

pub(super) fn place_chips(
    hits: &mut Vec<Hit>,
    area: Rect,
    items: &[Chip<'_>],
    gap: u16,
    p: Pal,
) -> (u16, Vec<Span<'static>>) {
    let (mut x, mut spans) = (area.x, Vec::new());
    for (i, (label, ptr, style)) in items.iter().enumerate() {
        let w = sw(label) as u16;
        if x.saturating_add(w) > area.right() {
            break;
        }
        if i > 0 {
            spans.push(p.gap(usize::from(gap)));
        }
        spans.push(Span::styled((*label).to_owned(), *style));
        hits.push((r(x, area.y, w, 1), ptr.clone()));
        x = x.saturating_add(w + gap);
    }
    (x.saturating_sub(pick(spans.is_empty(), 0, gap)), spans)
}

pub(super) fn push_at(spans: &mut Vec<Span<'static>>, ox: u16, tx: u16, sp: Span<'static>, p: Pal) {
    let used: usize = spans.iter().map(|s| sw(s.content.as_ref())).sum();
    spans.extend([
        p.gap(
            usize::from(tx.saturating_sub(ox))
                .saturating_sub(used)
                .max(1),
        ),
        sp,
    ]);
}

pub(super) fn pick<T>(cond: bool, a: T, b: T) -> T {
    if cond { a } else { b }
}
pub(super) fn r(x: u16, y: u16, w: u16, h: u16) -> Rect {
    Rect::new(x, y, w, h)
}
pub(super) fn sw(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}
pub(super) fn st(c: Color, bold: bool, bg: Style) -> Style {
    let s = Style::default().fg(c).patch(bg);
    if bold {
        s.add_modifier(Modifier::BOLD)
    } else {
        s
    }
}
pub(super) fn split<const N: usize>(area: Rect, horiz: bool, c: [Constraint; N]) -> [Rect; N] {
    let d = pick(horiz, Direction::Horizontal, Direction::Vertical);
    Layout::default().direction(d).constraints(c).areas(area)
}
pub(super) fn center(area: Rect, w: u16, h: u16) -> Rect {
    let (w, h) = (w.min(area.width), h.min(area.height));
    r(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    )
}
pub(super) fn dir_name(path: &Path) -> Option<String> {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}
pub(super) fn path_s(path: &Path, max_w: usize) -> String {
    trunc_path(&path.display().to_string(), max_w)
}
pub(super) fn short_id(id: &SessionId) -> String {
    let raw = id.as_str();
    pick(
        raw.len() <= 12,
        format!("#{raw}"),
        format!("#{}…", raw.chars().take(10).collect::<String>()),
    )
}
pub(super) fn trunc(text: &str, max_w: usize) -> String {
    if max_w == 0 || sw(text) <= max_w {
        return pick(max_w == 0, String::new(), text.to_owned());
    }
    let (mut out, mut used, target) = (String::new(), 0, max_w.saturating_sub(1));
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}
pub(super) fn trunc_path(path: &str, max_w: usize) -> String {
    if max_w == 0 || sw(path) <= max_w {
        return pick(max_w == 0, String::new(), path.to_owned());
    }
    let sep = pick(path.contains('\\') && !path.contains('/'), '\\', '/');
    let (mut kept, mut used) = (Vec::new(), 2);
    for seg in path.split(sep).filter(|s| !s.is_empty()).rev() {
        let add = sw(seg) + usize::from(!kept.is_empty());
        if used + add > max_w {
            break;
        }
        kept.push(seg);
        used += add;
    }
    if !kept.is_empty() {
        kept.reverse();
        return format!("…{sep}{}", kept.join(&sep.to_string()));
    }
    let (mut tail, mut used, target) = (Vec::new(), 0, max_w.saturating_sub(1));
    for ch in path.chars().rev() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > target {
            break;
        }
        tail.push(ch);
        used += w;
    }
    tail.reverse();
    format!("…{}", tail.into_iter().collect::<String>())
}
