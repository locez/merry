//! Right-pane metadata and conversation preview renderer for the Session Picker.

use super::style::{Palette, detail_kv_line, truncate_display};
use crate::tui::session_picker::{
    model::{PreviewState, SessionPickerEntry, session_display_title},
    state::SessionPickerOverlay,
    time::detail_timestamp_label,
};
use merry::SessionPreviewRole;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};

pub(super) fn render_detail_pane(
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
    let Some(entry) = picker.selected_entry() else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "Select a session to inspect its details and conversation preview.",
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
    let rule = "─".repeat(width);
    let model = entry.metadata.model.as_deref().unwrap_or("-");
    let effort = entry.metadata.reasoning_effort.as_deref().unwrap_or("-");
    let origin = if entry.metadata.headless {
        "headless"
    } else {
        "TUI"
    };
    let status_span = if picker.is_current(&entry.metadata.session_id) {
        Span::styled(
            "Current session",
            Style::default()
                .fg(palette.status)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        )
    } else if entry.in_use {
        Span::styled(
            "Open in another Merry window",
            Style::default()
                .fg(palette.warning)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        )
    } else {
        Span::styled(
            "Ready to resume",
            Style::default().fg(palette.text).patch(surface),
        )
    };

    let mut lines = vec![
        Line::from(Span::styled(
            truncate_display(title, width),
            Style::default()
                .fg(palette.heading)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        )),
        Line::from(Span::styled(
            rule,
            Style::default().fg(palette.border).patch(surface),
        )),
        detail_kv_line(
            "Session",
            entry.metadata.session_id.as_str(),
            palette.text,
            palette,
            width,
        ),
        detail_kv_line(
            "Dir",
            &entry.metadata.workspace_root.display().to_string(),
            palette.text,
            palette,
            width,
        ),
        detail_kv_line(
            "Active",
            &detail_timestamp_label(entry.metadata.last_active_at_unix_ms, now_unix_ms),
            palette.text,
            palette,
            width,
        ),
        detail_kv_line(
            "Model",
            &format!("{model} · {effort} · {origin}"),
            palette.accent,
            palette,
            width,
        ),
        Line::from(vec![
            Span::styled(
                format!("{:<9} ", "Status"),
                Style::default().fg(palette.muted).patch(surface),
            ),
            status_span,
        ]),
        Line::from(""),
    ];

    append_preview_lines(&mut lines, picker, entry, palette);

    frame.render_widget(
        Paragraph::new(lines)
            .style(surface)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn append_preview_lines(
    lines: &mut Vec<Line<'static>>,
    picker: &SessionPickerOverlay,
    entry: &SessionPickerEntry,
    palette: Palette,
) {
    let surface = palette.surface_style();
    match picker.preview_for(&entry.metadata.session_id) {
        None | Some(PreviewState::Loading) => {
            lines.push(Line::from(Span::styled(
                "Preview",
                Style::default()
                    .fg(palette.heading)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            )));
            lines.push(Line::from(Span::styled(
                "Loading preview…",
                Style::default().fg(palette.muted).patch(surface),
            )));
        }
        Some(PreviewState::Unavailable(reason)) => {
            lines.push(Line::from(Span::styled(
                "Preview",
                Style::default()
                    .fg(palette.heading)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            )));
            lines.push(Line::from(Span::styled(
                format!("Unavailable: {reason}"),
                Style::default().fg(palette.muted).patch(surface),
            )));
        }
        Some(PreviewState::Loaded(preview)) => {
            if !preview.compatible {
                lines.push(Line::from(Span::styled(
                    "Preview",
                    Style::default()
                        .fg(palette.warning)
                        .add_modifier(Modifier::BOLD)
                        .patch(surface),
                )));
                lines.push(Line::from(Span::styled(
                    "Incompatible legacy format; cannot be resumed directly.",
                    Style::default().fg(palette.warning).patch(surface),
                )));
                return;
            }
            let turn_word = if preview.turn_count == 1 {
                "turn"
            } else {
                "turns"
            };
            lines.push(Line::from(Span::styled(
                format!("Preview ({} {turn_word})", preview.turn_count),
                Style::default()
                    .fg(palette.heading)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            )));
            if preview.messages.is_empty() {
                lines.push(Line::from(Span::styled(
                    "No conversation messages recorded yet.",
                    Style::default().fg(palette.muted).patch(surface),
                )));
            } else {
                for message in &preview.messages {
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
            }
        }
    }
}
