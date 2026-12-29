//! Pointer, click, and mouse-wheel translation for the TUI controller.

use super::{
    input::{
        commit_pending_edit_effect, handle_key_action, input_is_auto_submittable_slash,
        pending_edit_commit_to_effect,
    },
    pointer_overlay::{overlay_pointer_effect, permission_dock_pointer_effect},
};
use crate::tui::{
    click_target::{PointerTarget, StatusAction, pointer_target},
    controller::ControllerEffect,
    copy_controls::CopyTextError,
    keymap::KeyAction,
    layout::ViewportProfile,
    overlay::Overlay,
    render::cockpit_rects,
    state::TuiState,
    text_interaction::MouseInput,
};
use ratatui::layout::{Position, Rect, Size};

fn open_model_from_header(state: &TuiState) -> ControllerEffect {
    match state.active_or_first_provider_alias() {
        Some(alias) => ControllerEffect::Provider(
            crate::tui::provider_overlay::ProviderOverlayAction::OpenModelPicker {
                alias,
                target: crate::tui::provider_selection::ModelPickerTarget::QuickSwitch,
            },
        ),
        None => ControllerEffect::Provider(
            crate::tui::provider_overlay::ProviderOverlayAction::OpenProviderManager,
        ),
    }
}

fn open_reasoning_from_header(state: &mut TuiState) -> ControllerEffect {
    crate::tui::command_controller::run_palette_command(
        crate::tui::command::PaletteCommand::SwitchReasoning,
        state,
    )
}

fn status_click(action: StatusAction, state: &mut TuiState) -> ControllerEffect {
    if state.permission_dock().is_some()
        && matches!(
            action,
            StatusAction::Comment
                | StatusAction::SendComments
                | StatusAction::PlanMode
                | StatusAction::Stop
        )
    {
        return ControllerEffect::None;
    }
    if action == StatusAction::Permissions {
        state.close_overlay();
        state.open_settings_category(crate::tui::settings_overlay::SettingsCategory::Permissions);
        return ControllerEffect::RefreshPermissions;
    }
    if action == StatusAction::Agents {
        state.open_subagent_inspect(None);
        return ControllerEffect::RefreshSubagents;
    }
    if action == StatusAction::PlanMode {
        return ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::SetMode {
            enabled: !state.plan().is_plan_mode_on(),
            initial_prompt: None,
        });
    }
    if action == StatusAction::Follow {
        state.follow_latest();
        return ControllerEffect::None;
    }
    let key_action = match action {
        StatusAction::Commands => KeyAction::OpenCommandPanel,
        StatusAction::Permissions
        | StatusAction::Agents
        | StatusAction::PlanMode
        | StatusAction::Follow => {
            unreachable!("handled above")
        }
        StatusAction::Plan => KeyAction::TogglePlan,
        StatusAction::ReplyTop => KeyAction::JumpToLatestResponse,
        StatusAction::Stop => KeyAction::Interrupt,
        StatusAction::Comment => KeyAction::ToggleComment,
        StatusAction::SendComments => KeyAction::SendComments,
    };
    handle_key_action(key_action, state)
}

fn apply_pending_queue_pointer(
    state: &mut TuiState,
    pointer: crate::tui::render::PendingQueuePointer,
) -> ControllerEffect {
    use crate::tui::render::PendingQueuePointer;
    match pointer {
        PendingQueuePointer::Edit(id) => {
            if state.editing_pending_id() == Some(id) {
                return ControllerEffect::None;
            }
            if state.is_editing_pending() {
                return state
                    .finish_pending_edit(Some(id))
                    .map_or(ControllerEffect::None, pending_edit_commit_to_effect);
            }
            match state.begin_pending_edit(id) {
                Some(true) => ControllerEffect::SetPendingPaused(true),
                _ => ControllerEffect::None,
            }
        }
        PendingQueuePointer::Remove(id) => {
            let resume = if state.editing_pending_id() == Some(id) {
                state
                    .cancel_pending_edit()
                    .and_then(|paused_before_edit| (!paused_before_edit).then_some(true))
            } else {
                None
            };
            state.remove_pending_item_preview(id);
            ControllerEffect::RemovePendingInput { id, resume }
        }
        PendingQueuePointer::SaveEdit => commit_pending_edit_effect(state),
        PendingQueuePointer::SendAll => {
            if state.is_distilling_handoff() {
                return ControllerEffect::None;
            }
            state.unfocus_pending_dock();
            state.follow_latest_if_detached();
            ControllerEffect::FlushPendingInputs
        }
        PendingQueuePointer::InspectShell(id) => {
            state.unfocus_pending_dock();
            crate::tui::command_details::inspect_user_shell(state, id)
        }
        PendingQueuePointer::UnstageShell(id) => {
            state.unstage_user_shell(id);
            ControllerEffect::None
        }
        PendingQueuePointer::ClearShells => {
            state.clear_staged_user_shells();
            ControllerEffect::None
        }
    }
}

