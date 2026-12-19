//! Compact collapsible inline Todo checklist strip, matching Merry's `TaskDock`
//! visual language (zero height when empty, 1-row collapsed, bounded 5-row
//! scrollable drawer when expanded).

use crate::tui::{
    layout::{HeightClass, ViewportProfile},
    motion::{self, MotionClock},
    state::TuiState,
    text_wrap::{semantic_style, truncate_columns},
    theme::{SemanticColor, ThemeMotionMode},
};
use merry::events::{TodoItem, TodoStatus};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

pub(crate) const MAX_TODO_VISIBLE_ROWS: usize = 5;
const PROGRESS_BAR_COLS: usize = 6;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TodoDockState {
    items: Vec<TodoItem>,
    user_expanded: Option<bool>,
    scroll: usize,
}

impl TodoDockState {
    pub(crate) fn items(&self) -> &[TodoItem] {
        &self.items
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn set_items(&mut self, items: Vec<TodoItem>) {
        if self.items == items {
            return;
        }
        let had_incomplete = self.has_incomplete_items();
        let prev_active = self
            .in_progress_index()
            .map(|i| (i, self.items[i].id.as_str()));
        let next_active = items
            .iter()
            .position(|item| item.status == TodoStatus::InProgress)
            .map(|i| (i, items[i].id.as_str()));
        let active_changed = prev_active != next_active;

        self.items = items;
        if self.items.is_empty() {
            self.user_expanded = None;
            self.scroll = 0;
            return;
        }
        if !self.has_incomplete_items() {
            if had_incomplete {
                self.user_expanded = None;
                self.scroll = 0;
            } else {
                let max_scroll = self.items.len().saturating_sub(MAX_TODO_VISIBLE_ROWS);
                self.scroll = self.scroll.min(max_scroll);
            }
            return;
        }
        if !had_incomplete && self.user_expanded == Some(true) {
            self.user_expanded = None;
        }
        let max_scroll = self.items.len().saturating_sub(MAX_TODO_VISIBLE_ROWS);
        self.scroll = self.scroll.min(max_scroll);
        if active_changed {
            self.scroll_in_progress_into_view();
        }
    }

    pub(crate) fn is_expanded_for(&self, profile: ViewportProfile) -> bool {
        if self.items.is_empty() || matches!(profile.height, HeightClass::Cramped) {
            return false;
        }
        self.user_expanded
            .unwrap_or_else(|| self.default_expanded_for(profile))
    }

    pub(crate) fn set_expanded_for(&mut self, profile: ViewportProfile, expanded: bool) {
        if matches!(profile.height, HeightClass::Cramped)
            || self.is_expanded_for(profile) == expanded
        {
            return;
        }
        self.user_expanded = if expanded == self.default_expanded_for(profile) {
            None
        } else {
            Some(expanded)
        };
        if expanded {
            self.scroll_in_progress_into_view();
        } else {
            self.scroll = 0;
        }
    }

    pub(crate) fn toggle_expanded_for(&mut self, profile: ViewportProfile) {
        self.set_expanded_for(profile, !self.is_expanded_for(profile));
    }

    pub(crate) fn on_compact_strip_mode_changed(&mut self, prev_compact: bool, next_compact: bool) {
        if prev_compact != next_compact && self.user_expanded == Some(true) {
            self.user_expanded = None;
        }
    }

    fn default_expanded_for(&self, profile: ViewportProfile) -> bool {
        !profile.uses_compact_activity_strip() && self.has_incomplete_items()
    }

    fn scroll_in_progress_into_view(&mut self) {
        let max_scroll = self.items.len().saturating_sub(MAX_TODO_VISIBLE_ROWS);
        self.scroll = self.scroll.min(max_scroll);
        if let Some(idx) = self.in_progress_index() {
            if idx < self.scroll {
                self.scroll = idx;
            } else if idx >= self.scroll + MAX_TODO_VISIBLE_ROWS {
                self.scroll = (idx + 1)
                    .saturating_sub(MAX_TODO_VISIBLE_ROWS)
                    .min(max_scroll);
            }
        }
    }

    pub(crate) fn scroll(&self) -> usize {
        self.scroll
    }

    pub(crate) fn scroll_by(&mut self, delta: isize, visible_rows: usize) {
        let max_scroll = self.items.len().saturating_sub(visible_rows);
        if delta < 0 {
            self.scroll = self.scroll.saturating_sub(delta.unsigned_abs());
        } else {
            self.scroll = self
                .scroll
                .saturating_add(delta.unsigned_abs())
                .min(max_scroll);
        }
    }

    pub(crate) fn completed_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.status == TodoStatus::Completed)
            .count()
    }

    pub(crate) fn has_in_progress(&self) -> bool {
        self.in_progress_index().is_some()
    }

    fn has_incomplete_items(&self) -> bool {
        self.items
            .iter()
            .any(|item| matches!(item.status, TodoStatus::Pending | TodoStatus::InProgress))
    }

    fn in_progress_index(&self) -> Option<usize> {
        self.items
            .iter()
            .position(|item| item.status == TodoStatus::InProgress)
    }
}

