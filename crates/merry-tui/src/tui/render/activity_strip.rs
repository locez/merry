//! Compact merged Activity Strip (`TaskDock` + `TodoDock`) for `Compact` and
//! `Cramped` viewports: 1-row capsule + mutually exclusive tabbed drawer.

use super::task_dock::{
    TaskDockPointer, render_task_dock, render_task_drawer_body, split_dock_region,
    task_entry_mouse_down,
};
use crate::tui::{
    layout::{HeightClass, ViewportProfile},
    motion::{self, MotionClock},
    state::TuiState,
    task_dock::{MAX_DOCK_VISIBLE_ROWS, TaskDockFilter},
    text_wrap::{semantic_style, truncate_columns},
    theme::SemanticColor,
    todo_dock::{
        MAX_TODO_VISIBLE_ROWS, render_todo_dock, render_todo_drawer_body, split_todo_dock_region,
        todo_in_progress_glyph,
    },
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
};
use std::{ops::Range, time::Duration};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivityDockTab {
    Tasks,
    Todos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActivityDockLayout {
    pub(crate) merged: bool,
    pub(crate) task_rect: Rect,
    pub(crate) todo_rect: Rect,
    pub(crate) body: Rect,
}

pub(crate) fn merged_active_tab(state: &TuiState, profile: ViewportProfile) -> ActivityDockTab {
    if state.todo_dock().is_expanded_for(profile) && !state.task_dock().is_expanded() {
        ActivityDockTab::Todos
    } else {
        ActivityDockTab::Tasks
    }
}

pub(crate) fn drawer_height(count: usize, cap: usize, available_height: u16) -> u16 {
    let rows = if available_height <= 3 {
        0
    } else {
        count
            .max(1)
            .min(usize::from(available_height.saturating_sub(4)).clamp(1, cap))
    };
    u16::try_from(rows.saturating_add(2))
        .unwrap_or(u16::MAX)
        .min(available_height.saturating_sub(1).max(1))
}

pub(crate) fn carve_top_dock(available: Rect, height: u16) -> (Rect, Rect) {
    if height == 0 || available.width == 0 {
        return (Rect::default(), available);
    }
    let reserved = height
        .saturating_add(u16::from(available.height > height + 1))
        .min(available.height);
    let dock = Rect::new(available.x, available.y, available.width, height);
    let body = Rect::new(
        available.x,
        available.y + reserved,
        available.width,
        available.height - reserved,
    );
    (dock, body)
}

pub(crate) fn split_activity_docks(
    state: &TuiState,
    available: Rect,
    profile: ViewportProfile,
    show_task_dock: bool,
) -> ActivityDockLayout {
    let task_total = if show_task_dock {
        state.task_dock().counts(state.subagents()).total
    } else {
        0
    };
    let (has_tasks, has_todos) = (task_total > 0, !state.todo_dock().is_empty());
    let cramped = matches!(profile.height, HeightClass::Cramped);
    let merged = profile.uses_compact_activity_strip() && has_tasks && has_todos;
    if merged || cramped {
        let expanded = merged
            && !cramped
            && (state.task_dock().is_expanded() || state.todo_dock().is_expanded_for(profile));
        let height = if available.width == 0 || available.height < 2 || (!has_tasks && !has_todos) {
            0
        } else if !expanded {
            1
        } else {
            let (count, cap) = match merged_active_tab(state, profile) {
                ActivityDockTab::Tasks => (task_total, MAX_DOCK_VISIBLE_ROWS),
                ActivityDockTab::Todos => (state.todo_dock().items().len(), MAX_TODO_VISIBLE_ROWS),
            };
            drawer_height(count, cap, available.height)
        };
        let (dock, body) = carve_top_dock(available, height);
        return ActivityDockLayout {
            merged,
            task_rect: if merged || has_tasks {
                dock
            } else {
                Rect::default()
            },
            todo_rect: if !merged && has_todos {
                dock
            } else {
                Rect::default()
            },
            body,
        };
    }
    let (task_rect, after_task) = split_dock_region(state, available, show_task_dock);
    let (todo_rect, body) = split_todo_dock_region(state, after_task, profile);
    ActivityDockLayout {
        merged: false,
        task_rect,
        todo_rect,
        body,
    }
}

pub(crate) fn render_activity_docks(
    frame: &mut Frame<'_>,
    state: &TuiState,
    layout: ActivityDockLayout,
    profile: ViewportProfile,
) {
    if layout.merged {
        render_merged_activity_dock(frame, state, layout.task_rect, profile);
    } else {
        render_task_dock(frame, state, layout.task_rect);
        render_todo_dock(frame, state, layout.todo_rect, profile);
    }
}

pub(crate) fn merged_dock_mouse_down(
    state: &TuiState,
    area: Rect,
    profile: ViewportProfile,
    position: Position,
) -> Option<TaskDockPointer> {
    if area.is_empty() || !area.contains(position) || matches!(profile.height, HeightClass::Cramped)
    {
        return None;
    }
    let (expanded, active) = (area.height > 1, merged_active_tab(state, profile));
    if position.y == area.y {
        let rel_x = usize::from(position.x - area.x);
        let (_, _, tasks_r, todos_r) =
            merged_tab_geometry(state, expanded, active, MotionClock::now(), area.width);
        let hit = tasks_r
            .contains(&rel_x)
            .then_some(ActivityDockTab::Tasks)
            .or_else(|| todos_r.contains(&rel_x).then_some(ActivityDockTab::Todos));
        return Some(match (expanded, hit) {
            (false, _) => TaskDockPointer::OpenActivityTab(hit.unwrap_or(ActivityDockTab::Tasks)),
            (true, Some(tab)) if tab != active => TaskDockPointer::OpenActivityTab(tab),
            (true, _) => TaskDockPointer::CollapseActivity,
        });
    }
    if expanded && position.y + 1 < area.bottom() && active == ActivityDockTab::Tasks {
        let entries = state
            .task_dock()
            .entries_for_filter(state.subagents(), TaskDockFilter::All);
        return task_entry_mouse_down(state, &entries, area, position);
    }
    None
}

fn merged_tab_geometry(
    state: &TuiState,
    expanded: bool,
    active: ActivityDockTab,
    clock: MotionClock,
    width: u16,
) -> (String, String, Range<usize>, Range<usize>) {
    let mark = |tab| {
        if expanded && active == tab {
            "▌ "
        } else {
            ""
        }
    };
    let tasks = format!(
        "[{}Tasks {}]",
        mark(ActivityDockTab::Tasks),
        state.task_dock().counts(state.subagents()).total
    );
    let todo_indicator = if state.todo_dock().has_in_progress() {
        format!("{} ", todo_in_progress_glyph(state, clock))
    } else {
        String::new()
    };
    let todos = format!(
        "[{}{}Todos {}/{}]",
        mark(ActivityDockTab::Todos),
        todo_indicator,
        state.todo_dock().completed_count(),
        state.todo_dock().items().len()
    );
    let (tw, dw) = (tasks.as_str().width(), todos.as_str().width());
    let start = if expanded || usize::from(width) < tw + dw + 5 {
        2
    } else {
        usize::from(width) - tw - dw - 1
    };
    (
        tasks,
        todos,
        start..start + tw,
        start + tw + 1..start + tw + 1 + dw,
    )
}

fn render_merged_activity_dock(
    frame: &mut Frame<'_>,
    state: &TuiState,
    area: Rect,
    profile: ViewportProfile,
) {
    if area.is_empty() {
        return;
    }
    let clock = MotionClock::now();
    let focus = semantic_style(state, SemanticColor::Focus).add_modifier(Modifier::BOLD);
    let muted = semantic_style(state, SemanticColor::Muted);
    let (expanded, active) = (area.height > 1, merged_active_tab(state, profile));
    let (tasks_lbl, todos_lbl, tasks_r, _) =
        merged_tab_geometry(state, expanded, active, clock, area.width);
    let (ts, ds) = match (expanded, active) {
        (true, ActivityDockTab::Tasks) => (focus, muted),
        (true, ActivityDockTab::Todos) => (muted, focus),
        (false, _) => (focus, focus),
    };
    let mut header = vec![Span::styled(if expanded { "▾ " } else { "▸ " }, focus)];
    if !expanded && let Some(budget) = tasks_r.start.checked_sub(3).filter(|&b| b >= 4) {
        let counts = state.task_dock().counts(state.subagents());
        let lead = if counts.running > 0 {
            format!(
                "{} {} running",
                motion::spinner_glyph(Duration::from_millis(clock.millis())),
                counts.running
            )
        } else {
            format!("✓ {} done", counts.total)
        };
        header.push(Span::styled(
            truncate_columns(&lead, budget),
            semantic_style(state, SemanticColor::TextSecondary),
        ));
    }
    let pad = tasks_r
        .start
        .saturating_sub(header.iter().map(Span::width).sum());
    if pad > 0 {
        header.push(Span::raw(" ".repeat(pad)));
    }
    header.extend([
        Span::styled(tasks_lbl, ts),
        Span::raw(" "),
        Span::styled(todos_lbl, ds),
    ]);
    let used: usize = header.iter().map(Span::width).sum();
    if expanded && usize::from(area.width) > used + 4 {
        header.extend([
            Span::raw(" ".repeat(usize::from(area.width) - used - 3)),
            Span::styled("[×]", muted),
        ]);
    }
    frame.render_widget(
        Paragraph::new(Line::from(header)),
        Rect::new(area.x, area.y, area.width, 1),
    );
    if !expanded {
        return;
    }
    let rows = usize::from(area.height.saturating_sub(2));
    match active {
        ActivityDockTab::Tasks => {
            let entries = state
                .task_dock()
                .entries_for_filter(state.subagents(), TaskDockFilter::All);
            let limit = rows.min(MAX_DOCK_VISIBLE_ROWS);
            let scroll = state
                .task_dock()
                .scroll()
                .min(entries.len().saturating_sub(limit));
            render_task_drawer_body(frame, state, &entries, scroll, limit, clock, area);
        }
        ActivityDockTab::Todos => {
            let dock = state.todo_dock();
            let limit = rows.min(MAX_TODO_VISIBLE_ROWS);
            let scroll = dock.scroll().min(dock.items().len().saturating_sub(limit));
            render_todo_drawer_body(frame, state, scroll, limit, clock, area);
        }
    }
}
