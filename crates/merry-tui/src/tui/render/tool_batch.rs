//! Semantic rendering, unified fold-state, and width-profile projection for `TimelineItem::ToolBatch`.

use super::{
    timeline::diagnostic_lines,
    timeline_cache::WidthProfile,
    timeline_layout::simple_tool_item_rows,
    tool_editorial::{TOOL_PREFIX_COLS, tool_row},
};
use crate::tui::{
    motion::{self, MotionClock},
    state::{
        CommandView, MAX_EXPANDED_PATCH_LINES, TimelineItem, ToolBatchChild, ToolBatchChildKind,
        ToolBatchChildStatus, ToolBatchView, TuiState,
    },
    status::telemetry::format_elapsed_ms,
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor,
    transcript::{SelectionPolicy, TranscriptRow},
};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolBatchRenderMode {
    /// Single-line folded header (pure exploration summary or batch header for failed/Other/[Patch, Run]).
    SummaryHeader,
    /// Selective read fold: 1-line explore summary at row 0 + visible mutation/exec children below.
    MixedSelectiveFold,
    /// Full expanded view: 1-line batch header + all children with status rails.
    Expanded,
}

fn tool_batch_render_mode(batch: &ToolBatchView) -> ToolBatchRenderMode {
    if batch.has_running() || !batch.collapsed {
        return ToolBatchRenderMode::Expanded;
    }
    if !batch.has_problem()
        && batch.has_mutation_or_exec()
        && batch
            .children
            .iter()
            .any(|c| c.kind.is_read_only_exploration())
    {
        return ToolBatchRenderMode::MixedSelectiveFold;
    }
    ToolBatchRenderMode::SummaryHeader
}

fn estimate_child_rows(item: &TimelineItem) -> usize {
    match item {
        TimelineItem::Patch { changes, expanded } if *expanded => changes
            .iter()
            .map(|c| 1 + c.lines.len().min(MAX_EXPANDED_PATCH_LINES))
            .sum::<usize>()
            .max(1),
        TimelineItem::Patch { changes, .. } => changes.len().max(1),
        TimelineItem::Command {
            view:
                CommandView::Running {
                    live_preview,
                    expanded,
                    ..
                },
        } => {
            let n = if live_preview.has_output() {
                live_preview.latest_tail().0.len()
            } else {
                0
            };
            1 + if *expanded { n } else { n.min(4) }
        }
        TimelineItem::Command {
            view:
                CommandView::Finished {
                    preview,
                    expanded,
                    failure,
                    ..
                },
        } => 1 + usize::from(failure.is_some()) + if *expanded { preview.lines.len() } else { 0 },
        TimelineItem::Diagnostic { body, .. } => 1 + body.lines().count().clamp(1, 6),
        TimelineItem::Read {
            preview, expanded, ..
        } => 1 + if *expanded { preview.lines.len() } else { 0 },
        TimelineItem::Expanded { body, expanded, .. } => {
            1 + if *expanded {
                body.lines().count().clamp(1, 12)
            } else {
                0
            }
        }
        _ => 1,
    }
}

pub(super) fn tool_batch_fold(batch: &ToolBatchView) -> Option<bool> {
    (!batch.children.is_empty() && !batch.has_running()).then_some(!batch.collapsed)
}

pub(super) fn tool_batch_width_profile(batch: &ToolBatchView) -> WidthProfile {
    let rows = match tool_batch_render_mode(batch) {
        _ if batch.children.is_empty() => 1,
        ToolBatchRenderMode::SummaryHeader => 1,
        mode => {
            1 + batch
                .children
                .iter()
                .filter(|c| {
                    mode == ToolBatchRenderMode::Expanded || !c.kind.is_read_only_exploration()
                })
                .map(|c| estimate_child_rows(&c.item))
                .sum::<usize>()
        }
    };
    WidthProfile::fixed(rows.max(1))
}

pub(super) fn tool_batch_lines(
    state: &TuiState,
    batch: &ToolBatchView,
    region_width: u16,
) -> Vec<TranscriptRow> {
    if batch.children.is_empty() {
        return Vec::new();
    }
    let clock = MotionClock::now();
    let elapsed = batch
        .elapsed
        .or_else(|| batch.started_at.map(|s| s.elapsed()));

    match tool_batch_render_mode(batch) {
        ToolBatchRenderMode::SummaryHeader => vec![tool_row(batch_header_line(
            state,
            batch,
            elapsed,
            clock,
            region_width,
        ))],
        ToolBatchRenderMode::MixedSelectiveFold => {
            let (explore, visible): (Vec<_>, Vec<_>) = batch
                .children
                .iter()
                .partition(|c| c.kind.is_read_only_exploration());
            let mut rows = vec![tool_row(explore_summary_line(
                state,
                &explore,
                None,
                region_width,
            ))];
            for child in visible {
                rows.extend(render_child_item(state, &child.item, region_width));
            }
            rows
        }
        ToolBatchRenderMode::Expanded => {
            let mut rows = vec![tool_row(batch_header_line(
                state,
                batch,
                elapsed,
                clock,
                region_width,
            ))];
            let inner_width = region_width.saturating_sub(4).max(8);
            for child in &batch.children {
                let (glyph, color) = match child.status {
                    ToolBatchChildStatus::Failed => ("  ┃ ", SemanticColor::Error),
                    ToolBatchChildStatus::Cancelled | ToolBatchChildStatus::Interrupted => {
                        ("  ┃ ", SemanticColor::Warning)
                    }
                    ToolBatchChildStatus::Running => ("  │ ", SemanticColor::Focus),
                    ToolBatchChildStatus::Succeeded => ("  │ ", SemanticColor::Border),
                };
                let mut style = semantic_style(state, color);
                if child.status.is_problem() {
                    style = style.add_modifier(Modifier::BOLD);
                }
                for child_row in render_child_item(state, &child.item, inner_width) {
                    let mut spans = Vec::with_capacity(child_row.display.spans.len() + 1);
                    spans.push(Span::styled(glyph.to_owned(), style));
                    spans.extend(child_row.display.spans);
                    rows.push(TranscriptRow::new(
                        Line::from(spans),
                        SelectionPolicy::StripPrefix(4),
                    ));
                }
            }
            rows
        }
    }
}