fn accept_completion_at(
    state: &mut TuiState,
    index: usize,
    visible_rows: usize,
) -> ControllerEffect {
    if state.history_search_active() {
        let _ = state.accept_history_search_visible(index, visible_rows);
        return ControllerEffect::None;
    }
    let slash = state
        .completion_menu()
        .is_some_and(crate::tui::completion::CompletionMenu::is_slash);
    if !state.select_completion(index) {
        return ControllerEffect::None;
    }
    state.accept_completion();
    if slash && !state.is_editing_pending() && input_is_auto_submittable_slash(state) {
        handle_key_action(KeyAction::Submit, state)
    } else {
        ControllerEffect::None
    }
}

fn overlay_timeline_rect(state: &TuiState, area: Rect) -> Option<Rect> {
    match state.overlay() {
        Some(Overlay::PlanView(_)) => {
            Some(crate::tui::plan_view::plan_view_timeline_rect(state, area))
        }
        Some(Overlay::HandoffPreview(_)) => Some(
            crate::tui::handoff_view::handoff_preview_timeline_rect(state, area),
        ),
        Some(Overlay::SubagentInspect(_)) => Some(
            crate::tui::subagent_view::subagent_view_timeline_rect(state, area),
        ),
        _ => None,
    }
}

fn handle_mouse_move(position: Position, terminal_size: Size, state: &mut TuiState) {
    if state.overlay().is_some() {
        state.clear_hovered_link();
        let area = Rect::new(0, 0, terminal_size.width, terminal_size.height);
        if let Some(timeline_rect) = overlay_timeline_rect(state, area)
            && let Some(child) = state
                .overlay_mut()
                .and_then(Overlay::child_timeline_state_mut)
        {
            let child_profile = ViewportProfile::for_area(area);
            let hovered = child
                .text_selection()
                .is_none()
                .then(|| {
                    crate::tui::render::timeline_link_at(
                        child,
                        timeline_rect,
                        child_profile,
                        position,
                    )
                })
                .flatten();
            child.set_hovered_link(hovered);
        }
        return;
    }

    if state.is_composer_mouse_selecting() || state.text_selection().is_some() {
        state.clear_hovered_link();
        return;
    }
    let rects = cockpit_rects(terminal_size, state);
    let hovered = if matches!(
        pointer_target(state, terminal_size, position),
        PointerTarget::Passthrough
    ) {
        crate::tui::render::timeline_link_at(state, rects.timeline, rects.profile, position)
    } else {
        None
    };
    state.set_hovered_link(hovered);
}

pub(crate) fn handle_mouse_input(
    mouse: MouseInput,
    terminal_size: Size,
    state: &mut TuiState,
) -> ControllerEffect {
    let effect = handle_mouse_input_inner(mouse, terminal_size, state);
    state.note_timeline_review_activity();
    effect
}

