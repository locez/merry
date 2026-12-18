//! Widget rendering for the command details modal, history rail, and split stream panes.

use super::layout::{
    FooterChipAction, OutputPanes, PaneRects, build_layout, footer_actions, history_scroll_offset,
    regions, split_detail_area,
};
use super::{CommandDetails, DetailsOutput, HistoryPlace, StreamPane, finished_command_indices};
use crate::tui::{
    click_target::truncate_columns,
    keymap::KeyAction,
    modal_frame::{
        master_detail::{SELECTION_ACCENT, SELECTION_INACTIVE, render_back_bar},
        modal_surface_style, render_divider, render_modal_frame, render_vertical_divider,
    },
    state::{CommandFailure, CommandView, TimelineItem, TuiState},
    text_wrap::semantic_style,
    theme::SemanticColor,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use std::borrow::Cow;
use unicode_width::UnicodeWidthStr;

pub(crate) fn render_details(frame: &mut Frame<'_>, state: &TuiState, details: &CommandDetails) {
    let layout_regions = regions(frame.area(), state, details);
    if layout_regions.modal.inner.is_empty() {
        return;
    }

    let place = HistoryPlace::resolve(state, details.timeline_index);
    let border_slot = border_color_for_view(&details.view);
    let modal_title = details_modal_title(&details.view, place);
    render_modal_frame(
        frame,
        state,
        layout_regions.modal,
        &modal_title,
        border_slot,
        true,
    );

    if let Some(list_area) = layout_regions.compact_list {
        render_history_rail(frame, state, place, list_area);
        if let Some(divider) = layout_regions.footer_divider {
            render_divider(frame, state, divider);
        }
        frame.render_widget(
            layout_regions.hints.style(modal_surface_style(state)),
            layout_regions.hints_rect,
        );
        return;
    }

    if let Some(rail) = layout_regions.history_rail {
        render_history_rail(frame, state, place, rail);
    }
    if let Some(divider) = layout_regions.rail_divider {
        render_vertical_divider(frame, state, divider);
    }
    if let Some(back_bar) = layout_regions.compact_back_bar {
        render_back_bar(
            frame,
            state,
            &format!("Command {}", place.label()),
            back_bar,
        );
    }

    if !layout_regions.detail_area.is_empty() {
        let code_theme = state.code_theme();
        let layout = details
            .layout
            .as_ref()
            .filter(|layout| {
                layout.width == layout_regions.detail_area.width && layout.code_theme == code_theme
            })
            .map_or_else(
                || {
                    Cow::Owned(build_layout(
                        state,
                        details,
                        layout_regions.detail_area.width,
                    ))
                },
                Cow::Borrowed,
            );

        let split = split_detail_area(
            layout_regions.detail_area,
            layout.header_lines.len(),
            &details.output,
        );

        if !split.header.is_empty() {
            let header_visible = layout
                .header_lines
                .iter()
                .take(usize::from(split.header.height))
                .cloned()
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(header_visible), split.header);
        }

        match split.output {
            OutputPanes::Single { divider, body } => {
                if let Some(div) = divider {
                    frame.render_widget(
                        Paragraph::new(section_rule(
                            state,
                            None,
                            None,
                            SemanticColor::Muted,
                            div.width,
                        )),
                        div,
                    );
                }
                render_scrollable_lines(frame, &layout.stdout_lines, details.stdout_scroll, body);
            }
            OutputPanes::Process {
                stdout,
                stderr,
                stdout_has_body,
                stderr_has_body,
            } => {
                let split_active = stdout_has_body && stderr_has_body;
                render_stream_pane(
                    frame,
                    state,
                    "stdout",
                    SemanticColor::ToolKeyword,
                    stdout,
                    stdout_has_body,
                    split_active && details.active_pane == StreamPane::Stdout,
                    &layout.stdout_lines,
                    details.stdout_scroll,
                );
                render_stream_pane(
                    frame,
                    state,
                    "stderr",
                    SemanticColor::Error,
                    stderr,
                    stderr_has_body,
                    split_active && details.active_pane == StreamPane::Stderr,
                    &layout.stderr_lines,
                    details.stderr_scroll,
                );
            }
        }
    }

    if let Some(divider) = layout_regions.footer_divider {
        render_divider(frame, state, divider);
    }
    if let Some(chips_rect) = layout_regions.chips_row {
        render_footer_chips(frame, state, details, place, chips_rect);
    }
    frame.render_widget(
        layout_regions.hints.style(modal_surface_style(state)),
        layout_regions.hints_rect,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_stream_pane(
    frame: &mut Frame<'_>,
    state: &TuiState,
    label: &str,
    accent: SemanticColor,
    pane: PaneRects,
    has_body: bool,
    focused: bool,
    lines: &[Line<'static>],
    scroll: usize,
) {
    if pane.full.is_empty() {
        return;
    }
    if !has_body {
        let rule = section_rule(
            state,
            Some(label),
            Some("(empty)"),
            SemanticColor::Muted,
            pane.header.width,
        );
        frame.render_widget(Paragraph::new(rule), pane.header);
        return;
    }

    let max_scroll = lines.len().saturating_sub(usize::from(pane.body.height));
    let clamped = scroll.min(max_scroll);
    let count_label = if lines.len() == 1 {
        "1 line".to_owned()
    } else {
        format!("{} lines", lines.len())
    };
    let meta = if let Some(pct) = clamped.saturating_mul(100).checked_div(max_scroll) {
        let pos = if clamped == 0 {
            "Top".to_owned()
        } else if clamped >= max_scroll {
            "End".to_owned()
        } else {
            format!("{pct}%")
        };
        format!("{count_label} · {pos}")
    } else {
        count_label
    };
    let title_label = if focused {
        format!("▸ {label}")
    } else {
        label.to_owned()
    };
    let header_line = section_rule(
        state,
        Some(&title_label),
        Some(&meta),
        accent,
        pane.header.width,
    );
    frame.render_widget(Paragraph::new(header_line), pane.header);
    render_scrollable_lines(frame, lines, clamped, pane.body);
}

fn render_scrollable_lines(
    frame: &mut Frame<'_>,
    lines: &[Line<'static>],
    scroll: usize,
    body: Rect,
) {
    if body.is_empty() {
        return;
    }
    let max_scroll = lines.len().saturating_sub(usize::from(body.height));
    let visible = lines
        .iter()
        .skip(scroll.min(max_scroll))
        .take(usize::from(body.height))
        .cloned()
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(visible), body);
}

fn border_color_for_view(view: &CommandView) -> SemanticColor {
    match view {
        CommandView::Finished {
            exit_code, failure, ..
        } => {
            if *failure == Some(CommandFailure::Failed) || exit_code.is_some_and(|code| code != 0) {
                SemanticColor::Error
            } else if *failure == Some(CommandFailure::Cancelled) {
                SemanticColor::Warning
            } else {
                SemanticColor::Focus
            }
        }
        CommandView::Running { .. } => SemanticColor::Focus,
    }
}

fn details_modal_title(view: &CommandView, place: HistoryPlace) -> String {
    let base = format!("Command {}", place.label());
    let CommandView::Finished {
        exit_code,
        failure,
        elapsed,
        ..
    } = view
    else {
        return base;
    };
    let badge = match failure {
        Some(CommandFailure::Cancelled) => "CANCELLED".to_owned(),
        Some(CommandFailure::Failed) => {
            exit_code.map_or_else(|| "FAILED".to_owned(), |code| format!("EXIT {code}"))
        }
        None => match exit_code {
            Some(0) => "EXIT 0".to_owned(),
            Some(code) => format!("EXIT {code}"),
            None => "DONE".to_owned(),
        },
    };
    if let Some(elapsed) = elapsed {
        format!("{base} · [{badge}] · {:.1}s", elapsed.as_secs_f64())
    } else {
        format!("{base} · [{badge}]")
    }
}

fn render_history_rail(frame: &mut Frame<'_>, state: &TuiState, place: HistoryPlace, rail: Rect) {
    if rail.height == 0 || rail.width == 0 {
        return;
    }
    let indices = finished_command_indices(state);
    let mut lines = Vec::with_capacity(usize::from(rail.height));
    lines.push(Line::from(vec![
        Span::styled(
            "HISTORY",
            semantic_style(state, SemanticColor::ToolKeyword).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" ({})", place.label()),
            semantic_style(state, SemanticColor::Muted),
        ),
    ]));

    let visible_rows = usize::from(rail.height.saturating_sub(1));
    if visible_rows > 0 && !indices.is_empty() {
        let scroll = place.rail_index().map_or(0, |current| {
            history_scroll_offset(current, indices.len(), visible_rows)
        });
        let row_width = usize::from(rail.width);

        for (offset, timeline_index) in indices.iter().skip(scroll).take(visible_rows).enumerate() {
            let pos = scroll + offset;
            let selected = place.rail_index() == Some(pos);
            let Some(TimelineItem::Command { view }) = state.timeline().get(*timeline_index) else {
                continue;
            };
            lines.push(history_row_line(state, pos + 1, view, selected, row_width));
        }
    }

    frame.render_widget(Paragraph::new(lines), rail);
}

fn history_row_line(
    state: &TuiState,
    ordinal: usize,
    view: &CommandView,
    selected: bool,
    row_width: usize,
) -> Line<'static> {
    let (label, icon, icon_color) = match view {
        CommandView::Finished {
            detail,
            command,
            exit_code,
            failure,
            ..
        } => {
            let raw = if command.is_empty() {
                detail.as_str()
            } else {
                command.as_str()
            };
            let compact = raw
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let (icon, color) = match failure {
                Some(CommandFailure::Cancelled) => ("⊘", SemanticColor::Warning),
                Some(CommandFailure::Failed) => ("✗", SemanticColor::Error),
                None if exit_code.is_some_and(|code| code != 0) => ("✗", SemanticColor::Error),
                _ => ("✓", SemanticColor::Success),
            };
            (compact, icon, color)
        }
        CommandView::Running { detail, .. } => (detail.clone(), "…", SemanticColor::Muted),
    };

    let marker = if selected {
        SELECTION_ACCENT
    } else {
        SELECTION_INACTIVE
    };
    let num = format!("{ordinal} ");
    let prefix_width = 2 + num.len() + 2;
    let cmd_max = row_width.saturating_sub(prefix_width);
    let mut truncated = truncate_columns(&label, cmd_max);
    if selected {
        let pad = cmd_max.saturating_sub(UnicodeWidthStr::width(truncated.as_str()));
        if pad > 0 {
            truncated.push_str(&" ".repeat(pad));
        }
    }

    let selected_bg = state.theme().bg_color(SemanticColor::SelectionBackground);
    let apply_bg = |style: Style| match (selected, selected_bg) {
        (true, Some(bg)) => style.bg(bg),
        _ => style,
    };

    let marker_style = apply_bg(if selected {
        semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD)
    } else {
        semantic_style(state, SemanticColor::Muted)
    });
    let num_style = apply_bg(semantic_style(state, SemanticColor::Muted));
    let icon_style = apply_bg(semantic_style(state, icon_color).add_modifier(Modifier::BOLD));
    let text_style = apply_bg(if selected {
        semantic_style(state, SemanticColor::Assistant).add_modifier(Modifier::BOLD)
    } else {
        semantic_style(state, SemanticColor::Muted)
    });

    Line::from(vec![
        Span::styled(marker, marker_style),
        Span::styled(num, num_style),
        Span::styled(format!("{icon} "), icon_style),
        Span::styled(truncated, text_style),
    ])
}

