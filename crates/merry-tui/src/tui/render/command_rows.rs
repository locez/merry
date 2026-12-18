//! Command row formatting, horizontal running shimmer, output previews, and fold gutters.

use super::timeline::{expanded_title_line, tool_title_line};
use super::timeline_cache::TimelineLayoutSnapshot;
use crate::tui::{
    motion::{self, MotionClock},
    render::command_style::command_spans,
    state::{CommandFailure, CommandView, TimelineItem, ToolOutputPreview, TuiState},
    text_wrap::{
        StyledTextPart, inline_code_spans, prefix_by_width, semantic_style, truncate_columns,
        truncate_path_left, wrap_styled_parts_preserving_leading_whitespace,
    },
    theme::SemanticColor,
    transcript::{SelectionPolicy, TranscriptRow},
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

/// Uniform 2-column inline gutter prefix for all tool rows (`"  "`, overwritten
/// at `content.x` with `▸`/`▾` when foldable).
pub(super) const TOOL_PREFIX_COLS: usize = 2;
/// Aligned editorial verb column (`6-col verb + 2-col gap`, e.g., `"Read    "`).
const TOOL_VERB_SLOT_COLS: usize = 8;
/// Target column where right-aligned muted metadata begins on wide viewports.
const TOOL_META_ALIGN_COL: usize = 54;

fn tool_row(line: Line<'static>) -> TranscriptRow {
    TranscriptRow::new(line, SelectionPolicy::StripPrefix(TOOL_PREFIX_COLS as u16))
}

fn push_indented_output_rows<'a>(
    state: &TuiState,
    lines: impl IntoIterator<Item = &'a str>,
    region_width: u16,
    rows: &mut Vec<TranscriptRow>,
) {
    let body_width = usize::from(region_width)
        .saturating_sub(TOOL_PREFIX_COLS)
        .max(4);
    let style = output_panel_style(state);
    for line in lines {
        let clean = crate::text::without_control_chars(line);
        let clean = clean.trim();
        if !clean.is_empty() {
            rows.push(tool_row(Line::from(Span::styled(
                format!("  {}", truncate_columns(clean, body_width)),
                style,
            ))));
        }
    }
}

pub(super) fn output_preview_lines(
    state: &TuiState,
    preview: &ToolOutputPreview,
    always_show: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    if !always_show && !state.show_successful_command_output() {
        return rows;
    }
    push_indented_output_rows(
        state,
        preview.lines.iter().map(String::as_str),
        region_width,
        &mut rows,
    );
    if preview.truncated {
        rows.push(tool_row(Line::from(Span::styled(
            "  ...",
            output_panel_style(state),
        ))));
    }
    rows
}

fn live_output_lines(
    state: &TuiState,
    live_preview: &crate::tui::state::LiveCommandOutput,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let (tail_lines, older_omitted) = live_preview.latest_tail();
    let mut rows = Vec::new();
    if older_omitted {
        rows.push(tool_row(Line::from(Span::styled(
            "  …",
            semantic_style(state, SemanticColor::Muted),
        ))));
    }
    push_indented_output_rows(
        state,
        tail_lines.iter().map(String::as_str),
        region_width,
        &mut rows,
    );
    rows
}

fn output_panel_style(state: &TuiState) -> ratatui::style::Style {
    // Keep command output transparent so expanded previews blend naturally on
    // translucent terminals instead of painting uneven solid rectangles.
    semantic_style(state, SemanticColor::TextSecondary)
}

