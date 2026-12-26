//! Pointer hits on the timeline, including the pinned user header.

use super::activity::thinking_fold_hit;
use super::activity_strip::ActivityDockLayout;
use super::sticky::{TimelineScrollSplit, split_timeline_content, timeline_scroll_split};
use super::subagent_crew::{SubagentCrewHit, subagent_crew_hit};
use super::task_dock::{
    ActivityDockTab, TaskDockPointer, adjust_body_scroll, dock_mouse_down, merged_active_tab,
    merged_dock_mouse_down, should_show_task_dock, split_activity_docks,
};
use super::timeline::{
    UserShellCardAction, command_fold_hit, expanded_command_header_at, user_shell_card_hit,
};
use super::timeline_cache::TimelineLayoutSnapshot;
use super::timeline_layout::{timeline_content_region, timeline_layout, timeline_scroll_start};
use crate::tui::{
    copy_controls::{CopyContent, CopyTextError, validate_copy_text},
    layout::ViewportProfile,
    links::HoveredLink,
    state::{TimelineItem, TuiState},
    text_interaction::TextSelection,
};
use ratatui::layout::{Position, Rect, Size};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TimelineMouseDown {
    None,
    Copy(String),
    CopyTooLarge,
    /// Opens or closes a finished command without starting text selection.
    ToggleCommand(usize),
    /// Opens or closes a finished thinking block without starting text selection.
    ToggleThinking(usize),
    /// Opens the interactive Subagent Takeover View for the clicked subagent card.
    InspectSubagent(String),
    /// Handles a click inside the persistent Background Tasks & Subagents dock.
    TaskDock(TaskDockPointer),
    /// Handles a click inside the inline Todo checklist dock.
    TodoDock(crate::tui::todo_dock::TodoDockPointer),
    /// Handles a clickable chip (`[queued ×]`, `[+ quote]`, `[Alt+T full]`) on a user `!` card.
    UserShellAction(UserShellCardAction),
    Select(TextSelection),
}

/// Resolves a timeline press from one cached layout snapshot.
pub(crate) fn timeline_mouse_down(
    state: &TuiState,
    region: Rect,
    terminal_size: Size,
    position: Position,
) -> TimelineMouseDown {
    if !region.contains(position) {
        return TimelineMouseDown::None;
    }
    let profile =
        ViewportProfile::for_area(Rect::new(0, 0, terminal_size.width, terminal_size.height));
    let Some(resolved) = resolve_timeline_docks(state, region, profile) else {
        return TimelineMouseDown::None;
    };
    let (timeline, docks, body_scroll) = (resolved.timeline, resolved.docks, resolved.body_scroll);
    if docks.merged {
        if docks.task_rect.contains(position) {
            return merged_dock_mouse_down(state, docks.task_rect, profile, position)
                .map_or(TimelineMouseDown::None, TimelineMouseDown::TaskDock);
        }
    } else {
        let cramped = matches!(profile.height, crate::tui::layout::HeightClass::Cramped);
        if docks.task_rect.contains(position) {
            return (!cramped)
                .then(|| dock_mouse_down(state, docks.task_rect, position))
                .flatten()
                .map_or(TimelineMouseDown::None, TimelineMouseDown::TaskDock);
        }
        if docks.todo_rect.contains(position) {
            return (!cramped)
                .then(|| {
                    crate::tui::todo_dock::todo_dock_mouse_down(
                        state,
                        docks.todo_rect,
                        profile,
                        position,
                    )
                })
                .flatten()
                .map_or(TimelineMouseDown::None, TimelineMouseDown::TodoDock);
        }
    }
    let body = docks.body;
    if timeline.total_rows() == 0 {
        return TimelineMouseDown::None;
    }
    if let Some(action) = user_shell_card_hit(state, body, &timeline, body_scroll, position) {
        return TimelineMouseDown::UserShellAction(action);
    }
    if let Some(index) = thinking_fold_hit(state, body, &timeline, body_scroll, position) {
        return TimelineMouseDown::ToggleThinking(index);
    }
    if let Some(index) = command_fold_hit(state, body, &timeline, body_scroll, position) {
        return TimelineMouseDown::ToggleCommand(index);
    }
    if body.contains(position)
        && let Some(hit) = subagent_crew_hit(state, body, &timeline, body_scroll, position)
    {
        return match hit {
            SubagentCrewHit::ToggleFold(index) => TimelineMouseDown::ToggleCommand(index),
            SubagentCrewHit::InspectAgent(agent_id) => TimelineMouseDown::InspectSubagent(agent_id),
        };
    }
    if body.contains(position)
        && let Some(agent_id) = subagent_card_hit(state, body, &timeline, body_scroll, position)
    {
        return TimelineMouseDown::InspectSubagent(agent_id);
    }
    if body.contains(position) {
        match copy_target_text(state, &timeline, body, body_scroll, position) {
            Ok(Some(text)) => return TimelineMouseDown::Copy(text),
            Ok(None) => {}
            Err(CopyTextError::TooLarge) => return TimelineMouseDown::CopyTooLarge,
        }
    }
    if position.y < body.y || position.y >= body.bottom() {
        return TimelineMouseDown::None;
    }
    let origin = expanded_command_header_at(state, body, &timeline, body_scroll, position);
    let position = Position::new(
        position.x.clamp(body.x, body.right().saturating_sub(1)),
        position.y,
    );
    match TextSelection::new(timeline, body, terminal_size, body_scroll, position) {
        Some(selection) => TimelineMouseDown::Select(selection.with_command_fold_origin(origin)),
        None => TimelineMouseDown::None,
    }
}