fn handle_mouse_input_inner(
    mouse: MouseInput,
    terminal_size: Size,
    state: &mut TuiState,
) -> ControllerEffect {
    if let MouseInput::Move(position) = mouse {
        handle_mouse_move(position, terminal_size, state);
        return ControllerEffect::None;
    }
    if state.overlay().is_some() {
        state.clear_hovered_link();
        state.clear_text_selection();
        state.set_composer_mouse_selecting(false);
        return match mouse {
            MouseInput::Move(_) => unreachable!("handled above"),
            MouseInput::Down(position) => {
                if let Some(child) = state
                    .overlay_mut()
                    .and_then(Overlay::child_timeline_state_mut)
                {
                    child.clear_text_selection();
                }
                state.clear_all_hovered_links();
                match pointer_target(state, terminal_size, position) {
                    PointerTarget::Overlay(pointer) => overlay_pointer_effect(pointer, state),
                    _ => ControllerEffect::None,
                }
            }
            MouseInput::Drag(position) => {
                if let Some(child) = state
                    .overlay_mut()
                    .and_then(Overlay::child_timeline_state_mut)
                {
                    child.clear_hovered_link();
                    child.drag_text_selection(position);
                }
                ControllerEffect::None
            }
            MouseInput::Up(position) => {
                let area = Rect::new(0, 0, terminal_size.width, terminal_size.height);
                let Some(timeline_rect) = overlay_timeline_rect(state, area) else {
                    return ControllerEffect::None;
                };
                let can_review = matches!(
                    state.overlay(),
                    Some(Overlay::PlanView(view))
                        if crate::tui::plan_view::can_review_plan(state, view)
                );
                let Some(overlay) = state.overlay_mut() else {
                    return ControllerEffect::None;
                };
                let Some(child) = overlay.child_timeline_state_mut() else {
                    return ControllerEffect::None;
                };
                let fold_origin = zero_drag_command_fold_origin(child, position);
                let had_selection = child.text_selection().is_some();
                match child.finish_text_selection(position) {
                    Ok(Some(captured)) if can_review && child.is_commenting() => {
                        let occurrence = crate::tui::render::quote_occurrence(
                            child,
                            timeline_rect,
                            captured.item_index,
                            &captured.text,
                            captured.visual_row,
                            captured.column,
                        );
                        child.capture_comment_selection(
                            captured.text,
                            captured.item_index,
                            occurrence,
                        );
                        if let Overlay::PlanView(view) = overlay {
                            view.focus_feedback();
                        }
                        return ControllerEffect::None;
                    }
                    Ok(Some(captured)) => return ControllerEffect::CopyText(captured.text),
                    Ok(None) => {
                        if can_review
                            && let Some(hit) =
                                crate::tui::render::comment_mark_at(child, timeline_rect, position)
                            && (had_selection || hit.in_sticky_header)
                        {
                            child.edit_comment(hit.index);
                            if let Overlay::PlanView(view) = overlay {
                                view.focus_feedback();
                            }
                        } else if had_selection
                            && let Some(link) = crate::tui::render::timeline_link_at(
                                child,
                                timeline_rect,
                                ViewportProfile::for_area(area),
                                position,
                            )
                        {
                            return ControllerEffect::OpenUrl(link.url);
                        } else if had_selection {
                            try_collapse_expanded_command(
                                child,
                                timeline_rect,
                                ViewportProfile::for_area(area),
                                position,
                                fold_origin,
                            );
                        }
                    }
                    Err(CopyTextError::TooLarge) => {
                        return ControllerEffect::CopyTextTooLarge;
                    }
                }
                ControllerEffect::None
            }
        };
    }
    if let MouseInput::Drag(position) = mouse
        && state.is_composer_mouse_selecting()
    {
        let rects = cockpit_rects(terminal_size, state);
        position_composer_cursor(state, rects.input, position, true);
        return ControllerEffect::None;
    }
    if let MouseInput::Up(_) = mouse
        && state.is_composer_mouse_selecting()
    {
        state.set_composer_mouse_selecting(false);
        return ControllerEffect::None;
    }
    if let MouseInput::Drag(position) = mouse
        && state
            .text_selection()
            .is_some_and(|selection| selection.terminal_size() == terminal_size)
    {
        state.drag_text_selection(position);
        return ControllerEffect::None;
    }
    let rects = cockpit_rects(terminal_size, state);
    if state.text_selection().is_some() {
        state.validate_text_selection_area(crate::tui::render::timeline_text_area(
            state,
            rects.timeline,
            rects.profile,
        ));
    }
    match mouse {
        MouseInput::Move(_) => unreachable!("handled above"),
        MouseInput::Down(position) => {
            state.clear_text_selection();
            state.clear_hovered_link();
            state.set_composer_mouse_selecting(false);
            match pointer_target(state, terminal_size, position) {
                PointerTarget::Passthrough => {}
                PointerTarget::Consumed => return ControllerEffect::None,
                PointerTarget::Model => return open_model_from_header(state),
                PointerTarget::Reasoning => return open_reasoning_from_header(state),
                PointerTarget::Status(action) => return status_click(action, state),
                PointerTarget::StatusTip => {
                    state.cycle_tip_now();
                    return ControllerEffect::None;
                }
                PointerTarget::PlanBanner => {
                    return handle_key_action(KeyAction::TogglePlan, state);
                }
                PointerTarget::Composer => {
                    state.unfocus_pending_dock();
                    if position_composer_cursor(state, rects.input, position, false) {
                        state.set_composer_mouse_selecting(true);
                    }
                    return ControllerEffect::None;
                }
                PointerTarget::PendingQueue(pointer) => {
                    return apply_pending_queue_pointer(state, pointer);
                }
                PointerTarget::Completion(index) => {
                    return accept_completion_at(
                        state,
                        index,
                        usize::from(rects.completion.height).max(1),
                    );
                }
                PointerTarget::PermissionDock(pointer) => {
                    return permission_dock_pointer_effect(pointer, state);
                }
                PointerTarget::Overlay(pointer) => return overlay_pointer_effect(pointer, state),
            }
            match crate::tui::render::timeline_mouse_down(
                state,
                rects.timeline,
                terminal_size,
                position,
            ) {
                crate::tui::render::TimelineMouseDown::Copy(text) => {
                    return ControllerEffect::CopyText(text);
                }
                crate::tui::render::TimelineMouseDown::CopyTooLarge => {
                    return ControllerEffect::CopyTextTooLarge;
                }
                crate::tui::render::TimelineMouseDown::ToggleCommand(index) => {
                    state.toggle_command_expanded(index);
                    return ControllerEffect::None;
                }
                crate::tui::render::TimelineMouseDown::ToggleThinking(index) => {
                    state.toggle_thinking_expanded(index);
                    return ControllerEffect::None;
                }
                crate::tui::render::TimelineMouseDown::InspectSubagent(agent_id) => {
                    state.open_subagent_inspect(Some(&agent_id));
                    return ControllerEffect::RefreshSubagents;
                }
                crate::tui::render::TimelineMouseDown::TaskDock(dock_pointer) => {
                    use crate::tui::render::task_dock::TaskDockPointer;
                    match dock_pointer {
                        TaskDockPointer::ToggleExpanded => {
                            state.task_dock_mut().toggle_expanded();
                            return ControllerEffect::None;
                        }
                        TaskDockPointer::SelectFilter(filter) => {
                            state.task_dock_mut().set_filter(filter);
                            return ControllerEffect::None;
                        }
                        TaskDockPointer::InspectBackgroundProcess(process_id) => {
                            state.open_background_task_inspect(process_id.clone());
                            return ControllerEffect::InspectBackgroundProcess(process_id);
                        }
                        TaskDockPointer::StopBackgroundProcess(process_id) => {
                            return ControllerEffect::StopBackgroundProcess(process_id);
                        }
                        TaskDockPointer::InspectSubagent(agent_id) => {
                            state.open_subagent_inspect(Some(&agent_id));
                            return ControllerEffect::RefreshSubagents;
                        }
                        TaskDockPointer::CloseSubagent(agent_id) => {
                            state.close_subagent_from_dock(&agent_id);
                            return ControllerEffect::None;
                        }
                        TaskDockPointer::OpenActivityTab(tab) => {
                            use crate::tui::render::task_dock::ActivityDockTab;
                            state
                                .task_dock_mut()
                                .set_expanded(tab == ActivityDockTab::Tasks);
                            state
                                .todo_dock_mut()
                                .set_expanded_for(rects.profile, tab == ActivityDockTab::Todos);
                            return ControllerEffect::None;
                        }
                        TaskDockPointer::CollapseActivity => {
                            state.task_dock_mut().set_expanded(false);
                            state.todo_dock_mut().set_expanded_for(rects.profile, false);
                            return ControllerEffect::None;
                        }
                    }
                }
                crate::tui::render::TimelineMouseDown::TodoDock(todo_pointer) => {
                    match todo_pointer {
                        crate::tui::todo_dock::TodoDockPointer::ToggleExpanded => {
                            state.todo_dock_mut().toggle_expanded_for(rects.profile);
                        }
                    }
                    return ControllerEffect::None;
                }
                crate::tui::render::TimelineMouseDown::UserShellAction(action) => {
                    use crate::tui::render::UserShellCardAction;
                    return match action {
                        UserShellCardAction::Unstage(id) => {
                            state.unstage_user_shell(id);
                            ControllerEffect::None
                        }
                        UserShellCardAction::Quote(id) => {
                            state.insert_shell_quote(id);
                            ControllerEffect::None
                        }
                        UserShellCardAction::Inspect(id) => {
                            crate::tui::command_details::inspect_user_shell(state, id)
                        }
                    };
                }
                crate::tui::render::TimelineMouseDown::Select(selection) => {
                    state.begin_text_selection(selection);
                }
                crate::tui::render::TimelineMouseDown::None => {}
            }
            ControllerEffect::None
        }
        MouseInput::Drag(position) => {
            state.drag_text_selection(position);
            ControllerEffect::None
        }
        MouseInput::Up(position) => {
            let fold_origin = zero_drag_command_fold_origin(state, position);
            let had_selection = state.text_selection().is_some();
            match state.finish_text_selection(position) {
                Ok(Some(captured))
                    if state.permission_dock().is_none() && state.is_commenting() =>
                {
                    let occurrence = crate::tui::render::quote_occurrence(
                        state,
                        rects.timeline,
                        captured.item_index,
                        &captured.text,
                        captured.visual_row,
                        captured.column,
                    );
                    state.capture_comment_selection(captured.text, captured.item_index, occurrence);
                    ControllerEffect::None
                }
                Ok(Some(captured)) => ControllerEffect::CopyText(captured.text),
                Ok(None) => {
                    if state.permission_dock().is_none()
                        && let Some(hit) =
                            crate::tui::render::comment_mark_at(state, rects.timeline, position)
                        && (had_selection || hit.in_sticky_header)
                    {
                        state.edit_comment(hit.index);
                        ControllerEffect::None
                    } else if had_selection
                        && let Some(link) = crate::tui::render::timeline_link_at(
                            state,
                            rects.timeline,
                            rects.profile,
                            position,
                        )
                    {
                        ControllerEffect::OpenUrl(link.url)
                    } else {
                        if had_selection {
                            try_collapse_expanded_command(
                                state,
                                rects.timeline,
                                rects.profile,
                                position,
                                fold_origin,
                            );
                        }
                        ControllerEffect::None
                    }
                }
                Err(CopyTextError::TooLarge) => ControllerEffect::CopyTextTooLarge,
            }
        }
    }
}