pub(super) fn command_lines(
    state: &TuiState,
    view: &CommandView,
    region_width: u16,
) -> Vec<TranscriptRow> {
    match view {
        CommandView::Running {
            detail,
            started_at,
            live_preview,
            expanded,
        } => {
            let elapsed = started_at.elapsed();
            let title = running_command_title(state, detail, elapsed, region_width);
            let mut rows = render_running_tool_lines(state, title, *expanded, region_width);
            if *expanded && live_preview.has_output() {
                rows.extend(live_output_lines(state, live_preview, region_width));
            }
            rows
        }
        CommandView::Finished {
            detail,
            exit_code,
            failure,
            preview,
            elapsed,
            expanded,
            ..
        } => {
            let failed =
                exit_code.is_some_and(|code| code != 0) || *failure == Some(CommandFailure::Failed);
            let title =
                finished_command_title(state, detail, *exit_code, *failure, *elapsed, region_width);
            // Finished commands close to one line. The inline chevron opens the
            // command and its output again.
            if !expanded {
                return vec![tool_row(collapsed_command_title(
                    state,
                    title,
                    region_width,
                ))];
            }
            let mut rows = wrap_command_title(title, region_width);
            if failed || failure.is_none() {
                rows.extend(output_preview_lines(state, preview, failed, region_width));
            }
            rows
        }
    }
}

/// Renders an active non-process tool call (`read_file`, `apply_patch`, `MCP`, etc.).
pub(super) fn tool_running_lines(
    state: &TuiState,
    title: &str,
    detail: &str,
    started_at: tokio::time::Instant,
    expanded: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let line = running_generic_tool_title(state, title, detail, started_at.elapsed(), region_width);
    render_running_tool_lines(state, line, expanded, region_width)
}

/// Renders a finished `Read` tool row with single-line collapse and left-truncated paths.
pub(super) fn read_tool_lines(
    state: &TuiState,
    title: &str,
    preview: &ToolOutputPreview,
    expanded: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    if !expanded {
        return vec![tool_row(read_collapsed_title_line(
            state,
            title,
            region_width,
        ))];
    }
    let mut rows = wrap_command_title(
        expanded_title_line(state, title, region_width),
        region_width,
    );
    rows.extend(output_preview_lines(state, preview, false, region_width));
    rows
}

/// Renders a finished generic/MCP/permission tool row with single-line collapse.
pub(super) fn expanded_tool_lines(
    state: &TuiState,
    title: &str,
    body: &str,
    expanded: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let title_line = expanded_title_line(state, title, region_width);
    if !expanded {
        return vec![tool_row(collapsed_command_title(
            state,
            title_line,
            region_width,
        ))];
    }
    let mut rows = wrap_command_title(title_line, region_width);
    if tool_title_line(state, title, region_width).is_some() {
        rows.extend(output_preview_lines(
            state,
            &ToolOutputPreview::new(body.lines(), false),
            true,
            region_width,
        ));
    }
    rows
}

fn render_running_tool_lines(
    state: &TuiState,
    title: Line<'static>,
    expanded: bool,
    region_width: u16,
) -> Vec<TranscriptRow> {
    let rows = if expanded {
        wrap_command_title(title, region_width)
    } else {
        vec![tool_row(collapsed_command_title(
            state,
            title,
            region_width,
        ))]
    };
    let (lines, policies): (Vec<_>, Vec<_>) =
        rows.into_iter().map(|r| (r.display, r.selection)).unzip();
    motion::flow_running_lines(
        lines,
        state.theme(),
        MotionClock::now(),
        state.animations_enabled(),
    )
    .into_iter()
    .zip(policies)
    .map(|(line, policy)| TranscriptRow::new(line, policy))
    .collect()
}

fn running_generic_tool_title(
    state: &TuiState,
    title: &str,
    detail: &str,
    elapsed: std::time::Duration,
    region_width: u16,
) -> Line<'static> {
    let (target, meta) = split_double_space_meta(detail);
    let target_spans = if target.is_empty() {
        Vec::new()
    } else {
        inline_code_spans(
            state,
            target,
            semantic_style(state, SemanticColor::Assistant),
        )
    };
    let mut meta_spans: Vec<_> = meta
        .map(|m| Span::styled(m.to_owned(), semantic_style(state, SemanticColor::Muted)))
        .into_iter()
        .collect();
    push_elapsed_meta_span(state, &mut meta_spans, Some(elapsed));
    editorial_tool_line(
        state,
        &format!("{} {title}", motion::spinner_glyph(elapsed)),
        SemanticColor::Focus,
        target_spans,
        meta_spans,
        region_width,
    )
}