fn todo_motion_active(state: &TuiState) -> bool {
    state.animations_enabled() && (state.is_active_run() || state.has_active_subagents())
}

pub(crate) fn todo_in_progress_glyph(state: &TuiState, clock: MotionClock) -> &'static str {
    if todo_motion_active(state) {
        motion::spinner_glyph(Duration::from_millis(clock.millis()))
    } else {
        "◈"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TodoDockPointer {
    ToggleExpanded,
}

pub(crate) fn split_todo_dock_region(
    state: &TuiState,
    available: Rect,
    profile: ViewportProfile,
) -> (Rect, Rect) {
    crate::tui::render::activity_strip::carve_top_dock(
        available,
        todo_dock_height(state, available.height, profile),
    )
}

fn todo_dock_height(state: &TuiState, available_height: u16, profile: ViewportProfile) -> u16 {
    if state.todo_dock().is_empty() || available_height < 2 {
        return 0;
    }
    if !state.todo_dock().is_expanded_for(profile) {
        return 1;
    }
    crate::tui::render::activity_strip::drawer_height(
        state.todo_dock().items().len(),
        MAX_TODO_VISIBLE_ROWS,
        available_height,
    )
}

pub(crate) fn render_todo_dock(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    profile: ViewportProfile,
) {
    if area.is_empty() || state.todo_dock().is_empty() {
        return;
    }
    let clock = MotionClock::now();
    let header_area = Rect::new(area.x, area.y, area.width, 1);
    let surface_style = state.theme().bg_style(SemanticColor::SurfaceSubtle);
    let dock = state.todo_dock();
    let (total, done) = (dock.items().len(), dock.completed_count());

    if !dock.is_expanded_for(profile) || area.height == 1 {
        let line = collapsed_todo_line(state, done, total, area.width, clock);
        frame.render_widget(Paragraph::new(line).style(surface_style), header_area);
        return;
    }

    let list_rows = usize::from(area.height.saturating_sub(2)).min(MAX_TODO_VISIBLE_ROWS);
    let scroll = dock.scroll().min(total.saturating_sub(list_rows));
    let header_line = expanded_todo_header_line(state, done, total, scroll, list_rows, area.width);
    frame.render_widget(
        Paragraph::new(header_line).style(surface_style),
        header_area,
    );
    render_todo_drawer_body(frame, state, scroll, list_rows, clock, area);
}

pub(crate) fn render_todo_drawer_body(
    frame: &mut Frame<'_>,
    state: &TuiState,
    scroll: usize,
    list_rows: usize,
    clock: MotionClock,
    area: Rect,
) {
    let list_y = area.y.saturating_add(1);
    for (offset, item) in state
        .todo_dock()
        .items()
        .iter()
        .skip(scroll)
        .take(list_rows)
        .enumerate()
    {
        let row_y = list_y.saturating_add(u16::try_from(offset).unwrap_or(0));
        if row_y >= area.bottom().saturating_sub(1) {
            break;
        }
        let (line, row_style) = todo_item_line(state, item, area.width, clock);
        frame.render_widget(
            Paragraph::new(line).style(row_style),
            Rect::new(area.x, row_y, area.width, 1),
        );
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

pub(crate) fn todo_dock_mouse_down(
    state: &TuiState,
    area: Rect,
    profile: ViewportProfile,
    position: Position,
) -> Option<TodoDockPointer> {
    if area.is_empty()
        || !area.contains(position)
        || state.todo_dock().is_empty()
        || matches!(profile.height, HeightClass::Cramped)
    {
        return None;
    }
    (!state.todo_dock().is_expanded_for(profile) || position.y == area.y)
        .then_some(TodoDockPointer::ToggleExpanded)
}

fn progress_bar_spans(state: &TuiState, done: usize, total: usize) -> [Span<'static>; 2] {
    let filled = match (done, total) {
        (0, _) | (_, 0) => 0,
        (d, t) if d >= t => PROGRESS_BAR_COLS,
        (d, t) => ((d * PROGRESS_BAR_COLS + t / 2) / t).clamp(1, PROGRESS_BAR_COLS - 1),
    };
    [
        Span::styled(
            "━".repeat(filled),
            semantic_style(state, SemanticColor::Success),
        ),
        Span::styled(
            "─".repeat(PROGRESS_BAR_COLS - filled),
            semantic_style(state, SemanticColor::Muted),
        ),
    ]
}

fn active_todo_spans(
    state: &TuiState,
    content: &str,
    budget: usize,
    clock: MotionClock,
) -> Vec<Span<'static>> {
    let animate = todo_motion_active(state);
    let mut text_style = semantic_style(state, SemanticColor::Heading);
    if !(animate && state.theme().motion_mode() == ThemeMotionMode::AnsiSafe) {
        text_style = text_style.add_modifier(Modifier::BOLD);
    }
    let spans = vec![
        Span::styled(
            format!("{} ", todo_in_progress_glyph(state, clock)),
            semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD),
        ),
        Span::styled(truncate_columns(content, budget), text_style),
    ];
    motion::flow_running_spans(
        spans,
        state.theme(),
        state.theme().color(SemanticColor::Muted),
        clock,
        animate,
    )
}

fn collapsed_todo_line(
    state: &TuiState,
    done: usize,
    total: usize,
    width: u16,
    clock: MotionClock,
) -> Line<'static> {
    let max_width = usize::from(width);
    let focus = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    let ok = semantic_style(state, SemanticColor::Success);
    let badge = format!("[Todos {done}/{total} ▸]");
    let (badge_w, bar_w) = (
        UnicodeWidthStr::width(badge.as_str()),
        PROGRESS_BAR_COLS + 1,
    );
    let show_bar = max_width >= badge_w + bar_w + 18;
    let show_badge = max_width >= badge_w + 6;
    let right_reserved = if show_bar {
        badge_w + bar_w + 2
    } else if show_badge {
        badge_w + 1
    } else {
        0
    };
    let text_budget = max_width.saturating_sub(4 + right_reserved);
    let dock = state.todo_dock();

    let mut spans = vec![Span::styled("▸ ", focus)];
    if let Some(active) = dock.in_progress_index().and_then(|i| dock.items().get(i)) {
        spans.extend(active_todo_spans(
            state,
            &active.content,
            text_budget,
            clock,
        ));
    } else if done == total {
        spans.push(Span::styled("✓ ", ok.add_modifier(Modifier::BOLD)));
        spans.push(Span::styled(
            truncate_columns(&format!("All {total} todos done"), text_budget),
            ok,
        ));
    } else {
        let (glyph, gstyle) = if dock.has_incomplete_items() {
            ("○ ", semantic_style(state, SemanticColor::Muted))
        } else {
            ("✓ ", ok.add_modifier(Modifier::BOLD))
        };
        spans.push(Span::styled(glyph, gstyle));
        spans.push(Span::styled(
            truncate_columns(&format!("{done}/{total} todos complete"), text_budget),
            semantic_style(state, SemanticColor::TextSecondary),
        ));
    }

    let used: usize = spans.iter().map(Span::width).sum();
    let with_bar = show_bar && max_width >= used + bar_w + badge_w + 2;
    let right_w = badge_w + usize::from(with_bar) * bar_w;
    let min_gap = 1 + usize::from(with_bar);
    if show_badge && max_width >= used + right_w + min_gap {
        spans.push(Span::raw(" ".repeat(max_width - used - right_w)));
        if with_bar {
            spans.extend(progress_bar_spans(state, done, total));
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(badge, focus));
    }
    Line::from(spans)
}

