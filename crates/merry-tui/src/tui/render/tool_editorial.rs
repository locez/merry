//! Structured 4-slot editorial tool rows, narrow-viewport collapse, and wrapping.

use crate::tui::{
    render::command_style::command_spans,
    state::TuiState,
    text_wrap::{
        StyledTextPart, prefix_styled_spans, semantic_style, truncate_path_left,
        wrap_styled_parts_preserving_leading_whitespace,
    },
    theme::SemanticColor,
    transcript::{SelectionPolicy, TranscriptRow},
};
use ratatui::{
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
/// Minimum body columns preserved before evicting lower-priority metadata segments.
const MIN_COLLAPSED_BODY_COLS: usize = 4;

/// Editorial tool title line carrying exact span boundaries for leading prefix
/// and trailing metadata so narrow collapse never re-parses rendered strings.
pub(super) struct EditorialLine {
    pub(super) line: Line<'static>,
    pub(super) prefix_spans: usize,
    /// Span index of the alignment gap before trailing metadata (`line.spans[gap + 1..]`).
    pub(super) meta_gap_index: Option<usize>,
}

impl EditorialLine {
    pub(super) fn plain(line: Line<'static>, prefix_spans: usize) -> Self {
        Self {
            line,
            prefix_spans,
            meta_gap_index: None,
        }
    }

    pub(super) fn width(&self) -> usize {
        span_width(&self.line.spans)
    }

    pub(super) fn wraps_at(&self, region_width: u16) -> bool {
        self.width() > usize::from(region_width).max(1)
    }
}

pub(super) fn tool_row(line: Line<'static>) -> TranscriptRow {
    TranscriptRow::new(line, SelectionPolicy::StripPrefix(TOOL_PREFIX_COLS as u16))
}

pub(super) fn span_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

pub(super) fn push_meta_sep(state: &TuiState, meta_spans: &mut Vec<Span<'static>>) {
    if !meta_spans.is_empty() {
        meta_spans.push(Span::styled(
            " · ",
            semantic_style(state, SemanticColor::Muted),
        ));
    }
}

pub(super) fn push_elapsed_meta_span(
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

/// Formats one 4-slot editorial tool row:
/// `[2-col inline prefix] [Aligned verb] [Target] [Aligned muted metadata]`.
pub(super) fn editorial_tool_line(
    state: &TuiState,
    verb: &str,
    verb_color: SemanticColor,
    target_spans: Vec<Span<'static>>,
    meta_spans: Vec<Span<'static>>,
    region_width: u16,
) -> EditorialLine {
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
    let meta_gap_index = if meta_spans.is_empty() {
        None
    } else {
        let used = span_width(&spans);
        let align_col = TOOL_META_ALIGN_COL
            .min(usize::from(region_width).saturating_sub(span_width(&meta_spans)));
        let gap = align_col.checked_sub(used).filter(|&g| g >= 2).unwrap_or(2);
        let gap_index = spans.len();
        spans.push(Span::raw(" ".repeat(gap)));
        spans.extend(meta_spans);
        Some(gap_index)
    };
    EditorialLine {
        line: Line::from(spans),
        prefix_spans: 3,
        meta_gap_index,
    }
}

/// Formats a path-targeted 4-slot editorial tool row (`Read`, `Patch`),
/// left-truncating long paths (`…/tui/render.rs`) on narrow viewports.
pub(super) fn editorial_path_tool_line(
    state: &TuiState,
    verb: &str,
    verb_color: SemanticColor,
    path: &str,
    meta_spans: Vec<Span<'static>>,
    region_width: u16,
) -> EditorialLine {
    let verb_w = UnicodeWidthStr::width(verb);
    let prefix_w = TOOL_PREFIX_COLS + verb_w + TOOL_VERB_SLOT_COLS.saturating_sub(verb_w).max(1);
    let width = usize::from(region_width);
    let meta_w = span_width(&meta_spans);
    let keep_meta =
        !meta_spans.is_empty() && prefix_w + MIN_COLLAPSED_BODY_COLS + 2 + meta_w <= width;
    let shown_meta = if keep_meta { meta_spans } else { Vec::new() };
    let target_budget = width
        .saturating_sub(prefix_w)
        .saturating_sub(if keep_meta { meta_w + 2 } else { 0 })
        .max(1);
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
        shown_meta,
        region_width,
    )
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
) -> EditorialLine {
    let (command, cwd_meta, legacy_status) = parse_legacy_command_detail(detail);
    let status = legacy_status.map(|text| {
        let color = if text.contains("cancelled") {
            SemanticColor::Warning
        } else {
            SemanticColor::Error
        };
        Span::styled(
            text.to_owned(),
            semantic_style(state, color).add_modifier(Modifier::BOLD),
        )
    });
    build_command_title_line(
        state,
        ("Run", SemanticColor::ToolKeyword),
        command,
        cwd_meta.as_deref(),
        status,
        None,
        region_width,
    )
}

pub(super) fn command_title_line_with_meta(
    state: &TuiState,
    verb: &str,
    verb_color: SemanticColor,
    detail: &str,
    status: Option<Span<'static>>,
    elapsed: Option<std::time::Duration>,
    region_width: u16,
) -> EditorialLine {
    let (command, cwd_meta) = split_structured_command_detail(detail);
    build_command_title_line(
        state,
        (verb, verb_color),
        command,
        cwd_meta,
        status,
        elapsed,
        region_width,
    )
}

fn build_command_title_line(
    state: &TuiState,
    (verb, verb_color): (&str, SemanticColor),
    command: &str,
    cwd_meta: Option<&str>,
    status: Option<Span<'static>>,
    elapsed: Option<std::time::Duration>,
    region_width: u16,
) -> EditorialLine {
    let mut meta_spans: Vec<_> = cwd_meta
        .map(|cwd| Span::styled(cwd.to_owned(), semantic_style(state, SemanticColor::Muted)))
        .into_iter()
        .collect();
    if let Some(span) = status {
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

/// Splits explicit `"  in <cwd>"` metadata from a structured `CommandView` detail
/// without misinterpreting trailing parenthesized subshells or `" -> "` inside the command.
fn split_structured_command_detail(detail: &str) -> (&str, Option<&str>) {
    if let Some((head, tail)) = detail.split_once("  ") {
        let meta = tail.trim();
        if !head.is_empty() && meta.starts_with("in ") {
            return (head, Some(meta));
        }
    }
    match split_double_space_meta(detail) {
        (cmd, Some(meta)) if meta.starts_with("in ") => (cmd, Some(meta)),
        _ => (detail, None),
    }
}

fn parse_legacy_command_detail(detail: &str) -> (&str, Option<String>, Option<&str>) {
    let (body, status) = detail
        .rsplit_once(" -> ")
        .map_or((detail, None), |(head, _)| {
            (head, Some(&detail[head.len() + 1..]))
        });
    if let (cmd, Some(meta)) = split_structured_command_detail(body) {
        return (cmd, Some(meta.to_owned()), status);
    }
    if let Some((cmd, raw_cwd)) = body.strip_suffix(')').and_then(|s| s.rsplit_once(" ("))
        && !cmd.is_empty()
        && !cmd.ends_with('↵')
    {
        let cwd = raw_cwd.trim();
        let cwd_meta = (!cwd.is_empty() && cwd != ".").then(|| format!("in {cwd}"));
        return (cmd, cwd_meta, status);
    }
    (body, None, status)
}

/// Truncates an [`EditorialLine`] to a single collapsed row within `width`,
/// preserving failure status and higher-priority metadata behind a 2-col gap
/// after `…` instead of dropping metadata or gluing it to the ellipsis.
pub(super) fn collapsed_editorial_line(
    state: &TuiState,
    editorial: EditorialLine,
    width: u16,
) -> Line<'static> {
    let max_width = usize::from(width);
    if max_width == 0 {
        return Line::from("");
    }
    if editorial.width() <= max_width {
        return editorial.line;
    }

    let mut spans = editorial.line.spans;
    let raw_meta = editorial
        .meta_gap_index
        .map_or_else(Vec::new, |gap| spans.split_off(gap + 1));
    if editorial.meta_gap_index.is_some() {
        spans.pop();
    }
    let prefix_len = editorial.prefix_spans.min(spans.len());
    let body = spans.split_off(prefix_len);
    let prefix = spans;
    let prefix_width = span_width(&prefix);
    let min_body = span_width(&body).min(MIN_COLLAPSED_BODY_COLS);

    let meta = fit_meta_segments(state, raw_meta, prefix_width, min_body, max_width);
    let meta_reserved = if meta.is_empty() {
        0
    } else {
        2 + span_width(&meta)
    };
    let body_budget = max_width
        .saturating_sub(prefix_width)
        .saturating_sub(1)
        .saturating_sub(meta_reserved);

    let mut fitted = prefix;
    fitted.extend(prefix_styled_spans(&body, body_budget));
    fitted.push(Span::styled(
        "…",
        semantic_style(state, SemanticColor::Muted),
    ));
    if !meta.is_empty() {
        fitted.push(Span::raw("  "));
        fitted.extend(meta);
    }
    if span_width(&fitted) <= max_width {
        Line::from(fitted)
    } else {
        Line::from(prefix_styled_spans(&fitted, max_width))
    }
}

fn fit_meta_segments(
    state: &TuiState,
    raw_meta: Vec<Span<'static>>,
    prefix_width: usize,
    min_body: usize,
    max_width: usize,
) -> Vec<Span<'static>> {
    if raw_meta.is_empty() {
        return Vec::new();
    }
    let mut segments: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current = Vec::new();
    for span in raw_meta {
        if span.content.as_ref() == " · " {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
        } else {
            current.push(span);
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }

    let joined_width = |segs: &[Vec<Span<'static>>]| -> usize {
        if segs.is_empty() {
            return 0;
        }
        segs.iter().map(|seg| span_width(seg)).sum::<usize>() + (segs.len() - 1) * 3
    };
    let priority = |seg: &[Span<'static>]| -> u8 {
        if seg.iter().any(|s| s.content.starts_with("->")) {
            2
        } else if seg.first().is_some_and(|s| s.content.starts_with("in ")) {
            0
        } else {
            1
        }
    };

    while !segments.is_empty() {
        let meta_w = joined_width(&segments);
        let lowest = segments.iter().map(|seg| priority(seg)).min().unwrap_or(0);
        // Reserve room for `min_body` while evicting non-status segments; only
        // evict status (`priority == 2`) when it cannot fit alongside `prefix + … + "  "`.
        let needed_body = if lowest < 2 { min_body } else { 0 };
        if prefix_width + needed_body + 1 + 2 + meta_w <= max_width {
            break;
        }
        // Evict the lowest-priority segment (rightmost on ties so trailing elapsed
        // yields before MCP summaries).
        if let Some(index) = segments.iter().rposition(|seg| priority(seg) == lowest) {
            segments.remove(index);
        } else {
            break;
        }
    }

    let mut out = Vec::new();
    for seg in segments {
        push_meta_sep(state, &mut out);
        out.extend(seg);
    }
    out
}

pub(super) fn wrap_editorial_line(editorial: EditorialLine, width: u16) -> Vec<TranscriptRow> {
    let prefix_len = editorial.prefix_spans.min(editorial.line.spans.len());
    let prefix_width = editorial
        .line
        .spans
        .iter()
        .take(prefix_len)
        .map(Span::width)
        .sum::<usize>();
    let align_to_body = usize::from(width) >= prefix_width.saturating_add(16);
    let mut spans = editorial.line.spans;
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
