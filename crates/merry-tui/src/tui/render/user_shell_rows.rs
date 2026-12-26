//! Readable timeline card rendering and click hit-testing for user `!` shell commands.

use super::command_style::command_spans;
use super::timeline_cache::TimelineLayoutSnapshot;
use super::tool_editorial::{span_width, tool_row};
use crate::tui::{
    command_details::ansi::append_ansi_output,
    keymap::KeyAction,
    motion,
    state::{CommandView, TimelineItem, TuiState},
    status::telemetry::format_elapsed_ms,
    text_wrap::{prefix_styled_spans, semantic_style, truncate_styled_spans},
    theme::SemanticColor as C,
    transcript::{SelectionPolicy, TranscriptRow},
    user_shell::{CommandOutputSource, LocalShellCapture, UserShellContextState as S, UserShellId},
};
use ratatui::{
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

const RAIL_COLS: u16 = 4;
const RUNNING_MAX: usize = 14;
const FINISHED_MAX: usize = 22;

/// Clickable inline action exposed on a user `!` shell timeline card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserShellCardAction {
    Unstage(UserShellId),
    Quote(UserShellId),
    Inspect(UserShellId),
}

type ChipSpec = (&'static str, C, UserShellCardAction, usize, usize);

pub(super) fn user_shell_command_lines(
    state: &TuiState,
    view: &CommandView,
    width: u16,
) -> Vec<TranscriptRow> {
    let st = |c| semantic_style(state, c);
    let bold = |c| st(c).add_modifier(Modifier::BOLD);
    let body_w = width.saturating_sub(RAIL_COLS).max(1);
    let bang = Span::styled("! ", bold(C::Warning));
    let (hdr, expanded, out, err, live_mode, trunc) = match view {
        CommandView::Running {
            detail,
            started_at,
            expanded,
            user_shell: Some(live),
            ..
        } => {
            let dt = started_at.elapsed();
            let spin = Span::styled(format!("{} ", motion::spinner_glyph(dt)), bold(C::Focus));
            let mut s = vec![Span::raw("  "), spin, bang];
            s.extend(command_spans(state, &collapse_cmd(detail)));
            if dt >= Duration::from_millis(100) {
                let ms = u64::try_from(dt.as_millis()).unwrap_or(u64::MAX);
                s.push(Span::styled(
                    format!("  {}", format_elapsed_ms(ms, true)),
                    st(C::Muted),
                ));
            }
            let h = Line::from(truncate_styled_spans(s, usize::from(width).max(1)));
            (
                h,
                *expanded,
                live.stdout.as_str(),
                live.stderr.as_str(),
                true,
                false,
            )
        }
        CommandView::Finished {
            source: CommandOutputSource::LocalCaptured(c),
            expanded,
            user_shell_state,
            ..
        } => {
            let h = finished_header(state, c, *user_shell_state, bang, width);
            let t = c.stdout_truncated || c.stderr_truncated;
            (h, *expanded, c.stdout.as_str(), c.stderr.as_str(), false, t)
        }
        _ => return Vec::new(),
    };

    let mut rows = vec![tool_row(hdr)];
    if !expanded || (out.is_empty() && err.is_empty()) {
        return rows;
    }
    let lines = build_body_lines(state, out, err, body_w);
    if live_mode {
        let drop = lines.len().saturating_sub(RUNNING_MAX);
        if drop > 0 {
            rows.push(rail_row(
                state,
                Line::styled(format!("… (+{drop} earlier lines)"), st(C::Muted)),
            ));
        }
        rows.extend(lines.into_iter().skip(drop).map(|l| rail_row(state, l)));
    } else {
        let hidden = lines.len().saturating_sub(FINISHED_MAX);
        rows.extend(
            lines
                .into_iter()
                .take(FINISHED_MAX)
                .map(|l| rail_row(state, l)),
        );
        if hidden > 0 || trunc {
            let (lead, chip) = footer_parts(state, hidden);
            let f = vec![
                Span::styled(lead, st(C::Muted)),
                chip_span(state, chip, C::Focus),
            ];
            rows.push(rail_row(
                state,
                Line::from(truncate_styled_spans(f, usize::from(body_w))),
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
    pos: Position,
) -> Option<UserShellCardAction> {
    if !content.contains(pos) {
        return None;
    }
    let vis = scroll.saturating_add(usize::from(pos.y - content.y));
    let idx = timeline.item_at_visual(vis)?;
    let TimelineItem::Command { view } = state.timeline().get(idx)? else {
        return None;
    };
    let c = view.local_capture()?;
    let (start, end) = timeline.item_content_visual_range(idx)?;
    let col = usize::from(pos.x - content.x);
    if vis == start
        && let Some((_, _, act, x, w)) = header_chip(c.id, view.user_shell_state(), content.width)
        && (x..x + w).contains(&col)
    {
        return Some(act);
    }
    let expanded = matches!(view, CommandView::Finished { expanded: true, .. });
    let trunc = c.stdout_truncated || c.stderr_truncated;
    if expanded && vis + 1 == end && end > start + 1 && (end - start > FINISHED_MAX + 1 || trunc) {
        let bw = content.width.saturating_sub(RAIL_COLS).max(1);
        let hidden = build_body_lines(state, &c.stdout, &c.stderr, bw)
            .len()
            .saturating_sub(FINISHED_MAX);
        if hidden > 0 || trunc {
            let (lead, chip) = footer_parts(state, hidden);
            let x = usize::from(RAIL_COLS) + lead.width();
            if (x..x + chip.width()).contains(&col) {
                return Some(UserShellCardAction::Inspect(c.id));
            }
        }
    }
    None
}

fn collapse_cmd(cmd: &str) -> String {
    crate::text::normalize_line_endings(cmd).replace('\n', " ↵ ")
}

fn finished_header(
    state: &TuiState,
    c: &LocalShellCapture,
    shell_state: Option<S>,
    bang: Span<'static>,
    width: u16,
) -> Line<'static> {
    let st = |col| semantic_style(state, col);
    let bold = |col| st(col).add_modifier(Modifier::BOLD);
    let chip = header_chip(c.id, shell_state, width);
    let left_max = chip.map_or(usize::from(width).max(1), |ch| ch.3.saturating_sub(2));
    let status_st = if c.cancelled {
        bold(C::Warning)
    } else if c.exit_code == Some(0) {
        st(C::Success)
    } else {
        bold(C::Error)
    };
    let dt = format!(" · {}", format_elapsed_ms(c.elapsed_ms, true));
    let meta = vec![
        Span::styled(c.status_label(), status_st),
        Span::styled(dt, st(C::Muted)),
    ];
    let meta_w = span_width(&meta);
    let mut spans = vec![Span::raw("  "), bang];
    let pre_w = span_width(&spans);
    let cmd = command_spans(state, &collapse_cmd(&c.command));
    let show_meta = pre_w + 6 + meta_w <= left_max;
    let cmd_max = left_max.saturating_sub(pre_w + if show_meta { meta_w + 2 } else { 0 });
    if span_width(&cmd) <= cmd_max {
        spans.extend(cmd);
    } else if cmd_max > 1 {
        spans.extend(prefix_styled_spans(&cmd, cmd_max - 1));
        spans.push(Span::styled("…", st(C::Muted)));
    }
    if show_meta {
        spans.push(Span::raw("  "));
        spans.extend(meta);
    }
    if let Some((label, color, _, x, _)) = chip {
        let used = span_width(&spans);
        if x > used {
            spans.push(Span::raw(" ".repeat(x - used)));
        }
        spans.push(chip_span(state, label, color));
    }
    Line::from(spans)
}

fn chip_span(
    state: &TuiState,
    label: impl Into<std::borrow::Cow<'static, str>>,
    color: C,
) -> Span<'static> {
    let base = semantic_style(state, color).add_modifier(Modifier::BOLD);
    Span::styled(
        label,
        state
            .theme()
            .bg_color(C::ChipBackground)
            .map_or(base, |b| base.bg(b)),
    )
}

fn build_body_lines(state: &TuiState, stdout: &str, stderr: &str, w: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let (o, e) = (
        crate::text::normalize_line_endings(stdout),
        crate::text::normalize_line_endings(stderr),
    );
    let (out, err) = (
        o.strip_suffix('\n').unwrap_or(&o),
        e.strip_suffix('\n').unwrap_or(&e),
    );
    if !out.is_empty() {
        append_ansi_output(&mut lines, out, semantic_style(state, C::TextSecondary), w);
    }
    if !out.is_empty() && !err.is_empty() {
        let fill = usize::from(w).saturating_sub(10).min(48);
        let div = semantic_style(state, C::Error).add_modifier(Modifier::DIM);
        lines.push(Line::styled(format!("── stderr {}", "─".repeat(fill)), div));
    }
    if !err.is_empty() {
        append_ansi_output(&mut lines, err, semantic_style(state, C::Error), w);
    }
    lines
}

fn rail_row(state: &TuiState, mut line: Line<'static>) -> TranscriptRow {
    let mut s = vec![
        Span::raw("  "),
        Span::styled("▎ ", semantic_style(state, C::Border)),
    ];
    s.append(&mut line.spans);
    TranscriptRow::new(Line::from(s), SelectionPolicy::StripPrefix(RAIL_COLS))
}

fn footer_parts(state: &TuiState, hidden: usize) -> (String, String) {
    let key = state
        .keymap()
        .binding_label_for(KeyAction::OpenCommandDetails)
        .unwrap_or_else(|| "Alt+T".into());
    let lead = if hidden > 0 {
        format!("… +{hidden} more lines · ")
    } else {
        "… output truncated · ".into()
    };
    (lead, format!("[{key} 查看全文]"))
}

fn header_chip(id: UserShellId, state: Option<S>, width: u16) -> Option<ChipSpec> {
    use UserShellCardAction as A;
    let (label, color, action) = match state? {
        S::Staged => ("[● 待发送 ×]", C::Warning, A::Unstage(id)),
        S::Local => ("[local · + 引用]", C::Focus, A::Quote(id)),
        S::Sent => ("[✓ 已发送 · + 引用]", C::Success, A::Quote(id)),
    };
    let (w, total) = (label.width(), usize::from(width));
    (total >= w + 10).then(|| (label, color, action, total.saturating_sub(w), w))
}
