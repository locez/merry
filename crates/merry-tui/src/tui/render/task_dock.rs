//! Rendering and pointer hit-testing for the persistent Background Tasks &
//! Subagents dock (anchored directly below the top/sticky user box).

pub(crate) use super::activity_strip::{
    ActivityDockTab, merged_active_tab, merged_dock_mouse_down, render_activity_docks,
    split_activity_docks,
};
pub(crate) use super::background_task_modal::{
    background_task_overlay_pointer, render_background_task_overlay,
};
use crate::tui::{
    motion::{self, MotionClock},
    state::TuiState,
    task_dock::{MAX_DOCK_VISIBLE_ROWS, TaskDockEntry, TaskDockFilter},
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor,
};
use merry::process::BackgroundProcessState;
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

/// Pointer action resolved from a click inside the inline Tasks & Subagents dock
/// or the compact merged Activity Strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskDockPointer {
    ToggleExpanded,
    SelectFilter(TaskDockFilter),
    InspectBackgroundProcess(String),
    StopBackgroundProcess(String),
    InspectSubagent(String),
    CloseSubagent(String),
    OpenActivityTab(ActivityDockTab),
    CollapseActivity,
}

/// Single-pass, acyclic baseline predicate for `TaskDock` visibility (evaluated
/// strictly before `split_dock_region` and `adjust_body_scroll`).
pub(crate) fn should_show_task_dock(
    state: &TuiState,
    timeline: &super::timeline_cache::TimelineLayoutSnapshot,
    baseline_scroll: usize,
    baseline_height: u16,
) -> bool {
    if state.task_dock().has_running_background_processes() {
        return true;
    }
    let viewport_end = baseline_scroll.saturating_add(usize::from(baseline_height));
    let mut found_active_card = false;
    for (index, item) in state.timeline().iter().enumerate() {
        let active = match item {
            crate::tui::state::TimelineItem::SubagentCrew(crew) => {
                super::subagent_crew::subagent_crew_has_active(state, crew)
            }
            crate::tui::state::TimelineItem::Subagent { agent_id, .. } => state
                .subagent_by_id(agent_id)
                .is_some_and(crate::tui::subagent_view::SubagentEntry::has_active_work),
            _ => false,
        };
        if !active {
            continue;
        }
        found_active_card = true;
        let (start, end) = timeline
            .item_content_visual_range(index)
            .unwrap_or_else(|| {
                let s = timeline.item_visual_starts.get(index).copied().unwrap_or(0);
                (s, s.saturating_add(timeline.item_height(index)))
            });
        if end <= baseline_scroll || start >= viewport_end {
            return true;
        }
    }
    !found_active_card && state.has_active_subagents()
}

/// Splits the timeline area beneath any sticky user box into `(dock, body)`.
///
/// Returns an empty `dock` rectangle whenever `show_task_dock` is false or there
/// are no dockable tasks so normal sessions incur zero visual overhead.
pub(crate) fn split_dock_region(
    state: &TuiState,
    available: Rect,
    show_task_dock: bool,
) -> (Rect, Rect) {
    if !show_task_dock {
        return (Rect::default(), available);
    }
    super::activity_strip::carve_top_dock(available, dock_height(state, available.height))
}

/// Advances the timeline body scroll by the rows consumed by the inline dock
/// only when remaining rows overflow `body_height`, keeping newly anchored
/// turns at the top of `body` and long followed turns flush with the bottom.
pub(crate) fn adjust_body_scroll(
    base_body_scroll: usize,
    available_height: u16,
    body_height: u16,
    total_rows: usize,
) -> usize {
    let reserved = usize::from(available_height.saturating_sub(body_height));
    if reserved == 0 {
        return base_body_scroll;
    }
    let overflow =
        total_rows.saturating_sub(base_body_scroll.saturating_add(usize::from(body_height)));
    base_body_scroll.saturating_add(reserved.min(overflow))
}

fn dock_height(state: &TuiState, available_height: u16) -> u16 {
    let counts = state.task_dock().counts(state.subagents());
    if counts.total == 0 || available_height < 2 {
        return 0;
    }
    if !state.task_dock().is_expanded() {
        return 1;
    }
    super::activity_strip::drawer_height(
        state.task_dock().entries(state.subagents()).len(),
        MAX_DOCK_VISIBLE_ROWS,
        available_height,
    )
}

