//! Overlay pointer-to-effect translation for the TUI controller.

use super::overlay_input::press_overlay;
use crate::tui::{
    click_target::OverlayPointer, command_details::CommandNavigation, controller::ControllerEffect,
    overlay::Overlay, permission_render::PermissionDockPointer, state::TuiState,
};
use crossterm::event::KeyCode;

pub(super) fn permission_dock_pointer_effect(
    pointer: PermissionDockPointer,
    state: &mut TuiState,
) -> ControllerEffect {
    let Some(dock) = state.permission_dock_mut() else {
        return ControllerEffect::None;
    };
    match pointer {
        PermissionDockPointer::Expand => {
            dock.expand();
            ControllerEffect::None
        }
        PermissionDockPointer::Option(index) => {
            // Single-click selects only (never auto-submits); submission requires Enter or [ Confirm ].
            dock.set_note_focused(false);
            dock.select_option(index);
            ControllerEffect::None
        }
        PermissionDockPointer::NoteInput => {
            dock.set_note_focused(true);
            ControllerEffect::None
        }
        PermissionDockPointer::Confirm => match dock.begin_submit() {
            Some((approval_id, action, note)) => ControllerEffect::ResolvePermission {
                approval_id,
                action,
                note,
            },
            None => ControllerEffect::None,
        },
        PermissionDockPointer::ToggleFullScreen => {
            dock.toggle_fullscreen();
            ControllerEffect::None
        }
        PermissionDockPointer::Minimize => {
            dock.minimize();
            ControllerEffect::None
        }
        PermissionDockPointer::ScrollCommandUp => {
            dock.scroll_command_up(3);
            ControllerEffect::None
        }
        PermissionDockPointer::ScrollCommandDown => {
            dock.scroll_command_down(3);
            ControllerEffect::None
        }
    }
}