fn render_footer_chips(
    frame: &mut Frame<'_>,
    state: &TuiState,
    details: &CommandDetails,
    place: HistoryPlace,
    chips_rect: Rect,
) {
    let actions = footer_actions(place);
    let mut spans = Vec::new();
    for (index, action) in actions.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        let style = match action {
            FooterChipAction::Previous => {
                if place.has_previous() {
                    semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD)
                } else {
                    semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::DIM)
                }
            }
            FooterChipAction::Next => {
                if place.has_next() {
                    semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD)
                } else {
                    semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::DIM)
                }
            }
            FooterChipAction::CopyCommand => {
                semantic_style(state, SemanticColor::ToolKeyword).add_modifier(Modifier::BOLD)
            }
            FooterChipAction::CopyOutput => {
                if matches!(details.output, DetailsOutput::Ready(_)) {
                    semantic_style(state, SemanticColor::ToolKeyword).add_modifier(Modifier::BOLD)
                } else {
                    semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::DIM)
                }
            }
            FooterChipAction::Close => {
                semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::BOLD)
            }
        };
        spans.push(Span::styled(format!("[{}]", action.label()), style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), chips_rect);
}

pub(super) fn footer_hints(
    state: &TuiState,
    details: &CommandDetails,
    width: u16,
) -> Paragraph<'static> {
    let close = state
        .keymap()
        .binding_label_for(KeyAction::OpenCommandDetails)
        .map_or_else(
            || "Esc close".to_owned(),
            |key| format!("{key} / Esc close"),
        );

    let muted = semantic_style(state, SemanticColor::Muted);
    let mut hints = if details.is_compact_list_open() {
        vec![Line::styled("↑/↓ select · Enter open · Esc close", muted)]
    } else if width < 48 {
        vec![
            Line::styled("←/→ cmd · Tab pane · ↑/↓ scroll", muted),
            Line::styled(format!("{close} · C/Y copy"), muted),
        ]
    } else if width < 82 {
        vec![
            Line::styled("←/→ switch · Tab pane · ↑/↓/wheel · C/Y copy", muted),
            Line::styled(close, muted),
        ]
    } else {
        vec![Line::styled(
            format!(
                "←/→ switch · Tab pane · ↑/↓ or wheel scroll · C copy command · Y copy output · {close}"
            ),
            muted,
        )]
    };

    if let Some(feedback) = &details.feedback
        && !feedback.is_empty()
    {
        hints.push(Line::styled(
            feedback.clone(),
            semantic_style(state, SemanticColor::Warning).add_modifier(Modifier::BOLD),
        ));
    }
    Paragraph::new(hints).wrap(Wrap { trim: false })
}

fn section_rule(
    state: &TuiState,
    label: Option<&str>,
    meta: Option<&str>,
    label_color: SemanticColor,
    width: u16,
) -> Line<'static> {
    let dim_rule = semantic_style(state, SemanticColor::Muted).add_modifier(Modifier::DIM);
    let total_width = usize::from(width);
    let Some(label) = label else {
        return Line::styled("─".repeat(total_width), dim_rule);
    };

    let mut spans = vec![
        Span::styled("── ", dim_rule),
        Span::styled(
            label.to_owned(),
            semantic_style(state, label_color).add_modifier(Modifier::BOLD),
        ),
    ];
    let mut used = 3 + UnicodeWidthStr::width(label);
    if let Some(meta) = meta {
        let meta_text = format!(" · {meta}");
        used += UnicodeWidthStr::width(meta_text.as_str());
        spans.push(Span::styled(
            meta_text,
            semantic_style(state, SemanticColor::Muted),
        ));
    }
    if used + 2 <= total_width {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            "─".repeat(total_width.saturating_sub(used + 1)),
            dim_rule,
        ));
    }
    Line::from(spans)
}
