//! Mouse-wheel scrolling translation for overlays, docks, and timeline.

use crate::tui::{
    controller::ControllerEffect,
    layout::ViewportProfile,
    overlay::{Overlay, OverlayKeyResult},
    permission_dock::PermissionDockMode,
    render::cockpit_rects,
    state::TuiState,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect, Size};

pub(crate) fn handle_mouse_scroll_up(
    position: Position,
    terminal_size: Size,
    state: &mut TuiState,
) -> ControllerEffect {
    handle_mouse_scroll_up_by(position, terminal_size, state.mouse_scroll_lines(), state)
}

pub(crate) fn handle_mouse_scroll_down(
    position: Position,
    terminal_size: Size,
    state: &mut TuiState,
) -> ControllerEffect {
    handle_mouse_scroll_down_by(position, terminal_size, state.mouse_scroll_lines(), state)
}

pub(crate) fn handle_mouse_scroll_up_by(
    position: Position,
    terminal_size: Size,
    lines: usize,
    state: &mut TuiState,
) -> ControllerEffect {
    handle_mouse_scroll_by(position, terminal_size, lines, true, state)
}

pub(crate) fn handle_mouse_scroll_down_by(
    position: Position,
    terminal_size: Size,
    lines: usize,
    state: &mut TuiState,
) -> ControllerEffect {
    handle_mouse_scroll_by(position, terminal_size, lines, false, state)
}

fn handle_mouse_scroll_by(
    position: Position,
    terminal_size: Size,
    lines: usize,
    up: bool,
    state: &mut TuiState,
) -> ControllerEffect {
    let effect = handle_mouse_scroll_by_inner(position, terminal_size, lines, up, state);
    state.note_timeline_review_activity();
    effect
}

fn handle_mouse_scroll_by_inner(
    position: Position,
    terminal_size: Size,
    lines: usize,
    up: bool,
    state: &mut TuiState,
) -> ControllerEffect {
    let lines = lines.max(1);
    state.clear_text_selection();
    state.clear_all_hovered_links();
    if matches!(state.overlay(), Some(Overlay::CommandDetails(_))) {
        let area = Rect::new(0, 0, terminal_size.width, terminal_size.height);
        return crate::tui::command_details::handle_mouse_scroll(state, area, position, up);
    }
    if matches!(state.overlay(), Some(Overlay::PlanView(_))) {
        let area = Rect::new(0, 0, terminal_size.width, terminal_size.height);
        return crate::tui::plan_view::handle_mouse_scroll(state, area, position, up, lines);
    }
    if matches!(state.overlay(), Some(Overlay::HandoffPreview(_))) {
        let area = Rect::new(0, 0, terminal_size.width, terminal_size.height);
        return crate::tui::handoff_view::handle_mouse_scroll(state, area, up, lines);
    }
    if matches!(state.overlay(), Some(Overlay::SubagentInspect(_))) {
        let area = Rect::new(0, 0, terminal_size.width, terminal_size.height);
        return crate::tui::subagent_view::handle_mouse_scroll(state, area, position, up, lines);
    }
    if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
        let area = Rect::new(0, 0, terminal_size.width, terminal_size.height);
        let (is_compact, max_scroll) = crate::tui::session_picker::session_picker_viewport_metrics(
            area,
            picker,
            crate::tui::session_list::now_unix_ms(),
        );
        picker.sync_viewport(is_compact, max_scroll);
        if crate::tui::session_picker::session_picker_is_detail_pane(area, picker, position) {
            let delta = (lines.min(usize::from(u16::MAX)) as u16).max(1);
            if up {
                picker.scroll_preview_up(delta);
            } else {
                picker.scroll_preview_down(delta);
            }
            return ControllerEffect::None;
        }
        let command = if up {
            picker.scroll_up()
        } else {
            picker.scroll_down()
        };
        return super::overlay_input::session_picker_command_effect(command, state);
    }
    if scroll_active_overlay(state, up, lines) || state.overlay().is_some() {
        return ControllerEffect::None;
    }
    if let Some(mode) = state.permission_dock().map(|dock| dock.mode()) {
        match mode {
            PermissionDockMode::FullScreen => {
                scroll_permission_dock(state, up, lines);
                return ControllerEffect::None;
            }
            PermissionDockMode::Docked => {
                let rects = cockpit_rects(terminal_size, state);
                if rects
                    .permission_dock
                    .is_some_and(|rect| rect.contains(position))
                {
                    scroll_permission_dock(state, up, lines);
                    return ControllerEffect::None;
                }
            }
            PermissionDockMode::MinimizedPeek => {}
        }
    }
    if state.permission_dock().is_none() && state.history_search_active() {
        if up {
            state.newer_history_search();
        } else {
            state.begin_or_older_history_search();
        }
        return ControllerEffect::None;
    }
    let dock_delta = if up { -1 } else { 1 };
    if scroll_activity_dock_at(position, terminal_size, state, dock_delta) {
        return ControllerEffect::None;
    }
    if up {
        match state.scroll_timeline_up_and_maybe_load_archive(lines) {
            Some(segment) => ControllerEffect::LoadArchiveSegment(segment),
            None => ControllerEffect::None,
        }
    } else {
        state.scroll_timeline_down_by(lines);
        ControllerEffect::None
    }
}

