//! Detail metadata and scrollable conversation preview renderer for the Session Picker.

use super::style::{
    Palette, render_horizontal_divider, render_scrollbar, short_session_tag, truncate_display,
    truncate_path_display,
};
use crate::tui::session_picker::{
    model::{PreviewState, SessionPickerEntry, session_display_title},
    state::SessionPickerOverlay,
    time::detail_timestamp_label,
};
use merry::SessionPreviewRole;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

/// Computes the exact maximum vertical scroll offset for the detail preview
/// pane so wheel and keyboard scrolling clamps cleanly without overshooting.
pub(super) fn detail_preview_max_scroll(
    area: Rect,
    picker: &SessionPickerOverlay,
    now_unix_ms: u128,
) -> u16 {
    if area.is_empty() {
        return 0;
    }
    let Some(entry) = picker.selected_entry() else {
        return 0;
    };
    let cross_dir = entry.metadata.workspace_root != picker.workspace_root();
    let subtitle = build_subtitle(picker, entry, now_unix_ms);
    let header_h = detail_header_height(area.height, !subtitle.is_empty(), cross_dir);
    let has_divider = area.height > header_h + 1;
    let preview_h = area
        .height
        .saturating_sub(header_h + u16::from(has_divider));
    if preview_h == 0 {
        return 0;
    }
    let content_w = area.width.saturating_sub(2).max(1);
    let wrapped_rows = estimate_preview_wrapped_lines(picker, entry, usize::from(content_w));
    wrapped_rows
        .saturating_sub(usize::from(preview_h))
        .min(usize::from(u16::MAX)) as u16
}

fn detail_header_height(area_height: u16, has_subtitle: bool, cross_dir: bool) -> u16 {
    let lines: usize = if area_height <= 9 {
        1 + usize::from(cross_dir && area_height >= 6)
    } else {
        1 + usize::from(has_subtitle) + usize::from(cross_dir)
    };
    lines.min(usize::from(area_height)) as u16
}

pub(super) fn render_detail_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    picker: &SessionPickerOverlay,
    palette: Palette,
    now_unix_ms: u128,
    show_id_tag: bool,
) {
    if area.is_empty() {
        return;
    }
    let surface = palette.surface_style();
    let Some(entry) = picker.selected_entry() else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "Select a session to inspect its preview.",
                Style::default().fg(palette.muted).patch(surface),
            )))
            .style(surface)
            .wrap(Wrap { trim: false }),
            area,
        );
        return;
    };

    let width = usize::from(area.width);
    let title = session_display_title(&entry.metadata);
    let cross_dir = entry.metadata.workspace_root != picker.workspace_root();
    let subtitle = build_subtitle(picker, entry, now_unix_ms);
    let compact_header = area.height <= 9;

    let mut header_lines = Vec::with_capacity(3);
    if compact_header {
        header_lines.push(compact_title_line(
            title, &subtitle, picker, entry, width, palette,
        ));
        if cross_dir && area.height >= 6 {
            header_lines.push(cross_dir_line(entry, width, palette));
        }
    } else {
        header_lines.push(title_header_line(
            title,
            picker,
            entry,
            width,
            show_id_tag,
            palette,
        ));
        if !subtitle.is_empty() {
            header_lines.push(Line::from(Span::styled(
                truncate_display(&subtitle, width),
                Style::default().fg(palette.muted).patch(surface),
            )));
        }
        if cross_dir {
            header_lines.push(cross_dir_line(entry, width, palette));
        }
    }

    let header_h = header_lines.len().min(usize::from(area.height)) as u16;
    let has_divider = area.height > header_h + 1;
    let divider_h = u16::from(has_divider);
    let [header_area, divider_area, preview_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_h),
            Constraint::Length(divider_h),
            Constraint::Min(0),
        ])
        .areas(area);

    frame.render_widget(Paragraph::new(header_lines).style(surface), header_area);
    if has_divider {
        render_horizontal_divider(frame, divider_area, palette);
    }
    if preview_area.is_empty() {
        return;
    }

    let preview_lines = build_preview_lines(picker, entry, palette);
    let content_w = preview_area.width.saturating_sub(2).max(1);
    let wrapped_rows = estimate_wrapped_lines(&preview_lines, usize::from(content_w));
    let viewport_rows = usize::from(preview_area.height);
    let has_scrollbar = wrapped_rows > viewport_rows && preview_area.width >= 16;
    let text_area = if has_scrollbar {
        Rect::new(
            preview_area.x,
            preview_area.y,
            preview_area.width.saturating_sub(2),
            preview_area.height,
        )
    } else {
        preview_area
    };
    let max_scroll = wrapped_rows.saturating_sub(viewport_rows);
    let clamped_scroll = usize::from(picker.preview_scroll()).min(max_scroll);

    frame.render_widget(
        Paragraph::new(preview_lines)
            .style(surface)
            .wrap(Wrap { trim: false })
            .scroll((clamped_scroll as u16, 0)),
        text_area,
    );

    if has_scrollbar {
        let bar_rect = Rect::new(
            preview_area.right().saturating_sub(1),
            preview_area.y,
            1,
            preview_area.height,
        );
        render_scrollbar(
            frame,
            bar_rect,
            clamped_scroll,
            viewport_rows,
            wrapped_rows,
            palette,
        );
    }
}

