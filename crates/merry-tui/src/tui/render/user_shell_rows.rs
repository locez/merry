//! Readable timeline card rendering and click hit-testing for user `!` shell commands.

use super::command_style::command_spans;
use super::timeline_cache::TimelineLayoutSnapshot;
use super::tool_editorial::{span_width, tool_row};
use crate::tui::{
    command_details::ansi::append_ansi_output,
    keymap::KeyAction,
    motion,
    state::{CommandFailure, CommandView, TimelineItem, TuiState},
    text_wrap::{prefix_styled_spans, semantic_style, truncate_styled_spans},
    theme::SemanticColor,
    transcript::{SelectionPolicy, TranscriptRow},
    user_shell::{CommandOutputSource, UserShellContextState, UserShellId},
};
use ratatui::{
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

const RAIL_COLS: u16 = 4;
const RUNNING_MAX_LINES: usize = 14;
const FINISHED_MAX_LINES: usize = 22;

/// Clickable inline action exposed on a user `!` shell timeline card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserShellCardAction {
    Unstage(UserShellId),
    Quote(UserShellId),
    Inspect(UserShellId),
}

pub(super) fn user_shell_command_lines(
    state: &TuiState,
    view: &CommandView,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let st = |c| semantic_style(state, c);
    let body_width = region_width.saturating_sub(RAIL_COLS).max(1);
    let bang = Span::styled(
        "! ",
        st(SemanticColor::Warning).add_modifier(Modifier::BOLD),
    );

    let (header, expanded, stdout, stderr, max_lines, tail_mode, truncated) = match view {
        CommandView::Running {
            detail,
            started_at,
            expanded,
            user_shell: Some(live),
            ..
        } => {
            let elapsed = started_at.elapsed();
            let spin = format!("{} ", motion::spinner_glyph(elapsed));
            let mut spans = vec![
                Span::raw("  "),
                Span::styled(spin, st(SemanticColor::Focus).add_modifier(Modifier::BOLD)),
                bang,
            ];
            spans.extend(command_spans(state, detail));
            if elapsed >= Duration::from_millis(100) {
                spans.push(Span::styled(
                    format!("  {:.1}s", elapsed.as_secs_f64()),
                    st(SemanticColor::Muted),
                ));
            }
            let header = Line::from(truncate_styled_spans(
                spans,
                usize::from(region_width).max(1),
            ));
            (
                header,
                *expanded,
                live.stdout.as_str(),
                live.stderr.as_str(),
                RUNNING_MAX_LINES,
                true,
                false,
            )
        }
        CommandView::Finished {
            source: CommandOutputSource::LocalCaptured(c),
            expanded,
            ..
        } => (
            finished_header(state, view, bang, region_width),
            *expanded,
            c.stdout.as_str(),
            c.stderr.as_str(),
            FINISHED_MAX_LINES,
            false,
            c.stdout_truncated || c.stderr_truncated,
        ),
        _ => return Vec::new(),
    };

    let mut rows = vec![tool_row(header)];
    if !expanded || (stdout.is_empty() && stderr.is_empty()) {
        return rows;
    }
    let lines = build_body_lines(state, stdout, stderr, body_width);
    if tail_mode {
        let dropped = lines.len().saturating_sub(max_lines);
        if dropped > 0 {
            rows.push(rail_row(
                state,
                Line::styled(
                    format!("… (+{dropped} earlier lines)"),
                    st(SemanticColor::Muted),
                ),
            ));
        }
        rows.extend(lines.into_iter().skip(dropped).map(|l| rail_row(state, l)));
    } else {
        let hidden = lines.len().saturating_sub(max_lines);
        rows.extend(
            lines
                .into_iter()
                .take(max_lines)
                .map(|l| rail_row(state, l)),
        );
        if hidden > 0 || truncated {
            let (lead, chip) = footer_parts(state, hidden);
            let footer = vec![
                Span::styled(lead, st(SemanticColor::Muted)),
                chip_span(state, chip, SemanticColor::Focus),
            ];
            rows.push(rail_row(
                state,
                Line::from(truncate_styled_spans(footer, usize::from(body_width))),
            ));
        }
    }
    rows
}