fn running_command_title(
    state: &TuiState,
    detail: &str,
    elapsed: std::time::Duration,
    region_width: u16,
) -> Line<'static> {
    command_title_line_with_meta(
        state,
        &format!("{} Running", motion::spinner_glyph(elapsed)),
        SemanticColor::Focus,
        detail,
        None,
        Some(elapsed),
        region_width,
    )
}

fn finished_command_title(
    state: &TuiState,
    detail: &str,
    exit_code: Option<i64>,
    failure: Option<CommandFailure>,
    elapsed: Option<std::time::Duration>,
    region_width: u16,
) -> Line<'static> {
    let status = match failure {
        Some(CommandFailure::Cancelled) => {
            Some(("-> cancelled".to_owned(), SemanticColor::Warning))
        }
        Some(CommandFailure::Failed) => Some(("-> failed".to_owned(), SemanticColor::Error)),
        None => exit_code
            .filter(|&code| code != 0)
            .map(|code| (format!("-> {code}"), SemanticColor::Error)),
    }
    .map(|(label, color)| {
        Span::styled(
            label,
            semantic_style(state, color).add_modifier(Modifier::BOLD),
        )
    });
    command_title_line_with_meta(
        state,
        "Run",
        SemanticColor::ToolKeyword,
        detail,
        status,
        elapsed,
        region_width,
    )
}

fn read_collapsed_title_line(state: &TuiState, title: &str, region_width: u16) -> Line<'static> {
    let Some(detail) = super::timeline::strip_tool_title_detail(title, "Read") else {
        return collapsed_command_title(
            state,
            expanded_title_line(state, title, region_width),
            region_width,
        );
    };
    let (target, meta) = split_double_space_meta(detail);
    let meta_spans = meta
        .map(|text| Span::styled(text.to_owned(), semantic_style(state, SemanticColor::Muted)))
        .into_iter()
        .collect();
    editorial_path_tool_line(
        state,
        "Read",
        SemanticColor::ToolKeyword,
        target,
        meta_spans,
        region_width,
    )
}

fn command_title_wraps(title: &Line<'_>, region_width: u16) -> bool {
    line_display_width(title) > usize::from(region_width).max(1)
}

/// `Some(true)` is an open fold, `Some(false)` is a closed one.
/// Unified across commands, active tools, `Read`, and generic tool outputs.
pub(super) fn tool_fold(state: &TuiState, item: &TimelineItem, region_width: u16) -> Option<bool> {
    match item {
        TimelineItem::Command { view } => command_fold(state, view, region_width),
        TimelineItem::ToolRunning {
            title,
            detail,
            started_at,
            expanded,
        } => {
            let line = running_generic_tool_title(
                state,
                title,
                detail,
                started_at.elapsed(),
                region_width,
            );
            command_title_wraps(&line, region_width).then_some(*expanded)
        }
        TimelineItem::Read {
            title,
            preview,
            expanded,
        } => {
            let wraps = command_title_wraps(
                &expanded_title_line(state, title, region_width),
                region_width,
            );
            let has_preview = state.show_successful_command_output()
                && (preview.truncated || preview.lines.iter().any(|line| !line.trim().is_empty()));
            (wraps || has_preview).then_some(*expanded)
        }
        TimelineItem::Expanded {
            title,
            body,
            expanded,
        } => {
            let wraps = command_title_wraps(
                &expanded_title_line(state, title, region_width),
                region_width,
            );
            let has_preview = tool_title_line(state, title, region_width).is_some()
                && body.lines().any(|line| !line.trim().is_empty());
            (wraps || has_preview).then_some(*expanded)
        }
        TimelineItem::Patch { changes, expanded } => (!changes.is_empty()).then_some(*expanded),
        _ => None,
    }
}