/// Paints the persistent 1-row collapsed strip or bounded 5-row expanded drawer.
pub(crate) fn render_task_dock(frame: &mut Frame<'_>, state: &TuiState, area: Rect) {
    if area.is_empty() {
        return;
    }
    let counts = state.task_dock().counts(state.subagents());
    if counts.total == 0 {
        return;
    }
    let clock = MotionClock::now();
    let header_area = Rect::new(area.x, area.y, area.width, 1);

    if !state.task_dock().is_expanded() || area.height == 1 {
        let line = collapsed_dock_line(state, counts, clock, area.width);
        frame.render_widget(Paragraph::new(line), header_area);
        return;
    }

    let entries = state.task_dock().entries(state.subagents());
    let list_rows = usize::from(area.height.saturating_sub(2)).min(MAX_DOCK_VISIBLE_ROWS);
    let scroll = state
        .task_dock()
        .scroll()
        .min(entries.len().saturating_sub(list_rows));
    let header_line = expanded_dock_header_line(
        state,
        counts,
        entries.len(),
        scroll,
        list_rows,
        clock,
        area.width,
    );
    frame.render_widget(Paragraph::new(header_line), header_area);

    render_task_drawer_body(frame, state, &entries, scroll, list_rows, clock, area);
}

pub(super) fn render_task_drawer_body(
    frame: &mut Frame<'_>,
    state: &TuiState,
    entries: &[TaskDockEntry],
    scroll: usize,
    list_rows: usize,
    clock: MotionClock,
    area: Rect,
) {
    let list_y = area.y.saturating_add(1);
    if entries.is_empty() && list_rows > 0 {
        let empty_line = Line::from(Span::styled(
            "  No matching tasks in this filter.".to_owned(),
            semantic_style(state, SemanticColor::Muted),
        ));
        frame.render_widget(
            Paragraph::new(empty_line),
            Rect::new(area.x, list_y, area.width, 1),
        );
    } else {
        for (offset, entry) in entries.iter().skip(scroll).take(list_rows).enumerate() {
            let row_y = list_y.saturating_add(u16::try_from(offset).unwrap_or(0));
            if row_y >= area.bottom().saturating_sub(1) {
                break;
            }
            let line = dock_entry_line(state, entry, clock, area.width);
            frame.render_widget(
                Paragraph::new(line),
                Rect::new(area.x, row_y, area.width, 1),
            );
        }
    }

    if area.height >= 2 {
        let divider_y = area.bottom().saturating_sub(1);
        let divider = Line::from(Span::styled(
            "─".repeat(usize::from(area.width)),
            semantic_style(state, SemanticColor::Border),
        ));
        frame.render_widget(
            Paragraph::new(divider),
            Rect::new(area.x, divider_y, area.width, 1),
        );
    }
}

/// Resolves a mouse click inside `area` into a [`TaskDockPointer`].
pub(crate) fn dock_mouse_down(
    state: &TuiState,
    area: Rect,
    position: Position,
) -> Option<TaskDockPointer> {
    if area.is_empty() || !area.contains(position) {
        return None;
    }
    let counts = state.task_dock().counts(state.subagents());
    if counts.total == 0 {
        return None;
    }
    if !state.task_dock().is_expanded() || area.height == 1 {
        return Some(TaskDockPointer::ToggleExpanded);
    }
    if position.y == area.y {
        let rel_x = usize::from(position.x.saturating_sub(area.x));
        for (filter, start, end) in expanded_filter_hit_ranges(counts) {
            if (start..end).contains(&rel_x) {
                return Some(TaskDockPointer::SelectFilter(filter));
            }
        }
        return Some(TaskDockPointer::ToggleExpanded);
    }
    // Bottom hairline row is decorative.
    if position.y == area.bottom().saturating_sub(1) {
        return None;
    }
    let entries = state.task_dock().entries(state.subagents());
    task_entry_mouse_down(state, &entries, area, position)
}