fn zero_drag_command_fold_origin(state: &TuiState, position: Position) -> Option<(usize, bool)> {
    state
        .text_selection()
        .filter(|selection| selection.is_zero_drag(position))
        .and_then(|selection| selection.command_fold_origin())
}

fn try_collapse_expanded_command(
    state: &mut TuiState,
    timeline_rect: Rect,
    profile: ViewportProfile,
    position: Position,
    origin: Option<(usize, bool)>,
) {
    if let Some((index, true)) = origin
        && crate::tui::render::timeline_expanded_command_header_at(
            state,
            timeline_rect,
            profile,
            position,
        ) == Some((index, true))
    {
        state.toggle_command_expanded(index);
    }
}

fn position_composer_cursor(
    state: &mut TuiState,
    input_region: Rect,
    position: Position,
    extend_selection: bool,
) -> bool {
    let text_rect = crate::tui::render::composer_text_rect(input_region);
    if text_rect.is_empty() {
        return false;
    }
    if !extend_selection && (position.y < text_rect.y || position.y >= text_rect.bottom()) {
        return false;
    }
    let clamped_y = position
        .y
        .clamp(text_rect.y, text_rect.bottom().saturating_sub(1));
    let rel_row = usize::from(clamped_y.saturating_sub(text_rect.y));
    let rel_col = if position.x < text_rect.x {
        0
    } else if position.x >= text_rect.right() {
        usize::from(text_rect.width)
    } else {
        usize::from(position.x.saturating_sub(text_rect.x))
    };
    state.click_input_at(
        usize::from(text_rect.width),
        usize::from(text_rect.height),
        rel_row,
        rel_col,
        extend_selection,
    );
    true
}