fn render_child_item(state: &TuiState, item: &TimelineItem, width: u16) -> Vec<TranscriptRow> {
    if let Some(rows) = simple_tool_item_rows(state, item, width) {
        return rows;
    }
    match item {
        TimelineItem::Diagnostic { title, body } => diagnostic_lines(state, title, body, width)
            .0
            .into_iter()
            .map(|line| TranscriptRow::new(line, SelectionPolicy::Keep))
            .collect(),
        _ => Vec::new(),
    }
}

fn prefixed_header(
    state: &TuiState,
    text: &str,
    color: SemanticColor,
    width: u16,
) -> Vec<Span<'static>> {
    let budget = usize::from(width).saturating_sub(TOOL_PREFIX_COLS).max(4);
    vec![
        Span::raw("  "),
        Span::styled(
            truncate_columns(text, budget),
            semantic_style(state, color).add_modifier(Modifier::BOLD),
        ),
    ]
}

fn batch_header_line(
    state: &TuiState,
    batch: &ToolBatchView,
    elapsed: Option<Duration>,
    clock: MotionClock,
    width: u16,
) -> Line<'static> {
    let total = batch.children.len();
    let elapsed_suffix = elapsed
        .map(|d| format!(" · {}", format_elapsed_ms(d.as_millis() as u64, true)))
        .unwrap_or_default();

    if batch.has_running() {
        let done = batch
            .children
            .iter()
            .filter(|c| c.status.is_finished())
            .count();
        let spinner = motion::spinner_glyph(Duration::from_millis(clock.millis()));
        let text = format!("{spinner} Running {total} tools ({done}/{total}){elapsed_suffix}");
        return Line::from(motion::flow_running_spans(
            prefixed_header(state, &text, SemanticColor::Focus, width),
            state.theme(),
            None,
            clock,
            state.animations_enabled(),
        ));
    }

    let failed = batch
        .children
        .iter()
        .filter(|c| c.status == ToolBatchChildStatus::Failed)
        .count();
    let problems = batch
        .children
        .iter()
        .filter(|c| c.status.is_problem())
        .count();
    if problems > 0 {
        let (glyph, color, status) = if failed > 0 {
            (
                "✗",
                SemanticColor::Error,
                format!("{failed}/{total} failed"),
            )
        } else {
            (
                "⊘",
                SemanticColor::Warning,
                format!("{}/{total} cancelled", problems - failed),
            )
        };
        let diag = batch
            .children
            .iter()
            .find_map(|c| {
                c.diagnostic_summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(|d| format!(" · {d}"))
            .unwrap_or_default();
        return Line::from(prefixed_header(
            state,
            &format!("{glyph} Batch ({status}){diag}{elapsed_suffix}"),
            color,
            width,
        ));
    }

    if batch.is_pure_exploration() {
        let refs: Vec<&ToolBatchChild> = batch.children.iter().collect();
        return explore_summary_line(state, &refs, elapsed, width);
    }

    Line::from(prefixed_header(
        state,
        &format!("✓ Batch ({total} tools){elapsed_suffix}"),
        SemanticColor::Success,
        width,
    ))
}

fn explore_summary_line(
    state: &TuiState,
    children: &[&ToolBatchChild],
    elapsed: Option<Duration>,
    width: u16,
) -> Line<'static> {
    let count = children.len();
    let noun = match (
        children.iter().any(|c| c.kind == ToolBatchChildKind::Read),
        count,
    ) {
        (true, 1) => "file",
        (true, _) => "files",
        (false, 1) => "source",
        (false, _) => "sources",
    };
    let names: Vec<&str> = children
        .iter()
        .take(2)
        .map(|c| {
            let t = c.target.trim();
            t.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or(t)
        })
        .collect();
    let targets = if count > 2 {
        format!("{}, +{} more", names.join(", "), count - 2)
    } else {
        names.join(", ")
    };
    let lead = format!("✓ Explored {count} {noun}");
    let detail = (!targets.is_empty()).then(|| format!(" ({targets})"));
    let meta = elapsed.map(|d| format!(" · {}", format_elapsed_ms(d.as_millis() as u64, true)));
    let budget = usize::from(width).saturating_sub(TOOL_PREFIX_COLS).max(4);
    let remaining = budget.saturating_sub(lead.width());
    let meta_w = meta.as_deref().map_or(0, UnicodeWidthStr::width);

    let mut spans = prefixed_header(state, &lead, SemanticColor::Success, width);
    if let Some(d) = detail
        && remaining > meta_w + 3
    {
        spans.push(Span::styled(
            truncate_columns(&d, remaining.saturating_sub(meta_w)),
            semantic_style(state, SemanticColor::TextSecondary),
        ));
    }
    if let Some(m) = meta
        && remaining >= meta_w
    {
        spans.push(Span::styled(m, semantic_style(state, SemanticColor::Muted)));
    }
    Line::from(spans)
}