pub(super) fn task_entry_mouse_down(
    state: &TuiState,
    entries: &[TaskDockEntry],
    area: Rect,
    position: Position,
) -> Option<TaskDockPointer> {
    let row_index = usize::from(position.y.saturating_sub(area.y.saturating_add(1)));
    let list_rows = usize::from(area.height.saturating_sub(2)).min(MAX_DOCK_VISIBLE_ROWS);
    let scroll = state
        .task_dock()
        .scroll()
        .min(entries.len().saturating_sub(list_rows));
    let entry = entries.get(scroll.saturating_add(row_index))?;
    let rel_x = usize::from(position.x.saturating_sub(area.x));
    let width = usize::from(area.width);
    match entry {
        TaskDockEntry::Background(summary) => {
            let id = summary.id().as_str().to_owned();
            if matches!(summary.state(), BackgroundProcessState::Running { .. })
                && width >= 18
                && rel_x >= width.saturating_sub(6)
            {
                Some(TaskDockPointer::StopBackgroundProcess(id))
            } else {
                Some(TaskDockPointer::InspectBackgroundProcess(id))
            }
        }
        TaskDockEntry::Subagent {
            agent_id,
            phase,
            descendants,
            ..
        } => {
            if !phase.is_active()
                && descendants.active == 0
                && width >= 24
                && rel_x >= width.saturating_sub(7)
            {
                Some(TaskDockPointer::CloseSubagent(agent_id.clone()))
            } else {
                Some(TaskDockPointer::InspectSubagent(agent_id.clone()))
            }
        }
    }
}

fn collapsed_dock_line(
    state: &TuiState,
    counts: crate::tui::task_dock::TaskDockCounts,
    clock: MotionClock,
    width: u16,
) -> Line<'static> {
    let max_width = usize::from(width);
    let chevron_style = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    let muted = semantic_style(state, SemanticColor::Muted);
    let secondary = semantic_style(state, SemanticColor::TextSecondary);
    let badge = format!("[Tasks {} ▸]", counts.total);
    let badge_w = UnicodeWidthStr::width(badge.as_str());

    let mut left_spans = if counts.running > 0 {
        let spinner = motion::spinner_glyph(Duration::from_millis(clock.millis()));
        let mut active_parts = Vec::new();
        if counts.background_running > 0 {
            active_parts.push(format!("{} bg", counts.background_running));
        }
        if counts.subagents_running > 0 {
            let noun = if counts.subagents_running == 1 {
                "agent"
            } else {
                "agents"
            };
            active_parts.push(format!("{} {noun}", counts.subagents_running));
        }
        let headline = if active_parts.len() > 1 {
            format!("{} running ({})", counts.running, active_parts.join(" · "))
        } else {
            format!("{} running", counts.running)
        };
        let mut spans = vec![
            Span::styled("▸ ".to_owned(), chevron_style),
            Span::styled(format!("{spinner} "), chevron_style),
            Span::styled(headline, chevron_style),
        ];

        let entries = state.task_dock().entries(state.subagents());
        let used_prefix: usize = spans.iter().map(Span::width).sum();
        let preview_budget = max_width
            .saturating_sub(used_prefix)
            .saturating_sub(badge_w + 5);
        if preview_budget >= 10
            && let Some(first) = entries.first()
        {
            let preview = compact_entry_preview(first, counts.total);
            spans.push(Span::styled(" · ".to_owned(), muted));
            spans.push(Span::styled(
                truncate_columns(&preview, preview_budget),
                secondary,
            ));
        }
        motion::flow_running_spans(
            spans,
            state.theme(),
            state.theme().color(SemanticColor::Muted),
            clock,
            state.animations_enabled(),
        )
    } else {
        let mut breakdown = Vec::new();
        if counts.background_total > 0 {
            breakdown.push(format!("{} bg", counts.background_total));
        }
        if counts.subagents_total > 0 {
            let noun = if counts.subagents_total == 1 {
                "agent"
            } else {
                "agents"
            };
            breakdown.push(format!("{} {noun}", counts.subagents_total));
        }
        let summary = format!(
            "All {} tasks done ({})",
            counts.total,
            breakdown.join(" · ")
        );
        vec![
            Span::styled("▸ ".to_owned(), chevron_style),
            Span::styled(
                "✓ ".to_owned(),
                semantic_style(state, SemanticColor::Success).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate_columns(&summary, max_width.saturating_sub(badge_w + 6).max(8)),
                secondary,
            ),
        ]
    };

    let used: usize = left_spans.iter().map(Span::width).sum();
    if max_width >= used + badge_w + 2 {
        let gap = max_width.saturating_sub(used + badge_w);
        left_spans.push(Span::raw(" ".repeat(gap)));
        left_spans.push(Span::styled(badge, chevron_style));
    }
    Line::from(left_spans)
}