pub(super) fn overlay_pointer_effect(
    pointer: OverlayPointer,
    state: &mut TuiState,
) -> ControllerEffect {
    match pointer {
        OverlayPointer::CloseModal => {
            state.back_overlay();
            ControllerEffect::None
        }
        OverlayPointer::Palette(index) => {
            if let Some(Overlay::CommandPalette(palette)) = state.overlay_mut() {
                palette.select(index);
            }
            press_overlay(state, KeyCode::Enter)
        }
        OverlayPointer::PaletteClearQuery => {
            if let Some(Overlay::CommandPalette(palette)) = state.overlay_mut() {
                palette.clear_query();
            }
            ControllerEffect::None
        }
        OverlayPointer::Skill(pointer) => {
            use crate::tui::skills_overlay::SkillsPointer;
            match pointer {
                SkillsPointer::Close => {
                    state.back_overlay();
                    ControllerEffect::None
                }
                SkillsPointer::Back => {
                    if let Some(Overlay::Skills(picker)) = state.overlay_mut() {
                        picker.close_detail();
                    }
                    ControllerEffect::None
                }
                SkillsPointer::InsertSelected => press_overlay(state, KeyCode::Enter),
                SkillsPointer::Row(index) => {
                    if let Some(Overlay::Skills(picker)) = state.overlay_mut() {
                        picker.select(index);
                    }
                    press_overlay(state, KeyCode::Enter)
                }
            }
        }
        OverlayPointer::SessionPicker(pointer) => {
            let command = if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
                picker.handle_pointer(pointer, std::time::Instant::now())
            } else {
                crate::tui::session_picker::SessionPickerCommand::None
            };
            super::overlay_input::session_picker_command_effect(command, state)
        }
        OverlayPointer::Settings(pointer) => {
            use crate::tui::settings_render::SettingsPointer;
            if matches!(pointer, SettingsPointer::Close) {
                state.close_overlay();
                return ControllerEffect::None;
            }
            if settings_editor_open(state) {
                return ControllerEffect::None;
            }
            match pointer {
                SettingsPointer::Close => unreachable!("handled above"),
                SettingsPointer::Back => press_overlay(state, KeyCode::Esc),
                SettingsPointer::Category(category) => {
                    if let Some(Overlay::Settings(settings)) = state.overlay_mut() {
                        settings.select_category(category);
                    }
                    if category == crate::tui::settings_overlay::SettingsCategory::Permissions {
                        ControllerEffect::RefreshPermissions
                    } else {
                        ControllerEffect::None
                    }
                }
                SettingsPointer::Item(item) => {
                    if let Some(Overlay::Settings(settings)) = state.overlay_mut() {
                        settings.select_item(item);
                    }
                    press_overlay(state, KeyCode::Enter)
                }
                SettingsPointer::PermissionEntry { index, revoke } => {
                    let extra = state.managed_permission_item_count();
                    if let Some(Overlay::Settings(settings)) = state.overlay_mut() {
                        settings.select_permission_entry(index, extra);
                    }
                    if revoke {
                        press_overlay(state, KeyCode::Delete)
                    } else {
                        ControllerEffect::None
                    }
                }
                SettingsPointer::Choice(index) => {
                    if let Some(Overlay::Settings(settings)) = state.overlay_mut()
                        && let Some(menu) = settings.choice_menu_mut()
                    {
                        menu.select(index);
                    }
                    press_overlay(state, KeyCode::Enter)
                }
                SettingsPointer::ResetSelected => press_overlay(state, KeyCode::Char('r')),
                SettingsPointer::RevokeSelectedPermission => press_overlay(state, KeyCode::Delete),
            }
        }
        OverlayPointer::DialogClose => press_overlay(state, KeyCode::Enter),
        OverlayPointer::PlanView(pointer) => plan_view_pointer_effect(pointer, state),
        OverlayPointer::HandoffPreview(pointer) => handoff_preview_pointer_effect(pointer, state),
        OverlayPointer::ProviderWorkbench(action) => {
            crate::tui::controller_provider::provider_workbench_pointer_effect(action, state)
        }
        OverlayPointer::Model(index) => {
            if let Some(Overlay::ModelPicker(picker)) = state.overlay_mut() {
                picker.select(index);
            }
            press_overlay(state, KeyCode::Enter)
        }
        OverlayPointer::ModelManual => {
            if let Some(Overlay::ModelPicker(picker)) = state.overlay_mut() {
                let manual_index = picker.visible_models().len();
                picker.select(manual_index);
            }
            press_overlay(state, KeyCode::Enter)
        }
        OverlayPointer::ModelProviderFilter(filter) => {
            if let Some(Overlay::ModelPicker(picker)) = state.overlay_mut() {
                picker.set_provider_filter(filter);
            }
            ControllerEffect::None
        }
        OverlayPointer::ModelClearQuery => {
            if let Some(Overlay::ModelPicker(picker)) = state.overlay_mut() {
                picker.clear_query();
            }
            ControllerEffect::None
        }
        OverlayPointer::Reasoning(index) => {
            if let Some(Overlay::ReasoningPicker(picker)) = state.overlay_mut() {
                picker.select(index);
            }
            press_overlay(state, KeyCode::Enter)
        }
        OverlayPointer::CommandPrevious => {
            crate::tui::command_details::inspect_command(state, CommandNavigation::Previous)
        }
        OverlayPointer::CommandNext => {
            crate::tui::command_details::inspect_command(state, CommandNavigation::Next)
        }
        OverlayPointer::CommandSelect(index) => {
            crate::tui::command_details::inspect_command(state, CommandNavigation::Index(index))
        }
        OverlayPointer::CommandFocusPane(pane) => {
            if let Some(Overlay::CommandDetails(details)) = state.overlay_mut() {
                details.focus_pane(pane);
            }
            ControllerEffect::None
        }
        OverlayPointer::CommandCopyCommand => press_overlay(state, KeyCode::Char('c')),
        OverlayPointer::CommandCopyOutput => press_overlay(state, KeyCode::Char('y')),
        OverlayPointer::CommandUnstageShell => press_overlay(state, KeyCode::Char('x')),
        OverlayPointer::CommandQuoteShell => press_overlay(state, KeyCode::Char('a')),
        OverlayPointer::CommandClose => {
            state.close_overlay();
            ControllerEffect::None
        }
        OverlayPointer::CommandBackToList => {
            if let Some(Overlay::CommandDetails(details)) = state.overlay_mut() {
                details.open_compact_list();
            }
            ControllerEffect::None
        }
        OverlayPointer::Subagent(pointer) => {
            use crate::tui::subagent_view::{SubagentNavOutcome, SubagentTakeoverPointer};
            match pointer {
                SubagentTakeoverPointer::Back => match state.pop_subagent_inspect() {
                    SubagentNavOutcome::Navigated => ControllerEffect::RefreshSubagents,
                    SubagentNavOutcome::Closed | SubagentNavOutcome::Unchanged => {
                        ControllerEffect::None
                    }
                },
                SubagentTakeoverPointer::Close => {
                    state.close_overlay();
                    ControllerEffect::None
                }
                SubagentTakeoverPointer::PopToDepth(depth) => {
                    match state.pop_subagent_inspect_to_depth(depth) {
                        SubagentNavOutcome::Navigated => ControllerEffect::RefreshSubagents,
                        SubagentNavOutcome::Closed | SubagentNavOutcome::Unchanged => {
                            ControllerEffect::None
                        }
                    }
                }
                SubagentTakeoverPointer::Previous => {
                    state.step_subagent_inspect(-1);
                    ControllerEffect::RefreshSubagents
                }
                SubagentTakeoverPointer::Next => {
                    state.step_subagent_inspect(1);
                    ControllerEffect::RefreshSubagents
                }
                SubagentTakeoverPointer::Refresh => ControllerEffect::RefreshSubagents,
                SubagentTakeoverPointer::Stop => state
                    .inspected_subagent_id()
                    .map(ControllerEffect::CancelSubagent)
                    .unwrap_or(ControllerEffect::None),
                SubagentTakeoverPointer::SelectAgent(agent_id) => {
                    state.select_subagent_inspect(agent_id);
                    ControllerEffect::RefreshSubagents
                }
                SubagentTakeoverPointer::DrillIntoAgent(agent_id) => {
                    match state.drill_into_subagent_inspect(&agent_id) {
                        SubagentNavOutcome::Navigated => ControllerEffect::RefreshSubagents,
                        SubagentNavOutcome::Closed | SubagentNavOutcome::Unchanged => {
                            ControllerEffect::None
                        }
                    }
                }
                SubagentTakeoverPointer::Composer => ControllerEffect::None,
                SubagentTakeoverPointer::TimelineToggleCommand(index) => {
                    if let Some(Overlay::SubagentInspect(view)) = state.overlay_mut() {
                        view.child_state_mut().toggle_command_expanded(index);
                    }
                    ControllerEffect::None
                }
                SubagentTakeoverPointer::TimelineToggleThinking(index) => {
                    if let Some(Overlay::SubagentInspect(view)) = state.overlay_mut() {
                        view.child_state_mut().toggle_thinking_expanded(index);
                    }
                    ControllerEffect::None
                }
                SubagentTakeoverPointer::TimelineCopy(text) => ControllerEffect::CopyText(text),
                SubagentTakeoverPointer::TimelineCopyTooLarge => ControllerEffect::CopyTextTooLarge,
                SubagentTakeoverPointer::TimelineOpenUrl(url) => ControllerEffect::OpenUrl(url),
            }
        }
        OverlayPointer::BackgroundTask(pointer) => {
            use crate::tui::task_dock::BackgroundTaskPointer;
            let process_id = state.inspected_background_process_id();
            match pointer {
                BackgroundTaskPointer::Close => {
                    state.close_overlay();
                    ControllerEffect::None
                }
                BackgroundTaskPointer::Refresh => process_id
                    .map(ControllerEffect::InspectBackgroundProcess)
                    .unwrap_or(ControllerEffect::None),
                BackgroundTaskPointer::Stop => process_id
                    .map(ControllerEffect::StopBackgroundProcess)
                    .unwrap_or(ControllerEffect::None),
            }
        }
    }
}

