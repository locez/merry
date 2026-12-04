//! Child confirmation and notice modal renderers and hit rectangles for the Session Picker.

use super::style::{
    Palette, centered_rect, detail_kv_line, inset_rect, render_horizontal_divider,
    truncate_path_display,
};
use crate::tui::session_picker::model::SessionPickerNotice;
use merry::{coding::CodingSessionResumeFailure, events::SessionId};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};
use std::path::Path;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy)]
pub(super) struct ConfirmDeleteRects {
    pub(super) popup: Rect,
    pub(super) body: Rect,
    pub(super) rule: Rect,
    pub(super) actions: Rect,
    pub(super) cancel: Rect,
    pub(super) delete: Rect,
    pub(super) compact: bool,
}

pub(super) fn confirm_delete_rects(area: Rect) -> ConfirmDeleteRects {
    let popup = centered_rect(area, 68, 12);
    let inner = inset_rect(popup, 2, 1);
    let [body, rule, actions] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
    let compact = actions.width < 34;
    let (cancel_label, delete_label, gap) = if compact {
        ("[Cancel]", "[Delete]", 3u16)
    } else {
        ("[Cancel (Esc)]", "[Delete (Enter)]", 4u16)
    };
    let cancel_w = UnicodeWidthStr::width(cancel_label) as u16;
    let delete_w = UnicodeWidthStr::width(delete_label) as u16;
    let cancel = Rect::new(actions.x, actions.y, cancel_w.min(actions.width), 1);
    let delete_x = actions.x.saturating_add(cancel_w + gap);
    let delete = Rect::new(
        delete_x,
        actions.y,
        delete_w.min(actions.right().saturating_sub(delete_x)),
        1,
    );
    ConfirmDeleteRects {
        popup,
        body,
        rule,
        actions,
        cancel,
        delete,
        compact,
    }
}

pub(super) fn render_confirm_delete_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    session_id: &SessionId,
    title: &str,
    meta_summary: &str,
    confirm_focused: bool,
    palette: Palette,
) {
    let rects = confirm_delete_rects(area);
    let surface = palette.surface_style();
    frame.render_widget(Clear, rects.popup);
    let block = Block::default()
        .title(" Delete Session ")
        .title_style(
            Style::default()
                .fg(palette.error)
                .add_modifier(Modifier::BOLD),
        )
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.error))
        .style(surface);
    frame.render_widget(block, rects.popup);

    let width = usize::from(rects.body.width);
    let lines = vec![
        Line::from(Span::styled(
            "Permanently delete this session and its local history?",
            Style::default()
                .fg(palette.heading)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        )),
        Line::from(""),
        detail_kv_line("Title", title, palette.text, palette, width),
        detail_kv_line(
            "Session",
            session_id.as_str(),
            palette.accent,
            palette,
            width,
        ),
        detail_kv_line("Info", meta_summary, palette.muted, palette, width),
        Line::from(Span::styled(
            "This cannot be undone.",
            Style::default().fg(palette.warning).patch(surface),
        )),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .style(surface)
            .wrap(Wrap { trim: false }),
        rects.body,
    );
    render_horizontal_divider(frame, rects.rule, palette);

    let cancel_style = if !confirm_focused {
        Style::default()
            .fg(palette.heading)
            .bg(palette.selection_bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.muted).patch(surface)
    };
    let delete_style = if confirm_focused {
        Style::default()
            .fg(palette.error)
            .bg(palette.selection_bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.error).patch(surface)
    };
    let (cancel_label, delete_label, gap) = if rects.compact {
        ("[Cancel]", "[Delete]", "   ")
    } else {
        ("[Cancel (Esc)]", "[Delete (Enter)]", "    ")
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(cancel_label, cancel_style),
            Span::styled(gap, surface),
            Span::styled(delete_label, delete_style),
        ]))
        .style(surface),
        rects.actions,
    );
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ConfirmSwitchRects {
    pub(super) popup: Rect,
    pub(super) body: Rect,
    pub(super) rule: Rect,
    pub(super) actions: Rect,
    pub(super) accept: Rect,
    pub(super) cancel: Rect,
    pub(super) compact: bool,
}