fn scroll_permission_dock(state: &mut TuiState, up: bool, lines: usize) {
    if let Some(dock) = state.permission_dock_mut() {
        if up {
            dock.scroll_command_up(lines);
        } else {
            dock.scroll_command_down(lines);
        }
    }
}

fn scroll_active_overlay(state: &mut TuiState, up: bool, lines: usize) -> bool {
    let extra_permission_items = state.managed_permission_item_count();
    let Some(overlay) = state.overlay_mut() else {
        return false;
    };
    match overlay {
        Overlay::BackgroundTaskInspect(inspector) => {
            let step = lines.max(1);
            if up {
                inspector.scroll_up(step);
            } else {
                inspector.scroll_down(step, inspector.last_max_scroll());
            }
            true
        }
        Overlay::CommandPalette(_)
        | Overlay::Settings(_)
        | Overlay::Skills(_)
        | Overlay::ProviderManager(_)
        | Overlay::ModelPicker(_)
        | Overlay::ReasoningPicker(_) => {
            let key = if up { KeyCode::Up } else { KeyCode::Down };
            let result = overlay.handle_key_with_permission_count(
                KeyEvent::new(key, KeyModifiers::NONE),
                extra_permission_items,
            );
            // Wheel moves inside a Settings option list must preview like arrow keys, or the
            // highlighted option would drift from the live value.
            if let OverlayKeyResult::PreviewSettingChoice { item, index } = result {
                state.preview_setting_choice(item, index);
            }
            true
        }
        _ => false,
    }
}

fn scroll_activity_dock_at(
    position: Position,
    terminal_size: Size,
    state: &mut TuiState,
    delta: isize,
) -> bool {
    let profile =
        ViewportProfile::for_area(Rect::new(0, 0, terminal_size.width, terminal_size.height));
    let (task_expanded, todo_expanded) = (
        state.task_dock().is_expanded(),
        state.todo_dock().is_expanded_for(profile),
    );
    if !task_expanded && !todo_expanded {
        return false;
    }
    let rects = cockpit_rects(terminal_size, state);
    if task_expanded {
        let dock_rect =
            crate::tui::render::timeline_task_dock_rect(state, rects.timeline, rects.profile);
        if dock_rect.height > 1 && dock_rect.contains(position) {
            let visible = usize::from(dock_rect.height.saturating_sub(2))
                .clamp(1, crate::tui::task_dock::MAX_DOCK_VISIBLE_ROWS);
            let total =
                if rects.profile.uses_compact_activity_strip() && !state.todo_dock().is_empty() {
                    state.task_dock().counts(state.subagents()).total
                } else {
                    state.task_dock().entries(state.subagents()).len()
                };
            state.task_dock_mut().scroll_by(delta, total, visible);
            return true;
        }
    }
    if todo_expanded {
        let dock_rect =
            crate::tui::render::timeline_todo_dock_rect(state, rects.timeline, rects.profile);
        if dock_rect.height > 1 && dock_rect.contains(position) {
            let visible = usize::from(dock_rect.height.saturating_sub(2))
                .clamp(1, crate::tui::todo_dock::MAX_TODO_VISIBLE_ROWS);
            state.todo_dock_mut().scroll_by(delta, visible);
            return true;
        }
    }
    false
}