fn settings_editor_open(state: &TuiState) -> bool {
    state.settings_editor_open()
}

fn plan_view_pointer_effect(
    pointer: crate::tui::plan_view::PlanViewPointer,
    state: &mut TuiState,
) -> ControllerEffect {
    use crate::tui::plan_view::{PlanViewAction, PlanViewPointer};
    match pointer {
        PlanViewPointer::Close => {
            state.close_overlay();
            ControllerEffect::None
        }
        PlanViewPointer::SelectPlan(plan_id) => {
            state.select_plan_view(plan_id);
            ControllerEffect::None
        }
        PlanViewPointer::ApproveHandoff | PlanViewPointer::Approve => {
            let handoff = matches!(pointer, PlanViewPointer::ApproveHandoff);
            let Some(Overlay::PlanView(view)) = state.overlay_mut() else {
                return ControllerEffect::None;
            };
            let plan_id = view.selected_plan_id().clone();
            let launch_mode = view.handoff_mode();
            let note = view.take_combined_feedback();
            state.close_overlay();
            ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::Approve {
                plan_id,
                note,
                handoff,
                launch_mode,
            })
        }
        PlanViewPointer::RequestChanges => {
            let action = match state.overlay_mut() {
                Some(Overlay::PlanView(view)) => view.try_request_changes(),
                _ => return ControllerEffect::None,
            };
            match action {
                PlanViewAction::RequestChanges { plan_id, feedback } => {
                    state.close_overlay();
                    ControllerEffect::Plan(
                        crate::tui::plan_controller::PlanEffect::RequestChanges {
                            plan_id,
                            feedback,
                        },
                    )
                }
                _ => ControllerEffect::None,
            }
        }
        PlanViewPointer::Abandon => {
            let Some(Overlay::PlanView(view)) = state.overlay() else {
                return ControllerEffect::None;
            };
            let plan_id = view.selected_plan_id().clone();
            state.close_overlay();
            ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::Abandon(plan_id))
        }
        PlanViewPointer::ToggleComment => {
            if let Some(Overlay::PlanView(view)) = state.overlay_mut() {
                view.toggle_comment_mode();
            }
            ControllerEffect::None
        }
        PlanViewPointer::CopyPlan => {
            let content = match state.overlay() {
                Some(Overlay::PlanView(view)) => state
                    .plan()
                    .plan_by_id(view.selected_plan_id())
                    .map(|doc| doc.content.clone()),
                _ => None,
            };
            content
                .map(ControllerEffect::CopyText)
                .unwrap_or(ControllerEffect::None)
        }
        PlanViewPointer::Composer => {
            if let Some(Overlay::PlanView(view)) = state.overlay_mut() {
                view.focus_feedback();
            }
            ControllerEffect::None
        }
        PlanViewPointer::TimelineCopy(text) => ControllerEffect::CopyText(text),
        PlanViewPointer::TimelineCopyTooLarge => ControllerEffect::CopyTextTooLarge,
        PlanViewPointer::TimelineSelect(selection) => {
            if let Some(Overlay::PlanView(view)) = state.overlay_mut() {
                view.child_state_mut().begin_text_selection(selection);
            }
            ControllerEffect::None
        }
    }
}