pub(super) fn confirm_switch_rects(area: Rect) -> ConfirmSwitchRects {
    let popup = centered_rect(area, 74, 13);
    let inner = inset_rect(popup, 2, 1);
    let [body, rule, actions] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
    let compact = actions.width < 43;
    let (accept_label, cancel_label, gap) = if compact {
        ("[Switch]", "[Cancel]", 3u16)
    } else {
        ("[Switch & Resume (Enter)]", "[Cancel (Esc)]", 4u16)
    };
    let accept_w = UnicodeWidthStr::width(accept_label) as u16;
    let cancel_w = UnicodeWidthStr::width(cancel_label) as u16;
    let accept = Rect::new(actions.x, actions.y, accept_w.min(actions.width), 1);
    let cancel_x = actions.x.saturating_add(accept_w + gap);
    let cancel = Rect::new(
        cancel_x,
        actions.y,
        cancel_w.min(actions.right().saturating_sub(cancel_x)),
        1,
    );
    ConfirmSwitchRects {
        popup,
        body,
        rule,
        actions,
        accept,
        cancel,
        compact,
    }
}

pub(super) struct SwitchModalProps<'a> {
    pub(super) from_dir: &'a Path,
    pub(super) to_dir: &'a Path,
    pub(super) title: &'a str,
    pub(super) session_id: &'a SessionId,
    pub(super) confirm_focused: bool,
}

pub(super) fn render_confirm_switch_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    props: SwitchModalProps<'_>,
    palette: Palette,
) {
    let SwitchModalProps {
        from_dir,
        to_dir,
        title,
        session_id,
        confirm_focused,
    } = props;
    let rects = confirm_switch_rects(area);
    let surface = palette.surface_style();
    frame.render_widget(Clear, rects.popup);
    let block = Block::default()
        .title(" Switch Directory & Resume ")
        .title_style(
            Style::default()
                .fg(palette.focus)
                .add_modifier(Modifier::BOLD),
        )
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.focus))
        .style(surface);
    frame.render_widget(block, rects.popup);

    let width = usize::from(rects.body.width);
    let path_budget = width.saturating_sub(10).max(8);
    let from_text = truncate_path_display(&from_dir.display().to_string(), path_budget);
    let to_text = truncate_path_display(&to_dir.display().to_string(), path_budget);
    let lines = vec![
        Line::from(Span::styled(
            if rects.compact {
                "Open this session in its directory?"
            } else {
                "This session belongs to another directory. Switch workspace and resume?"
            },
            Style::default()
                .fg(palette.heading)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        )),
        Line::from(""),
        detail_kv_line("From", &from_text, palette.muted, palette, width),
        detail_kv_line("To", &to_text, palette.accent, palette, width),
        detail_kv_line("Title", title, palette.text, palette, width),
        detail_kv_line(
            "Session",
            session_id.as_str(),
            palette.muted,
            palette,
            width,
        ),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .style(surface)
            .wrap(Wrap { trim: false }),
        rects.body,
    );
    render_horizontal_divider(frame, rects.rule, palette);

    let accept_style = if confirm_focused {
        Style::default()
            .fg(palette.heading)
            .bg(palette.selection_bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.accent).patch(surface)
    };
    let cancel_style = if !confirm_focused {
        Style::default()
            .fg(palette.heading)
            .bg(palette.selection_bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.muted).patch(surface)
    };
    let (accept_label, cancel_label, gap) = if rects.compact {
        ("[Switch]", "[Cancel]", "   ")
    } else {
        ("[Switch & Resume (Enter)]", "[Cancel (Esc)]", "    ")
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(accept_label, accept_style),
            Span::styled(gap, surface),
            Span::styled(cancel_label, cancel_style),
        ]))
        .style(surface),
        rects.actions,
    );
}

#[derive(Debug, Clone, Copy)]
pub(super) struct NoticeModalRects {
    pub(super) popup: Rect,
    pub(super) body: Rect,
    pub(super) rule: Rect,
    pub(super) actions: Rect,
    pub(super) new_btn: Rect,
    pub(super) back_btn: Rect,
    pub(super) quit_btn: Option<Rect>,
    pub(super) compact: bool,
}