/// Resolves `(timeline_index, is_header_row)` when `position` lands on an
/// expanded foldable tool item in the current live timeline layout.
pub(crate) fn timeline_expanded_command_header_at(
    state: &TuiState,
    region: Rect,
    profile: ViewportProfile,
    position: Position,
) -> Option<(usize, bool)> {
    let (timeline, body, body_scroll) = resolve_timeline_body(state, region, profile, position)?;
    expanded_command_header_at(state, body, &timeline, body_scroll, position)
}

pub(super) struct ResolvedTimelineDocks {
    pub(super) timeline: TimelineLayoutSnapshot,
    pub(super) header: Rect,
    pub(super) split: TimelineScrollSplit,
    pub(super) docks: ActivityDockLayout,
    pub(super) body_scroll: usize,
}

/// Single-pass acyclic resolution of sticky header, baseline `TaskDock`, and
/// final `body_scroll` shared by rendering, `prepare_timeline_viewport`, and all
/// 5 timeline pointer hit-test paths.
pub(super) fn resolve_split_and_docks(
    state: &TuiState,
    timeline: &TimelineLayoutSnapshot,
    content: Rect,
    scroll: usize,
    profile: ViewportProfile,
) -> (Rect, TimelineScrollSplit, ActivityDockLayout, usize) {
    let sticky_predicts_task_dock = should_show_task_dock(state, timeline, scroll, content.height);
    let split = timeline_scroll_split(
        timeline,
        content.height,
        scroll,
        profile,
        sticky_predicts_task_dock,
    );
    let (header, after_header) = split_timeline_content(content, split.header_rows);
    let show_task_dock =
        should_show_task_dock(state, timeline, split.body_scroll, after_header.height);
    let docks = split_activity_docks(state, after_header, profile, show_task_dock);
    let body_scroll = adjust_body_scroll(
        split.body_scroll,
        after_header.height,
        docks.body.height,
        timeline.total_rows(),
    );
    (header, split, docks, body_scroll)
}

pub(super) fn resolve_timeline_docks(
    state: &TuiState,
    region: Rect,
    profile: ViewportProfile,
) -> Option<ResolvedTimelineDocks> {
    let content = timeline_content_region(region);
    if content.is_empty() {
        return None;
    }
    let timeline = timeline_layout(state, content);
    let scroll = timeline_scroll_start(state, &timeline, content);
    let (header, split, docks, body_scroll) =
        resolve_split_and_docks(state, &timeline, content, scroll, profile);
    Some(ResolvedTimelineDocks {
        timeline,
        header,
        split,
        docks,
        body_scroll,
    })
}

/// Timeline body that text selection uses. A pinned user message and optional
/// task dock sit above it.
pub(crate) fn timeline_text_area(state: &TuiState, region: Rect, profile: ViewportProfile) -> Rect {
    resolve_timeline_docks(state, region, profile).map_or_else(Rect::default, |r| r.docks.body)
}

fn active_dock_rect(
    state: &TuiState,
    region: Rect,
    profile: ViewportProfile,
    tab: ActivityDockTab,
) -> Rect {
    resolve_timeline_docks(state, region, profile).map_or_else(Rect::default, |r| {
        match (r.docks.merged, tab) {
            (true, t) if merged_active_tab(state, profile) == t => r.docks.task_rect,
            (true, _) => Rect::default(),
            (false, ActivityDockTab::Tasks) => r.docks.task_rect,
            (false, ActivityDockTab::Todos) => r.docks.todo_rect,
        }
    })
}

/// Returns the screen rectangle occupied by the inline task dock, if visible.
pub(crate) fn timeline_task_dock_rect(
    state: &TuiState,
    region: Rect,
    profile: ViewportProfile,
) -> Rect {
    active_dock_rect(state, region, profile, ActivityDockTab::Tasks)
}

/// Returns the screen rectangle occupied by the inline todo dock, if visible.
pub(crate) fn timeline_todo_dock_rect(
    state: &TuiState,
    region: Rect,
    profile: ViewportProfile,
) -> Rect {
    active_dock_rect(state, region, profile, ActivityDockTab::Todos)
}