fn title_header_line(
    title: &str,
    picker: &SessionPickerOverlay,
    entry: &SessionPickerEntry,
    width: usize,
    show_id_tag: bool,
    palette: Palette,
) -> Line<'static> {
    let surface = palette.surface_style();
    let status_badge = if picker.is_current(&entry.metadata.session_id) {
        Some(("current", palette.status))
    } else if entry.in_use {
        Some(("in use", palette.warning))
    } else {
        None
    };
    let id_tag = show_id_tag.then(|| short_session_tag(&entry.metadata.session_id));
    let badge_w = status_badge.map_or(0, |(label, _)| UnicodeWidthStr::width(label) + 2);
    let id_w = id_tag
        .as_deref()
        .map_or(0, |tag| UnicodeWidthStr::width(tag) + 2);
    let show_id = id_tag.is_some() && width >= badge_w + id_w + 14;
    let reserved = badge_w + if show_id { id_w } else { 0 };
    let title_budget = width.saturating_sub(reserved).max(8);
    let title_text = truncate_display(title, title_budget);
    let title_w = UnicodeWidthStr::width(title_text.as_str());

    let mut spans = vec![Span::styled(
        title_text,
        Style::default()
            .fg(palette.heading)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    )];
    let mut used = title_w;
    if let Some((label, color)) = status_badge {
        spans.push(Span::styled("  ", surface));
        spans.push(Span::styled(
            label,
            Style::default()
                .fg(color)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ));
        used += badge_w;
    }
    if show_id && let Some(tag) = id_tag {
        let tag_w = UnicodeWidthStr::width(tag.as_str());
        let gap = width.saturating_sub(used + tag_w).max(2);
        spans.push(Span::styled(" ".repeat(gap), surface));
        spans.push(Span::styled(
            tag,
            Style::default().fg(palette.muted).patch(surface),
        ));
    }
    Line::from(spans)
}

fn compact_title_line(
    title: &str,
    subtitle: &str,
    picker: &SessionPickerOverlay,
    entry: &SessionPickerEntry,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let surface = palette.surface_style();
    let status = if picker.is_current(&entry.metadata.session_id) {
        Some(("current", palette.status))
    } else if entry.in_use {
        Some(("in use", palette.warning))
    } else {
        None
    };
    let mut spans = Vec::new();
    let sub_budget = (width / 2).min(UnicodeWidthStr::width(subtitle));
    let show_sub = !subtitle.is_empty() && width >= 36 && sub_budget > 0;
    let status_w = status.map_or(0, |(label, _)| UnicodeWidthStr::width(label) + 2);
    let title_budget = width
        .saturating_sub(status_w + if show_sub { sub_budget + 2 } else { 0 })
        .max(10);
    let title_text = truncate_display(title, title_budget);
    let mut used = UnicodeWidthStr::width(title_text.as_str());
    spans.push(Span::styled(
        title_text,
        Style::default()
            .fg(palette.heading)
            .add_modifier(Modifier::BOLD)
            .patch(surface),
    ));
    if let Some((label, color)) = status {
        spans.push(Span::styled("  ", surface));
        spans.push(Span::styled(
            label,
            Style::default()
                .fg(color)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        ));
        used += status_w;
    }
    if show_sub {
        let trimmed_sub = truncate_display(subtitle, sub_budget);
        let sub_w = UnicodeWidthStr::width(trimmed_sub.as_str());
        let gap = width.saturating_sub(used + sub_w).max(2);
        spans.push(Span::styled(" ".repeat(gap), surface));
        spans.push(Span::styled(
            trimmed_sub,
            Style::default().fg(palette.muted).patch(surface),
        ));
    }
    Line::from(spans)
}

fn cross_dir_line(entry: &SessionPickerEntry, width: usize, palette: Palette) -> Line<'static> {
    let surface = palette.surface_style();
    let path_str = entry.metadata.workspace_root.display().to_string();
    let budget = width.saturating_sub(5).max(8);
    Line::from(vec![
        Span::styled("Dir  ", Style::default().fg(palette.muted).patch(surface)),
        Span::styled(
            truncate_path_display(&path_str, budget),
            Style::default().fg(palette.accent).patch(surface),
        ),
    ])
}