fn handoff_preview_pointer_effect(
    pointer: crate::tui::handoff_view::HandoffPreviewPointer,
    state: &mut TuiState,
) -> ControllerEffect {
    use crate::tui::handoff_view::HandoffPreviewPointer;
    match pointer {
        HandoffPreviewPointer::Close | HandoffPreviewPointer::Cancel => {
            state.close_overlay();
            ControllerEffect::None
        }
        HandoffPreviewPointer::SelectMode(mode) => {
            if let Some(Overlay::HandoffPreview(view)) = state.overlay_mut() {
                view.set_launch_mode(mode);
            }
            ControllerEffect::None
        }
        HandoffPreviewPointer::Confirm => {
            let spec = match state.overlay() {
                Some(Overlay::HandoffPreview(view)) => Some(view.to_launch_spec()),
                _ => None,
            };
            state.close_overlay();
            spec.map(ControllerEffect::ConfirmHandoff)
                .unwrap_or(ControllerEffect::None)
        }
        HandoffPreviewPointer::TimelineCopy(text) => ControllerEffect::CopyText(text),
        HandoffPreviewPointer::TimelineCopyTooLarge => ControllerEffect::CopyTextTooLarge,
        HandoffPreviewPointer::TimelineSelect(selection) => {
            if let Some(Overlay::HandoffPreview(view)) = state.overlay_mut() {
                view.child_state_mut().begin_text_selection(selection);
            }
            ControllerEffect::None
        }
    }
}