fn copy_target_text(
    state: &TuiState,
    timeline: &TimelineLayoutSnapshot,
    content: Rect,
    scroll: usize,
    position: Position,
) -> Result<Option<String>, CopyTextError> {
    let clicked_row = scroll.saturating_add(usize::from(position.y - content.y));
    let column = position.x - content.x;
    let Some(item_index) = timeline.item_at_visual(clicked_row) else {
        return Ok(None);
    };
    let Some(item) = timeline.item_layout(item_index) else {
        return Ok(None);
    };
    let item_start = timeline.item_visual_starts[item_index];
    for target in &item.copy_targets {
        let Some(&local_row) = item.local_row_starts.get(target.line_index) else {
            continue;
        };
        let target_row = item_start.saturating_add(local_row);
        if target_row > clicked_row {
            break;
        }
        if target_row == clicked_row
            && (target.column..target.column.saturating_add(target.width)).contains(&column)
        {
            return match &target.content {
                CopyContent::Text(text) => validate_copy_text(text).map(Some),
                CopyContent::AssistantMessage(index) => {
                    if !state.reply_chrome_enabled() {
                        return Ok(None);
                    }
                    match state.timeline().get(*index) {
                        Some(TimelineItem::Assistant { text }) => {
                            validate_copy_text(text).map(Some)
                        }
                        _ => Ok(None),
                    }
                }
            };
        }
    }
    Ok(None)
}

/// Resolves a hyperlink under `position` inside the timeline body.
pub(crate) fn timeline_link_at(
    state: &TuiState,
    region: Rect,
    profile: ViewportProfile,
    position: Position,
) -> Option<HoveredLink> {
    let (timeline, body, body_scroll) = resolve_timeline_body(state, region, profile, position)?;
    link_target_at(&timeline, body, body_scroll, position)
}

fn resolve_timeline_body(
    state: &TuiState,
    region: Rect,
    profile: ViewportProfile,
    position: Position,
) -> Option<(TimelineLayoutSnapshot, Rect, usize)> {
    if !region.contains(position) {
        return None;
    }
    let resolved = resolve_timeline_docks(state, region, profile)?;
    if resolved.docks.task_rect.contains(position)
        || resolved.docks.todo_rect.contains(position)
        || !resolved.docks.body.contains(position)
    {
        return None;
    }
    Some((resolved.timeline, resolved.docks.body, resolved.body_scroll))
}

/// Validates that `hovered` still corresponds to a visible link in `body` at
/// `body_scroll` and returns its current screen row `y`.
pub(super) fn hovered_link_screen_y(
    timeline: &TimelineLayoutSnapshot,
    body: Rect,
    body_scroll: usize,
    hovered: &HoveredLink,
) -> Option<u16> {
    let visible_end = body_scroll.saturating_add(usize::from(body.height));
    if hovered.document_row < body_scroll || hovered.document_row >= visible_end {
        return None;
    }
    let item = timeline.item_layout(hovered.item_index)?;
    let item_start = *timeline.item_visual_starts.get(hovered.item_index)?;
    let still_present = item.link_targets.iter().any(|target| {
        item.local_row_starts
            .get(target.line_index)
            .is_some_and(|&local_row| {
                item_start.saturating_add(local_row) == hovered.document_row
                    && target.column == hovered.column
                    && target.width == hovered.width
                    && target.url == hovered.url
            })
    });
    if !still_present {
        return None;
    }
    let rel_y = u16::try_from(hovered.document_row.saturating_sub(body_scroll)).ok()?;
    Some(body.y.saturating_add(rel_y))
}

fn link_target_at(
    timeline: &TimelineLayoutSnapshot,
    body: Rect,
    scroll: usize,
    position: Position,
) -> Option<HoveredLink> {
    let document_row = scroll.saturating_add(usize::from(position.y - body.y));
    let column = position.x - body.x;
    let item_index = timeline.item_at_visual(document_row)?;
    let item = timeline.item_layout(item_index)?;
    let item_start = timeline.item_visual_starts[item_index];
    for target in &item.link_targets {
        let Some(&local_row) = item.local_row_starts.get(target.line_index) else {
            continue;
        };
        let target_row = item_start.saturating_add(local_row);
        if target_row > document_row {
            break;
        }
        if target_row == document_row
            && (target.column..target.column.saturating_add(target.width)).contains(&column)
        {
            return Some(HoveredLink::new(
                target.url.clone(),
                target.column,
                target.width,
                document_row,
                item_index,
            ));
        }
    }
    None
}

fn subagent_card_hit(
    state: &TuiState,
    content: Rect,
    timeline: &TimelineLayoutSnapshot,
    scroll: usize,
    position: Position,
) -> Option<String> {
    let clicked_row = scroll.saturating_add(usize::from(position.y.saturating_sub(content.y)));
    let index = timeline.item_at_visual(clicked_row)?;
    let (start, end) = timeline.item_content_visual_range(index)?;
    if clicked_row < start || clicked_row >= end {
        return None;
    }
    match state.timeline().get(index)? {
        TimelineItem::Subagent { agent_id, .. } => Some(agent_id.clone()),
        _ => None,
    }
}