/// `Some(true)` is an open fold, `Some(false)` is a closed one.
fn command_fold(state: &TuiState, view: &CommandView, region_width: u16) -> Option<bool> {
    match view {
        CommandView::Running {
            detail,
            started_at,
            live_preview,
            expanded,
        } => {
            let wraps = command_title_wraps(
                &running_command_title(state, detail, started_at.elapsed(), region_width),
                region_width,
            );
            (live_preview.has_output() || wraps).then_some(*expanded)
        }
        CommandView::Finished { expanded, .. } => {
            finished_command_reveals_body(state, view, region_width).then_some(*expanded)
        }
    }
}

/// Opening the row shows either the rest of a wrapped command or its output.
fn finished_command_reveals_body(state: &TuiState, view: &CommandView, region_width: u16) -> bool {
    let CommandView::Finished {
        detail,
        exit_code,
        failure,
        preview,
        elapsed,
        ..
    } = view
    else {
        return false;
    };
    let title = finished_command_title(state, detail, *exit_code, *failure, *elapsed, region_width);
    if command_title_wraps(&title, region_width) {
        return true;
    }
    let failed =
        exit_code.is_some_and(|code| code != 0) || *failure == Some(CommandFailure::Failed);
    let has_preview = preview.truncated || preview.lines.iter().any(|line| !line.trim().is_empty());
    has_preview && (failed || failure.is_none() && state.show_successful_command_output())
}

