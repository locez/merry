//! Theme palette and shared pure geometry/divider helpers for Session Picker renderers.

use crate::tui::theme::{SemanticColor, TuiTheme};
use merry::events::SessionId;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy)]
pub(super) struct Palette {
    pub(super) surface: Color,
    pub(super) focus: Color,
    pub(super) border: Color,
    pub(super) text: Color,
    pub(super) heading: Color,
    pub(super) muted: Color,
    pub(super) accent: Color,
    pub(super) status: Color,
    pub(super) warning: Color,
    pub(super) error: Color,
    pub(super) selection_bg: Color,
}

impl Palette {
    pub(super) fn from_theme(theme: &TuiTheme) -> Self {
        Self {
            surface: theme
                .color(SemanticColor::Surface)
                .unwrap_or(Color::Rgb(36, 32, 41)),
            focus: theme
                .color(SemanticColor::BorderFocus)
                .or_else(|| theme.color(SemanticColor::Focus))
                .unwrap_or(Color::LightMagenta),
            border: theme
                .color(SemanticColor::Border)
                .unwrap_or(Color::DarkGray),
            text: theme
                .color(SemanticColor::Assistant)
                .unwrap_or(Color::White),
            heading: theme
                .color(SemanticColor::Heading)
                .or_else(|| theme.color(SemanticColor::Assistant))
                .unwrap_or(Color::White),
            muted: theme.color(SemanticColor::Muted).unwrap_or(Color::DarkGray),
            accent: theme
                .color(SemanticColor::ToolKeyword)
                .unwrap_or(Color::LightCyan),
            status: theme
                .color(SemanticColor::Status)
                .unwrap_or(Color::LightMagenta),
            warning: theme
                .color(SemanticColor::Warning)
                .unwrap_or(Color::LightYellow),
            error: theme.color(SemanticColor::Error).unwrap_or(Color::LightRed),
            selection_bg: theme
                .color(SemanticColor::SelectionBackground)
                .unwrap_or(Color::Rgb(54, 26, 58)),
        }
    }

    pub(super) fn surface_style(self) -> Style {
        Style::default().bg(self.surface)
    }
}

pub(super) fn detail_kv_line(
    label: &str,
    value: &str,
    value_color: Color,
    palette: Palette,
    width: usize,
) -> Line<'static> {
    let surface = palette.surface_style();
    let value_budget = width.saturating_sub(10).max(8);
    Line::from(vec![
        Span::styled(
            format!("{label:<9} "),
            Style::default().fg(palette.muted).patch(surface),
        ),
        Span::styled(
            truncate_display(value, value_budget),
            Style::default().fg(value_color).patch(surface),
        ),
    ])
}

pub(super) fn render_horizontal_divider(frame: &mut Frame<'_>, area: Rect, palette: Palette) {
    if area.is_empty() {
        return;
    }
    let rule = "─".repeat(usize::from(area.width));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            rule,
            Style::default()
                .fg(palette.border)
                .patch(palette.surface_style()),
        ))),
        area,
    );
}

pub(super) fn render_vertical_divider(frame: &mut Frame<'_>, area: Rect, palette: Palette) {
    if area.is_empty() {
        return;
    }
    let style = Style::default()
        .fg(palette.border)
        .patch(palette.surface_style());
    let lines: Vec<Line<'static>> = (0..area.height).map(|_| Line::styled("│", style)).collect();
    frame.render_widget(Paragraph::new(lines), area);
}

pub(super) fn inset_rect(area: Rect, horizontal: u16, vertical: u16) -> Rect {
    let x = area.x.saturating_add(horizontal.min(area.width / 2));
    let y = area.y.saturating_add(vertical.min(area.height / 2));
    let width = area
        .width
        .saturating_sub(horizontal.saturating_mul(2))
        .max(1)
        .min(area.width);
    let height = area
        .height
        .saturating_sub(vertical.saturating_mul(2))
        .max(1)
        .min(area.height);
    Rect::new(x, y, width, height)
}