fn compact_entry_preview(first: &TaskDockEntry, total: usize) -> String {
    let base = match first {
        TaskDockEntry::Background(summary) => {
            let cmd = summary
                .command()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            format!("{}: {}", summary.display_label(), cmd)
        }
        TaskDockEntry::Subagent {
            agent_id,
            display_name,
            summary,
            phase,
            ..
        } => {
            let label = display_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(agent_id.as_str());
            let trimmed = summary.trim();
            if trimmed.is_empty() {
                format!("{label}: {}", phase.label().to_ascii_lowercase())
            } else {
                format!("{label}: {trimmed}")
            }
        }
    };
    if total > 1 {
        format!("{base}  (+{})", total - 1)
    } else {
        base
    }
}

fn expanded_filter_labels(
    counts: crate::tui::task_dock::TaskDockCounts,
) -> Vec<(TaskDockFilter, String)> {
    let mut items = vec![
        (TaskDockFilter::All, format!("[All {}]", counts.total)),
        (
            TaskDockFilter::Running,
            format!("[Running {}]", counts.running),
        ),
    ];
    if counts.background_total > 0 {
        items.push((
            TaskDockFilter::Background,
            format!("[BG {}]", counts.background_total),
        ));
    }
    if counts.subagents_total > 0 {
        items.push((
            TaskDockFilter::Subagents,
            format!("[Agents {}]", counts.subagents_total),
        ));
    }
    items
}

fn expanded_filter_hit_ranges(
    counts: crate::tui::task_dock::TaskDockCounts,
) -> Vec<(TaskDockFilter, usize, usize)> {
    // Prefix: "▾ Tasks  " = 9 cols (width of "▾ " + "Tasks  ").
    let mut x = 9usize;
    let mut ranges = Vec::new();
    for (filter, label) in expanded_filter_labels(counts) {
        let w = UnicodeWidthStr::width(label.as_str());
        ranges.push((filter, x, x + w));
        x += w + 1;
    }
    ranges
}

fn expanded_dock_header_line(
    state: &TuiState,
    counts: crate::tui::task_dock::TaskDockCounts,
    filtered_total: usize,
    scroll: usize,
    list_rows: usize,
    _clock: MotionClock,
    width: u16,
) -> Line<'static> {
    let max_width = usize::from(width);
    let focus = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    let muted = semantic_style(state, SemanticColor::Muted);
    let active_filter = state.task_dock().filter();

    let mut spans = vec![
        Span::styled("▾ ".to_owned(), focus),
        Span::styled("Tasks  ".to_owned(), focus),
    ];
    for (filter, label) in expanded_filter_labels(counts) {
        let style = if filter == active_filter {
            focus
        } else {
            muted
        };
        spans.push(Span::styled(label, style));
        spans.push(Span::raw(" "));
    }

    let range_text = if filtered_total > list_rows && list_rows > 0 {
        let start = scroll + 1;
        let end = (scroll + list_rows).min(filtered_total);
        format!("{start}–{end}/{filtered_total}  [Collapse]")
    } else {
        "[Collapse]".to_owned()
    };
    let right_w = UnicodeWidthStr::width(range_text.as_str());
    let used: usize = spans.iter().map(Span::width).sum();
    if max_width > used + right_w {
        spans.push(Span::raw(
            " ".repeat(max_width.saturating_sub(used + right_w)),
        ));
        spans.push(Span::styled(range_text, muted));
    }
    Line::from(spans)
}