/// Hit-tests header and footer chips on user `!` cards before fold/selection handling.
pub(super) fn user_shell_card_hit(
    state: &TuiState,
    content: Rect,
    timeline: &TimelineLayoutSnapshot,
    scroll: usize,
    position: Position,
) -> Option<UserShellCardAction> {
    if !content.contains(position) {
        return None;
    }
    let visual = scroll.saturating_add(usize::from(position.y - content.y));
    let index = timeline.item_at_visual(visual)?;
    let TimelineItem::Command {
        view:
            view @ CommandView::Finished {
                source: CommandOutputSource::LocalCaptured(capture),
                expanded,
                ..
            },
    } = state.timeline().get(index)?
    else {
        return None;
    };
    let (start, end) = timeline.item_content_visual_range(index)?;
    let col = usize::from(position.x.saturating_sub(content.x));
    if visual == start
        && let Some((_, _, action, chip_col, chip_w)) = header_chip_spec(view, content.width)
        && (chip_col..chip_col + chip_w).contains(&col)
    {
        return Some(action);
    }
    if *expanded && visual + 1 == end && end > start + 1 {
        let body_width = content.width.saturating_sub(RAIL_COLS).max(1);
        let total = build_body_lines(state, &capture.stdout, &capture.stderr, body_width).len();
        let hidden = total.saturating_sub(FINISHED_MAX_LINES);
        if hidden > 0 || capture.stdout_truncated || capture.stderr_truncated {
            let (lead, chip) = footer_parts(state, hidden);
            let chip_col = usize::from(RAIL_COLS) + UnicodeWidthStr::width(lead.as_str());
            if (chip_col..chip_col + UnicodeWidthStr::width(chip.as_str())).contains(&col) {
                return Some(UserShellCardAction::Inspect(capture.id));
            }
        }
    }
    None
}

fn finished_header(
    state: &TuiState,
    view: &CommandView,
    bang: Span<'static>,
    region_width: u16,
) -> Line<'static> {
    let CommandView::Finished {
        detail,
        command,
        exit_code,
        failure,
        elapsed,
        ..
    } = view
    else {
        return Line::default();
    };
    let st = |c| semantic_style(state, c);
    let cmd = if command.is_empty() { detail } else { command };
    let chip = header_chip_spec(view, region_width);
    let left_budget = chip
        .as_ref()
        .map_or(usize::from(region_width).max(1), |c| c.3.saturating_sub(2));
    let (status_label, status_color, bold) = match (*failure, *exit_code) {
        (Some(CommandFailure::Cancelled), _) => ("cancelled".into(), SemanticColor::Warning, true),
        (Some(CommandFailure::Failed), _) => ("failed".into(), SemanticColor::Error, true),
        (None, Some(0)) => ("exit 0".into(), SemanticColor::Success, false),
        (None, Some(code)) => (format!("exit {code}"), SemanticColor::Error, true),
        (None, None) => ("done".into(), SemanticColor::Muted, false),
    };
    let mut meta = vec![Span::styled(
        status_label,
        st(status_color).add_modifier(if bold {
            Modifier::BOLD
        } else {
            Modifier::empty()
        }),
    )];
    if let Some(d) = elapsed {
        let secs = d.as_secs_f64();
        let text = if d.as_secs() == 0 {
            format!(" · {secs:.2}s")
        } else {
            format!(" · {secs:.1}s")
        };
        meta.push(Span::styled(text, st(SemanticColor::Muted)));
    }
    let meta_w = span_width(&meta);
    let mut spans = vec![Span::raw("  "), bang];
    let prefix_w = span_width(&spans);
    let cmd_spans = command_spans(state, cmd);
    let show_meta = prefix_w + 6 + meta_w <= left_budget;
    let cmd_budget = left_budget
        .saturating_sub(prefix_w)
        .saturating_sub(if show_meta { meta_w + 2 } else { 0 });
    if span_width(&cmd_spans) <= cmd_budget {
        spans.extend(cmd_spans);
    } else if cmd_budget > 1 {
        spans.extend(prefix_styled_spans(&cmd_spans, cmd_budget - 1));
        spans.push(Span::styled("…", st(SemanticColor::Muted)));
    }
    if show_meta {
        spans.push(Span::raw("  "));
        spans.extend(meta);
    }
    if let Some((label, color, _, chip_col, _)) = chip {
        let used = span_width(&spans);
        if chip_col > used {
            spans.push(Span::raw(" ".repeat(chip_col - used)));
        }
        spans.push(chip_span(state, label, color));
    }
    Line::from(spans)
}