pub(super) fn centered_rect(area: Rect, max_width: u16, max_height: u16) -> Rect {
    let h_margin = if area.width < 60 { 2 } else { 4 };
    let width = area
        .width
        .saturating_sub(h_margin)
        .clamp(1, max_width)
        .min(area.width);
    let height = area
        .height
        .saturating_sub(2)
        .clamp(1, max_height)
        .min(area.height);
    let x = area.x.saturating_add(area.width.saturating_sub(width) / 2);
    let y = area
        .y
        .saturating_add(area.height.saturating_sub(height) / 2);
    Rect::new(x, y, width, height)
}

/// Renders a subtle 1-column vertical scrollbar (`│` track + `┃` thumb) when
/// `total_len > viewport_len`.
pub(super) fn render_scrollbar(
    frame: &mut Frame<'_>,
    area: Rect,
    scroll_offset: usize,
    viewport_len: usize,
    total_len: usize,
    palette: Palette,
) {
    if area.is_empty() || viewport_len == 0 || total_len <= viewport_len {
        return;
    }
    let track_h = usize::from(area.height);
    let thumb_h = ((viewport_len * track_h) / total_len).clamp(1, track_h);
    let max_scroll = total_len.saturating_sub(viewport_len).max(1);
    let clamped_scroll = scroll_offset.min(max_scroll);
    let max_thumb_top = track_h.saturating_sub(thumb_h);
    let thumb_top = (clamped_scroll * max_thumb_top) / max_scroll;
    let thumb_bottom = thumb_top + thumb_h;

    let surface = palette.surface_style();
    let track_style = Style::default().fg(palette.border).patch(surface);
    let thumb_style = Style::default().fg(palette.focus).patch(surface);
    let lines: Vec<Line<'static>> = (0..track_h)
        .map(|row| {
            if row >= thumb_top && row < thumb_bottom {
                Line::styled("┃", thumb_style)
            } else {
                Line::styled("│", track_style)
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

pub(super) fn short_session_tag(session_id: &SessionId) -> String {
    let raw = session_id.as_str();
    if raw.len() <= 12 {
        format!("#{raw}")
    } else {
        let prefix: String = raw.chars().take(10).collect();
        format!("#{prefix}…")
    }
}

pub(super) fn truncate_display(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let target = max_width.saturating_sub(1);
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

/// Truncates a filesystem path while preserving the trailing directory/file
/// components (e.g. `…/rust/merry`) so narrow viewports keep the recognizable
/// project name visible.
pub(super) fn truncate_path_display(path: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(path) <= max_width {
        return path.to_owned();
    }
    let sep = if path.contains('\\') && !path.contains('/') {
        '\\'
    } else {
        '/'
    };
    let segments: Vec<&str> = path.split(sep).filter(|seg| !seg.is_empty()).collect();
    if !segments.is_empty() {
        let mut kept: Vec<&str> = Vec::new();
        let prefix_w = 2usize; // "…/"
        let mut used = prefix_w;
        for &seg in segments.iter().rev() {
            let seg_w = UnicodeWidthStr::width(seg);
            let sep_w = usize::from(!kept.is_empty());
            if used + sep_w + seg_w <= max_width {
                kept.push(seg);
                used += sep_w + seg_w;
            } else {
                break;
            }
        }
        if !kept.is_empty() {
            kept.reverse();
            return format!("…{sep}{}", kept.join(&sep.to_string()));
        }
    }
    // Single segment exceeds max_width: keep trailing characters with leading `…`.
    let target = max_width.saturating_sub(1);
    let mut tail: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in path.chars().rev() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > target {
            break;
        }
        tail.push(ch);
        used += w;
    }
    tail.reverse();
    let suffix: String = tail.into_iter().collect();
    format!("…{suffix}")
}