pub(super) fn notice_modal_rects(area: Rect, standalone: bool) -> NoticeModalRects {
    let popup = centered_rect(area, 72, 13);
    let inner = inset_rect(popup, 2, 1);
    let [body, rule, actions] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
    let wide_needed = if standalone { 49 } else { 36 };
    let compact = actions.width < wide_needed;
    let (new_w, sep_w, back_w, quit_w) = if compact {
        (
            UnicodeWidthStr::width("[New]") as u16,
            2u16,
            UnicodeWidthStr::width("[Back]") as u16,
            UnicodeWidthStr::width("[Quit]") as u16,
        )
    } else {
        (
            UnicodeWidthStr::width("n New session") as u16,
            UnicodeWidthStr::width("   ·   ") as u16,
            UnicodeWidthStr::width("Enter / Esc Back") as u16,
            UnicodeWidthStr::width("q Quit") as u16,
        )
    };
    let new_btn = Rect::new(actions.x, actions.y, new_w.min(actions.width), 1);
    let back_x = actions.x.saturating_add(new_w + sep_w);
    let back_btn = Rect::new(
        back_x,
        actions.y,
        back_w.min(actions.right().saturating_sub(back_x)),
        1,
    );
    let quit_btn = standalone.then(|| {
        let quit_x = back_x.saturating_add(back_w + sep_w);
        Rect::new(
            quit_x,
            actions.y,
            quit_w.min(actions.right().saturating_sub(quit_x)),
            1,
        )
    });
    NoticeModalRects {
        popup,
        body,
        rule,
        actions,
        new_btn,
        back_btn,
        quit_btn,
        compact,
    }
}

pub(super) fn render_notice_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    notice: &SessionPickerNotice,
    standalone: bool,
    palette: Palette,
) {
    let rects = notice_modal_rects(area, standalone);
    let surface = palette.surface_style();
    let (title, headline, guidance) = match notice.kind {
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

    frame.render_widget(Clear, rects.popup);
    let block = Block::default()
        .title(title)
        .title_style(
            Style::default()
                .fg(palette.warning)
                .add_modifier(Modifier::BOLD),
        )
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.warning))
        .style(surface);
    frame.render_widget(block, rects.popup);

    let path_budget = usize::from(rects.body.width).saturating_sub(2).max(8);
    let path_display =
        truncate_path_display(&notice.session_dir.display().to_string(), path_budget);
    let lines = vec![
        Line::from(Span::styled(
            headline,
            Style::default()
                .fg(palette.heading)
                .add_modifier(Modifier::BOLD)
                .patch(surface),
        )),
        Line::from(""),
        Line::from(Span::styled(
            guidance,
            Style::default().fg(palette.muted).patch(surface),
        )),
        Line::from(Span::styled(
            format!("  {path_display}"),
            Style::default().fg(palette.accent).patch(surface),
        )),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .style(surface)
            .wrap(Wrap { trim: false }),
        rects.body,
    );
    render_horizontal_divider(frame, rects.rule, palette);

    let action_spans = if rects.compact {
        let mut spans = vec![
            Span::styled(
                "[New]",
                Style::default()
                    .fg(palette.warning)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled("  ", surface),
            Span::styled("[Back]", Style::default().fg(palette.text).patch(surface)),
        ];
        if standalone {
            spans.push(Span::styled("  ", surface));
            spans.push(Span::styled(
                "[Quit]",
                Style::default().fg(palette.muted).patch(surface),
            ));
        }
        spans
    } else {
        let mut spans = vec![
            Span::styled(
                "n",
                Style::default()
                    .fg(palette.warning)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(
                " New session",
                Style::default().fg(palette.text).patch(surface),
            ),
            Span::styled("   ·   ", Style::default().fg(palette.muted).patch(surface)),
            Span::styled(
                "Enter / Esc",
                Style::default()
                    .fg(palette.warning)
                    .add_modifier(Modifier::BOLD)
                    .patch(surface),
            ),
            Span::styled(" Back", Style::default().fg(palette.text).patch(surface)),
        ];
        if standalone {
            spans.extend([
                Span::styled("   ·   ", Style::default().fg(palette.muted).patch(surface)),
                Span::styled(
                    "q",
                    Style::default()
                        .fg(palette.warning)
                        .add_modifier(Modifier::BOLD)
                        .patch(surface),
                ),
                Span::styled(" Quit", Style::default().fg(palette.text).patch(surface)),
            ]);
        }
        spans
    };
    frame.render_widget(
        Paragraph::new(Line::from(action_spans)).style(surface),
        rects.actions,
    );
}