fn dock_entry_line(
    state: &TuiState,
    entry: &TaskDockEntry,
    clock: MotionClock,
    width: u16,
) -> Line<'static> {
    let max_width = usize::from(width);
    let muted = semantic_style(state, SemanticColor::Muted);
    let secondary = semantic_style(state, SemanticColor::TextSecondary);
    match entry {
        TaskDockEntry::Background(summary) => {
            let running = matches!(summary.state(), BackgroundProcessState::Running { .. });
            let glyph = if running {
                motion::spinner_glyph(Duration::from_millis(clock.millis()))
            } else if matches!(summary.state(), BackgroundProcessState::Exited { code: 0 }) {
                "✓"
            } else {
                "✗"
            };
            let status_color = if running {
                SemanticColor::Focus
            } else if matches!(summary.state(), BackgroundProcessState::Exited { code: 0 }) {
                SemanticColor::Success
            } else {
                SemanticColor::Warning
            };
            let truncated_label = truncate_columns(summary.display_label(), 20);
            let label_w = UnicodeWidthStr::width(truncated_label.as_str());
            let id_text = format!(
                "{truncated_label}{}",
                " ".repeat(8usize.saturating_sub(label_w))
            );
            let state_text = format!("{:<18}", summary.state().label());
            let action_text = if running { "[View] [Stop]" } else { "[View]" };
            let action_w = UnicodeWidthStr::width(action_text);

            let mut spans = vec![
                Span::raw("  "),
                Span::styled(
                    format!("{glyph} "),
                    semantic_style(state, status_color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    id_text,
                    semantic_style(state, SemanticColor::ToolKeyword).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(state_text, semantic_style(state, status_color)),
            ];
            let used: usize = spans.iter().map(Span::width).sum();
            let cmd_budget = max_width.saturating_sub(used).saturating_sub(action_w + 3);
            if cmd_budget >= 6 {
                let cmd = summary
                    .command()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                spans.push(Span::styled(truncate_columns(&cmd, cmd_budget), secondary));
            }
            if running {
                spans = motion::flow_running_spans(
                    spans,
                    state.theme(),
                    state.theme().color(SemanticColor::Muted),
                    clock,
                    state.animations_enabled(),
                );
            }
            let used_after: usize = spans.iter().map(Span::width).sum();
            if max_width > used_after + action_w {
                spans.push(Span::raw(
                    " ".repeat(max_width.saturating_sub(used_after + action_w)),
                ));
                if running {
                    spans.push(Span::styled(
                        "[View] ".to_owned(),
                        semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD),
                    ));
                    spans.push(Span::styled(
                        "[Stop]".to_owned(),
                        semantic_style(state, SemanticColor::Error).add_modifier(Modifier::BOLD),
                    ));
                } else {
                    spans.push(Span::styled("[View]".to_owned(), muted));
                }
            }
            Line::from(spans)
        }
        TaskDockEntry::Subagent {
            agent_id,
            display_name,
            phase,
            summary,
            descendants,
            ..
        } => {
            let glyph = phase.glyph(clock);
            let color = phase.color();
            let active_work = phase.is_active() || descendants.active > 0;
            let can_close = !active_work;
            let action_text = if can_close {
                "[Inspect ▸] [Close]"
            } else {
                "[Inspect ▸]"
            };
            let action_w = UnicodeWidthStr::width(action_text);
            let raw_label = display_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(agent_id.as_str());
            let truncated_label = truncate_columns(raw_label, 24);
            let label_w = UnicodeWidthStr::width(truncated_label.as_str());
            let label_pad = " ".repeat(10usize.saturating_sub(label_w));
            let mut spans = vec![
                Span::raw("  "),
                Span::styled(
                    format!("{glyph} "),
                    semantic_style(state, color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{truncated_label}{label_pad}"),
                    semantic_style(state, SemanticColor::Heading).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("{:<10}", phase.label().to_ascii_lowercase()),
                    semantic_style(state, color),
                ),
            ];
            if let Some(badge) = descendants.badge_label() {
                spans.push(Span::styled(
                    format!("{badge} "),
                    semantic_style(state, descendants.badge_color()).add_modifier(Modifier::BOLD),
                ));
            }
            let used: usize = spans.iter().map(Span::width).sum();
            let summary_budget = max_width.saturating_sub(used).saturating_sub(action_w + 3);
            if summary_budget >= 6 && !summary.trim().is_empty() {
                spans.push(Span::styled(
                    truncate_columns(summary.trim(), summary_budget),
                    secondary,
                ));
            }
            if active_work {
                spans = motion::flow_running_spans(
                    spans,
                    state.theme(),
                    state.theme().color(SemanticColor::Muted),
                    clock,
                    state.animations_enabled(),
                );
            }
            let used_after: usize = spans.iter().map(Span::width).sum();
            if max_width > used_after + action_w {
                spans.push(Span::raw(
                    " ".repeat(max_width.saturating_sub(used_after + action_w)),
                ));
                if can_close {
                    spans.push(Span::styled(
                        "[Inspect ▸] ".to_owned(),
                        semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD),
                    ));
                    spans.push(Span::styled("[Close]".to_owned(), muted));
                } else {
                    spans.push(Span::styled(
                        action_text.to_owned(),
                        semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD),
                    ));
                }
            }
            Line::from(spans)
        }
    }
}