fn expanded_todo_header_line(
    state: &TuiState,
    done: usize,
    total: usize,
    scroll: usize,
    list_rows: usize,
    width: u16,
) -> Line<'static> {
    let max_width = usize::from(width);
    let focus = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    let collapse = "[Collapse]";
    let paged = (total > list_rows && list_rows > 0).then(|| {
        format!(
            "{}–{}/{total}  {collapse}",
            scroll + 1,
            (scroll + list_rows).min(total)
        )
    });
    let count = format!("{done}/{total}");
    let paged_w = paged
        .as_deref()
        .map_or(collapse.len(), UnicodeWidthStr::width);

    let mut spans = vec![Span::styled("▾ ", focus), Span::styled("Todos", focus)];
    if max_width >= 10 + PROGRESS_BAR_COLS + count.len() + 2 + paged_w {
        spans.push(Span::raw("  "));
        spans.extend(progress_bar_spans(state, done, total));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            count,
            semantic_style(state, SemanticColor::TextSecondary),
        ));
    } else {
        spans.push(Span::styled(format!(" ({count})"), focus));
    }

    let used: usize = spans.iter().map(Span::width).sum();
    let right = paged
        .as_deref()
        .filter(|r| max_width > used + UnicodeWidthStr::width(*r))
        .or_else(|| (max_width > used + collapse.len()).then_some(collapse));
    if let Some(right) = right {
        let right_w = UnicodeWidthStr::width(right);
        spans.push(Span::raw(" ".repeat(max_width - used - right_w)));
        spans.push(Span::styled(
            right.to_owned(),
            semantic_style(state, SemanticColor::Muted),
        ));
    }
    Line::from(spans)
}