fn collapsed_command_title(state: &TuiState, title: Line<'static>, width: u16) -> Line<'static> {
    let max_width = usize::from(width);
    if max_width == 0 {
        return Line::from("");
    }
    if line_display_width(&title) <= max_width {
        return title;
    }

    let mut spans = title.spans;
    let prefix_len = editorial_prefix_span_count(&spans);
    let mut command = spans.split_off(prefix_len);
    let prefix = spans;
    let prefix_width = span_width(&prefix);

    let mut tail_start = command.len();
    for index in (0..command.len()).rev() {
        let text = command[index].content.as_ref();
        if text.len() >= 2 && text.bytes().all(|byte| byte == b' ') {
            tail_start = index;
            break;
        }
        if text.starts_with(" (")
            || text.starts_with(" ->")
            || text.starts_with("->")
            || text.starts_with("  ")
            || is_elapsed_label(text)
        {
            tail_start = index;
        } else {
            break;
        }
    }
    let mut tail = command.split_off(tail_start);
    // Normalize any oversized alignment gap before the tail down to 2 spaces when truncating.
    if let Some(first_tail) = tail.first_mut()
        && first_tail.content.as_ref().trim().is_empty()
        && first_tail.width() > 2
    {
        first_tail.content = "  ".into();
    }
    let ellipsis_width = 1;
    while !tail.is_empty()
        && prefix_width
            .saturating_add(ellipsis_width)
            .saturating_add(span_width(&tail))
            > max_width
    {
        tail.pop();
    }

    let command_budget = max_width
        .saturating_sub(prefix_width)
        .saturating_sub(ellipsis_width)
        .saturating_sub(span_width(&tail));
    let mut fitted = prefix;
    fitted.extend(truncate_spans(&command, command_budget));
    fitted.push(Span::styled(
        "…".to_owned(),
        semantic_style(state, SemanticColor::Muted),
    ));
    fitted.extend(tail);
    let line = Line::from(fitted);
    if line_display_width(&line) <= max_width {
        line
    } else {
        Line::from(truncate_spans(&line.spans, max_width))
    }
}

fn is_elapsed_label(text: &str) -> bool {
    text.strip_suffix('s')
        .and_then(|body| body.split_once('.'))
        .is_some_and(|(s, t)| {
            !s.is_empty()
                && s.bytes().all(|b| b.is_ascii_digit())
                && t.len() == 1
                && t.bytes().all(|b| b.is_ascii_digit())
        })
}

fn editorial_prefix_span_count(spans: &[Span<'_>]) -> usize {
    if spans.len() >= 3 && spans[0].content.as_ref() == "  " {
        3
    } else {
        spans.len().min(2)
    }
}

fn line_display_width(line: &Line<'_>) -> usize {
    span_width(&line.spans)
}

fn span_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

fn truncate_spans(spans: &[Span<'static>], max_width: usize) -> Vec<Span<'static>> {
    let mut kept = Vec::new();
    let mut used = 0_usize;
    for span in spans {
        let width = span.width();
        if used.saturating_add(width) <= max_width {
            kept.push(span.clone());
            used = used.saturating_add(width);
            continue;
        }
        let text = prefix_by_width(span.content.as_ref(), max_width.saturating_sub(used));
        if !text.is_empty() {
            kept.push(Span::styled(text.to_owned(), span.style));
        }
        break;
    }
    kept
}

pub(super) struct CommandFoldMark {
    local_y: u16,
    open: bool,
}

pub(super) fn command_fold_marks(
    timeline: &TimelineLayoutSnapshot,
    content: Rect,
    scroll: usize,
) -> Vec<CommandFoldMark> {
    if content.width == 0 || content.height == 0 {
        return Vec::new();
    }
    let mut marks = Vec::new();
    let range_end = scroll.saturating_add(usize::from(content.height));
    let first_item = timeline
        .item_visual_starts
        .partition_point(|start| *start <= scroll)
        .saturating_sub(1);
    for index in first_item..timeline.items.len() {
        let visual = timeline.item_visual_starts[index];
        if visual >= range_end {
            break;
        }
        if visual < scroll {
            continue;
        }
        let Some(open) = timeline
            .item_layout(index)
            .and_then(|layout| layout.chrome.command_fold)
        else {
            continue;
        };
        let Ok(local_y) = u16::try_from(visual - scroll) else {
            continue;
        };
        marks.push(CommandFoldMark { local_y, open });
    }
    marks
}

pub(super) fn paint_command_folds(
    frame: &mut Frame<'_>,
    state: &TuiState,
    content: Rect,
    folds: &[CommandFoldMark],
) {
    if content.width == 0 || content.height == 0 {
        return;
    }
    let style = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    for fold in folds {
        let y = content.y.saturating_add(fold.local_y);
        if y >= content.bottom() {
            continue;
        }
        let cell = &mut frame.buffer_mut()[(content.x, y)];
        cell.set_symbol(if fold.open { "▾" } else { "▸" });
        cell.set_style(style);
    }
}

fn tool_fold_row_at(
    state: &TuiState,
    content: Rect,
    timeline: &TimelineLayoutSnapshot,
    scroll: usize,
    position: Position,
) -> Option<(usize, bool, bool)> {
    if !content.contains(position) {
        return None;
    }
    let visual = scroll.saturating_add(usize::from(position.y - content.y));
    let index = timeline.item_at_visual(visual)?;
    let open = tool_fold(state, state.timeline().get(index)?, content.width)?;
    let first_visual = timeline.item_visual_starts.get(index).copied()?;
    Some((index, open, visual == first_visual))
}

/// Immediate `MouseDown` toggle for collapsed tool rows (full header row) or
/// expanded tool rows' inline 2-column chevron slot (`content.x..content.x+2`).
pub(super) fn command_fold_hit(
    state: &TuiState,
    content: Rect,
    timeline: &TimelineLayoutSnapshot,
    scroll: usize,
    position: Position,
) -> Option<usize> {
    let (index, open, is_header) = tool_fold_row_at(state, content, timeline, scroll, position)?;
    let in_chevron = position.x < content.x.saturating_add(TOOL_PREFIX_COLS as u16);
    (is_header && (!open || in_chevron)).then_some(index)
}

/// Resolves `(timeline_index, is_header_row)` for an expanded foldable tool item
/// so `MouseUp` can collapse on a zero-drag, link-free click without scroll races.
pub(super) fn expanded_command_header_at(
    state: &TuiState,
    content: Rect,
    timeline: &TimelineLayoutSnapshot,
    scroll: usize,
    position: Position,
) -> Option<(usize, bool)> {
    let (index, open, is_header) = tool_fold_row_at(state, content, timeline, scroll, position)?;
    open.then_some((index, is_header))
}

fn push_meta_sep(state: &TuiState, meta_spans: &mut Vec<Span<'static>>) {
    if !meta_spans.is_empty() {
        meta_spans.push(Span::styled(
            " · ".to_owned(),
            semantic_style(state, SemanticColor::Muted),
        ));
    }
}

fn push_elapsed_meta_span(
    state: &TuiState,
    meta_spans: &mut Vec<Span<'static>>,
    elapsed: Option<std::time::Duration>,
) {
    if let Some(elapsed) = elapsed.filter(|elapsed| elapsed.as_secs() >= 1) {
        push_meta_sep(state, meta_spans);
        meta_spans.push(Span::styled(
            format!("{:.1}s", elapsed.as_secs_f64()),
            semantic_style(state, SemanticColor::Muted),
        ));
    }
}

fn wrap_command_title(title: Line<'static>, width: u16) -> Vec<TranscriptRow> {
    let prefix_len = editorial_prefix_span_count(&title.spans);
    let prefix_width = title
        .spans
        .iter()
        .take(prefix_len)
        .map(Span::width)
        .sum::<usize>();
    let align_to_body = usize::from(width) >= prefix_width.saturating_add(16);
    let mut spans = title.spans;
    let (prefix, indent) = if align_to_body {
        (spans.drain(..prefix_len).collect::<Vec<_>>(), prefix_width)
    } else if spans.first().is_some_and(|s| s.content.as_ref() == "  ") {
        (spans.drain(..1).collect::<Vec<_>>(), TOOL_PREFIX_COLS)
    } else {
        (Vec::new(), TOOL_PREFIX_COLS)
    };
    let parts = spans
        .into_iter()
        .map(|span| StyledTextPart::new(span.content.into_owned(), span.style, false))
        .collect();
    let body_width = width
        .saturating_sub(u16::try_from(indent).unwrap_or_default())
        .max(1);
    wrap_styled_parts_preserving_leading_whitespace(parts, body_width)
        .into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            let (mut leading, policy) = if index == 0 {
                (
                    prefix.clone(),
                    SelectionPolicy::StripPrefix(TOOL_PREFIX_COLS as u16),
                )
            } else {
                (
                    vec![Span::raw(" ".repeat(indent))],
                    SelectionPolicy::StripPrefix(u16::try_from(indent).unwrap_or(u16::MAX)),
                )
            };
            leading.append(&mut line.spans);
            TranscriptRow::new(Line::from(leading), policy)
        })
        .collect()
}

/// Formats one 4-slot editorial tool row:
/// `[2-col inline prefix] [Aligned verb] [Target] [Aligned muted metadata]`.
pub(super) fn editorial_tool_line(
    state: &TuiState,
    verb: &str,
    verb_color: SemanticColor,
    target_spans: Vec<Span<'static>>,
    mut meta_spans: Vec<Span<'static>>,
    region_width: u16,
) -> Line<'static> {
    trim_leading_span_spaces(&mut meta_spans);
    let verb_pad = TOOL_VERB_SLOT_COLS
        .saturating_sub(UnicodeWidthStr::width(verb))
        .max(1);
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(
            verb.to_owned(),
            semantic_style(state, verb_color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(verb_pad)),
    ];
    spans.extend(target_spans);
    if !meta_spans.is_empty() {
        let used = span_width(&spans);
        let align_col = TOOL_META_ALIGN_COL
            .min(usize::from(region_width).saturating_sub(span_width(&meta_spans)));
        let gap = align_col.checked_sub(used).filter(|&g| g >= 2).unwrap_or(2);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.extend(meta_spans);
    }
    Line::from(spans)
}

/// Formats a path-targeted 4-slot editorial tool row (`Read`, `Patch`),
/// left-truncating long paths (`…/tui/render.rs`) on narrow viewports.
pub(super) fn editorial_path_tool_line(
    state: &TuiState,
    verb: &str,
    verb_color: SemanticColor,
    path: &str,
    mut meta_spans: Vec<Span<'static>>,
    region_width: u16,
) -> Line<'static> {
    trim_leading_span_spaces(&mut meta_spans);
    let verb_w = UnicodeWidthStr::width(verb);
    let prefix_w = TOOL_PREFIX_COLS + verb_w + TOOL_VERB_SLOT_COLS.saturating_sub(verb_w).max(1);
    let meta_w = span_width(&meta_spans);
    let target_budget = usize::from(region_width)
        .saturating_sub(prefix_w)
        .saturating_sub(if meta_w > 0 { meta_w + 2 } else { 0 })
        .max(4);
    let shown = truncate_path_left(path, target_budget);
    let target_spans = (!shown.is_empty())
        .then(|| Span::styled(shown, semantic_style(state, SemanticColor::Assistant)))
        .into_iter()
        .collect();
    editorial_tool_line(
        state,
        verb,
        verb_color,
        target_spans,
        meta_spans,
        region_width,
    )
}