fn build_subtitle(
    picker: &SessionPickerOverlay,
    entry: &SessionPickerEntry,
    now_unix_ms: u128,
) -> String {
    let mut parts = Vec::new();
    if let Some(model) = entry.metadata.model.as_deref().filter(|m| !m.is_empty()) {
        parts.push(model.to_owned());
    }
    if let Some(effort) = entry
        .metadata
        .reasoning_effort
        .as_deref()
        .filter(|e| !e.is_empty())
    {
        parts.push(effort.to_owned());
    }
    if entry.metadata.headless {
        parts.push("CLI".to_owned());
    }
    let ts = detail_timestamp_label(entry.metadata.last_active_at_unix_ms, now_unix_ms);
    if ts != "-" {
        parts.push(ts);
    }
    if let Some(PreviewState::Loaded(preview)) = picker.preview_for(&entry.metadata.session_id)
        && preview.compatible
    {
        let word = if preview.turn_count == 1 {
            "turn"
        } else {
            "turns"
        };
        parts.push(format!("{} {word}", preview.turn_count));
    }
    parts.join(" · ")
}

fn build_preview_lines(
    picker: &SessionPickerOverlay,
    entry: &SessionPickerEntry,
    palette: Palette,
) -> Vec<Line<'static>> {
    let surface = palette.surface_style();
    match picker.preview_for(&entry.metadata.session_id) {
        None | Some(PreviewState::Loading) => vec![Line::from(Span::styled(
            "Loading preview…",
            Style::default().fg(palette.muted).patch(surface),
        ))],
        Some(PreviewState::Unavailable(reason)) => vec![Line::from(Span::styled(
            format!("Preview unavailable: {reason}"),
            Style::default().fg(palette.muted).patch(surface),
        ))],
        Some(PreviewState::Loaded(preview)) => {
            if !preview.compatible {
                return vec![Line::from(Span::styled(
                    "Incompatible legacy format; cannot be resumed directly.",
                    Style::default().fg(palette.warning).patch(surface),
                ))];
            }
            if preview.messages.is_empty() {
                return vec![Line::from(Span::styled(
                    "No conversation messages recorded yet.",
                    Style::default().fg(palette.muted).patch(surface),
                ))];
            }
            let mut lines = Vec::with_capacity(preview.messages.len() * 2);
            for (index, message) in preview.messages.iter().enumerate() {
                if index > 0 {
                    lines.push(Line::from(""));
                }
                let (speaker, speaker_color) = match message.role {
                    SessionPreviewRole::User => ("You: ", palette.accent),
                    SessionPreviewRole::Assistant => ("Merry: ", palette.status),
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        speaker,
                        Style::default()
                            .fg(speaker_color)
                            .add_modifier(Modifier::BOLD)
                            .patch(surface),
                    ),
                    Span::styled(
                        message.excerpt.clone(),
                        Style::default().fg(palette.text).patch(surface),
                    ),
                ]));
            }
            lines
        }
    }
}

fn estimate_preview_wrapped_lines(
    picker: &SessionPickerOverlay,
    entry: &SessionPickerEntry,
    width: usize,
) -> usize {
    let width = width.max(1);
    match picker.preview_for(&entry.metadata.session_id) {
        None | Some(PreviewState::Loading) => UnicodeWidthStr::width("Loading preview…")
            .max(1)
            .div_ceil(width),
        Some(PreviewState::Unavailable(reason)) => {
            (UnicodeWidthStr::width("Preview unavailable: ")
                + UnicodeWidthStr::width(reason.as_str()))
            .max(1)
            .div_ceil(width)
        }
        Some(PreviewState::Loaded(preview)) => {
            if !preview.compatible {
                return UnicodeWidthStr::width(
                    "Incompatible legacy format; cannot be resumed directly.",
                )
                .max(1)
                .div_ceil(width);
            }
            if preview.messages.is_empty() {
                return UnicodeWidthStr::width("No conversation messages recorded yet.")
                    .max(1)
                    .div_ceil(width);
            }
            let mut total = 0usize;
            for (index, message) in preview.messages.iter().enumerate() {
                if index > 0 {
                    total += 1;
                }
                let speaker_w = match message.role {
                    SessionPreviewRole::User => UnicodeWidthStr::width("You: "),
                    SessionPreviewRole::Assistant => UnicodeWidthStr::width("Merry: "),
                };
                let line_w = speaker_w + UnicodeWidthStr::width(message.excerpt.as_str());
                total += line_w.max(1).div_ceil(width);
            }
            total
        }
    }
}

fn estimate_wrapped_lines(lines: &[Line<'_>], width: usize) -> usize {
    let width = width.max(1);
    lines
        .iter()
        .map(|line| {
            let line_w: usize = line
                .spans
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum();
            line_w.max(1).div_ceil(width)
        })
        .sum()
}