fn todo_item_line(
    state: &TuiState,
    item: &TodoItem,
    width: u16,
    clock: MotionClock,
) -> (Line<'static>, Style) {
    let budget = usize::from(width).saturating_sub(5).max(8);
    if item.status == TodoStatus::InProgress {
        let row_bg = if state.theme().motion_mode() == ThemeMotionMode::LightRgb {
            state.theme().bg_style(SemanticColor::SurfaceSubtle)
        } else {
            state
                .theme()
                .bg_color(SemanticColor::SelectionBackground)
                .or_else(|| state.theme().bg_color(SemanticColor::SurfaceSubtle))
                .map_or(Style::default(), |bg| Style::default().bg(bg))
        };
        let mut spans = vec![Span::styled(
            "▌ ",
            semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD),
        )];
        spans.extend(active_todo_spans(state, &item.content, budget, clock));
        return (Line::from(spans), row_bg);
    }

    let muted = semantic_style(state, SemanticColor::Muted);
    let (glyph, gstyle, tstyle) = match item.status {
        TodoStatus::Completed => (
            "✓ ",
            semantic_style(state, SemanticColor::Success).add_modifier(Modifier::BOLD),
            muted,
        ),
        TodoStatus::Pending => (
            "○ ",
            muted,
            semantic_style(state, SemanticColor::TextSecondary),
        ),
        TodoStatus::Cancelled => (
            "⊘ ",
            muted.add_modifier(Modifier::DIM),
            muted.add_modifier(Modifier::DIM),
        ),
        TodoStatus::InProgress => unreachable!("handled above"),
    };
    (
        Line::from(vec![
            Span::raw("  "),
            Span::styled(glyph, gstyle),
            Span::styled(truncate_columns(&item.content, budget), tstyle),
        ]),
        Style::default(),
    )
}

#[cfg(test)]
#[path = "todo_dock_tests.rs"]
mod tests;