fn trim_leading_span_spaces(spans: &mut Vec<Span<'static>>) {
    while let Some(first) = spans.first_mut() {
        let trimmed = first.content.trim_start_matches(' ');
        if trimmed.is_empty() {
            spans.remove(0);
        } else {
            if trimmed.len() != first.content.len() {
                first.content = trimmed.to_owned().into();
            }
            break;
        }
    }
}

pub(super) fn split_double_space_meta(detail: &str) -> (&str, Option<&str>) {
    detail
        .rsplit_once("  ")
        .map(|(head, tail)| (head, tail.trim()))
        .filter(|(head, tail)| !head.is_empty() && !tail.is_empty())
        .map_or((detail, None), |(head, tail)| (head, Some(tail)))
}

pub(super) fn command_title_line(
    state: &TuiState,
    detail: &str,
    region_width: u16,
) -> Line<'static> {
    command_title_line_with_meta(
        state,
        "Run",
        SemanticColor::ToolKeyword,
        detail,
        None,
        None,
        region_width,
    )
}

fn command_title_line_with_meta(
    state: &TuiState,
    verb: &str,
    verb_color: SemanticColor,
    detail: &str,
    status: Option<Span<'static>>,
    elapsed: Option<std::time::Duration>,
    region_width: u16,
) -> Line<'static> {
    let (command, cwd_meta, legacy_status) = parse_command_detail(detail);
    let mut meta_spans: Vec<_> = cwd_meta
        .map(|cwd| Span::styled(cwd, semantic_style(state, SemanticColor::Muted)))
        .into_iter()
        .collect();
    let status_span = status.or_else(|| {
        legacy_status.map(|text| {
            let color = if text.contains("cancelled") {
                SemanticColor::Warning
            } else {
                SemanticColor::Error
            };
            Span::styled(
                text.to_owned(),
                semantic_style(state, color).add_modifier(Modifier::BOLD),
            )
        })
    });
    if let Some(span) = status_span {
        push_meta_sep(state, &mut meta_spans);
        meta_spans.push(span);
    }
    push_elapsed_meta_span(state, &mut meta_spans, elapsed);
    editorial_tool_line(
        state,
        verb,
        verb_color,
        command_spans(state, command),
        meta_spans,
        region_width,
    )
}

fn parse_command_detail(detail: &str) -> (&str, Option<String>, Option<&str>) {
    let (body, status) = detail
        .rsplit_once(" -> ")
        .map_or((detail, None), |(head, _)| {
            (head, Some(&detail[head.len() + 1..]))
        });
    if let (cmd, Some(meta)) = split_double_space_meta(body)
        && meta.starts_with("in ")
    {
        return (cmd, Some(meta.to_owned()), status);
    }
    if let Some((cmd, raw_cwd)) = body.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) {
        let cwd = raw_cwd.trim();
        let cwd_meta = (!cwd.is_empty() && cwd != ".").then(|| format!("in {cwd}"));
        return (cmd, cwd_meta, status);
    }
    (body, None, status)
}