fn chip_span(
    state: &TuiState,
    label: impl Into<std::borrow::Cow<'static, str>>,
    color: SemanticColor,
) -> Span<'static> {
    let mut style = semantic_style(state, color).add_modifier(Modifier::BOLD);
    if let Some(bg) = state.theme().bg_color(SemanticColor::ChipBackground) {
        style = style.bg(bg);
    }
    Span::styled(label, style)
}

fn build_body_lines(
    state: &TuiState,
    stdout: &str,
    stderr: &str,
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let norm = |raw: &str| {
        let s = crate::text::normalize_line_endings(raw);
        s.strip_suffix('\n').unwrap_or(s.as_ref()).to_owned()
    };
    let (out, err) = (norm(stdout), norm(stderr));
    if !out.is_empty() {
        append_ansi_output(
            &mut lines,
            &out,
            semantic_style(state, SemanticColor::TextSecondary),
            width,
        );
    }
    if !out.is_empty() && !err.is_empty() {
        let label = "── stderr ";
        let fill = usize::from(width)
            .saturating_sub(UnicodeWidthStr::width(label))
            .min(48);
        lines.push(Line::styled(
            format!("{label}{}", "─".repeat(fill)),
            semantic_style(state, SemanticColor::Error).add_modifier(Modifier::DIM),
        ));
    }
    if !err.is_empty() {
        append_ansi_output(
            &mut lines,
            &err,
            semantic_style(state, SemanticColor::Error),
            width,
        );
    }
    lines
}

fn rail_row(state: &TuiState, mut line: Line<'static>) -> TranscriptRow {
    let mut spans = Vec::with_capacity(line.spans.len() + 2);
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        "▎ ",
        semantic_style(state, SemanticColor::Border),
    ));
    spans.append(&mut line.spans);
    TranscriptRow::new(Line::from(spans), SelectionPolicy::StripPrefix(RAIL_COLS))
}

fn footer_parts(state: &TuiState, hidden: usize) -> (String, String) {
    let key = state
        .keymap()
        .binding_label_for(KeyAction::OpenCommandDetails)
        .unwrap_or_else(|| "Alt+T".to_owned());
    let lead = if hidden > 0 {
        format!("… +{hidden} more lines · ")
    } else {
        "… output truncated · ".into()
    };
    (lead, format!("[{key} 查看全文]"))
}

fn header_chip_spec(
    view: &CommandView,
    region_width: u16,
) -> Option<(
    &'static str,
    SemanticColor,
    UserShellCardAction,
    usize,
    usize,
)> {
    let id = view.user_shell_id()?;
    let (label, color, action) = match view.user_shell_state()? {
        UserShellContextState::Staged => (
            "[● 待发送 ×]",
            SemanticColor::Warning,
            UserShellCardAction::Unstage(id),
        ),
        UserShellContextState::Local => (
            "[local · + 引用]",
            SemanticColor::Focus,
            UserShellCardAction::Quote(id),
        ),
        UserShellContextState::Sent => (
            "[✓ 已发送 · + 引用]",
            SemanticColor::Success,
            UserShellCardAction::Quote(id),
        ),
    };
    let chip_w = UnicodeWidthStr::width(label);
    let width = usize::from(region_width);
    (width >= chip_w + 10).then(|| (label, color, action, width.saturating_sub(chip_w), chip_w))
}
