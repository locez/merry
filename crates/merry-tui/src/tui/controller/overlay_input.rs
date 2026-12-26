//! Modal overlay keyboard-to-effect translation split out of `controller/input.rs`.

use super::input::preferences_effect;
use crate::tui::{
    command_details::CommandNavigation,
    controller::ControllerEffect,
    overlay::{Overlay, OverlayKeyResult},
    state::TuiState,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub(super) fn handle_plan_view_key(key: KeyEvent, state: &mut TuiState) -> ControllerEffect {
    use crate::tui::plan_view::PlanViewAction;
    let (can_review, plan_content) = match state.overlay() {
        Some(Overlay::PlanView(view)) => {
            let doc = state.plan().plan_by_id(view.selected_plan_id());
            let can_review = doc.is_some_and(|d| {
                matches!(
                    d.summary.status,
                    merry::events::PlanDocumentStatus::AwaitingApproval
                        | merry::events::PlanDocumentStatus::Draft
                )
            });
            let content = doc.map(|d| d.content.clone());
            (can_review, content)
        }
        _ => return ControllerEffect::None,
    };
    let action = match state.overlay_mut() {
        Some(Overlay::PlanView(view)) => view.handle_key(key, can_review, plan_content.as_deref()),
        _ => return ControllerEffect::None,
    };
    match action {
        PlanViewAction::Consumed => ControllerEffect::None,
        PlanViewAction::Close => {
            state.close_overlay();
            ControllerEffect::None
        }
        PlanViewAction::StepPlan(delta) => {
            state.step_plan_view(delta);
            ControllerEffect::None
        }
        PlanViewAction::CopyText(text) => ControllerEffect::CopyText(text),
        PlanViewAction::Approve {
            plan_id,
            note,
            handoff,
            launch_mode,
        } => {
            state.close_overlay();
            ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::Approve {
                plan_id,
                note,
                handoff,
                launch_mode,
            })
        }
        PlanViewAction::RequestChanges { plan_id, feedback } => {
            state.close_overlay();
            ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::RequestChanges {
                plan_id,
                feedback,
            })
        }
        PlanViewAction::Abandon(plan_id) => {
            state.close_overlay();
            ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::Abandon(plan_id))
        }
    }
}

pub(super) fn overlay_key_effect(
    result: OverlayKeyResult,
    state: &mut TuiState,
) -> ControllerEffect {
    match result {
        OverlayKeyResult::Consumed => ControllerEffect::None,
        OverlayKeyResult::PreviousCommand => {
            crate::tui::command_details::inspect_command(state, CommandNavigation::Previous)
        }
        OverlayKeyResult::NextCommand => {
            crate::tui::command_details::inspect_command(state, CommandNavigation::Next)
        }
        OverlayKeyResult::UnstageUserShell(id) => {
            state.unstage_user_shell(id);
            if let Some(Overlay::CommandDetails(details)) = state.overlay_mut() {
                details.set_user_shell_state(crate::tui::user_shell::UserShellContextState::Local);
                details.set_feedback("Removed from pending send".to_owned());
            }
            ControllerEffect::None
        }
        OverlayKeyResult::QuoteUserShell(id) => {
            state.close_overlay();
            state.insert_shell_quote(id);
            ControllerEffect::None
        }
        OverlayKeyResult::CopyText(text) => ControllerEffect::CopyText(text),
        OverlayKeyResult::Close => {
            state.close_overlay();
            ControllerEffect::None
        }
        OverlayKeyResult::Back => {
            state.back_overlay();
            ControllerEffect::None
        }
        OverlayKeyResult::Run(command) => {
            crate::tui::command_controller::run_palette_command(command, state)
        }
        OverlayKeyResult::SwitchProvider(alias) => {
            state.close_overlay();
            ControllerEffect::Provider(
                crate::tui::provider_overlay::ProviderOverlayAction::SelectProvider(alias),
            )
        }
        OverlayKeyResult::SetReasoning(effort) => {
            state.close_overlay();
            if let Some(alias) = state.active_or_first_provider_alias() {
                let model = state
                    .preferences()
                    .model_for_provider(&alias)
                    .map(str::to_owned)
                    .unwrap_or_else(|| state.model_label().to_owned());
                let parsed = effort
                    .as_deref()
                    .and_then(|v| merry::providers::ReasoningEffort::new(v).ok());
                ControllerEffect::Provider(
                    crate::tui::provider_overlay::ProviderOverlayAction::SelectReasoning {
                        alias,
                        model,
                        reasoning_effort: parsed,
                        target: crate::tui::provider_selection::ModelPickerTarget::QuickReasoning,
                    },
                )
            } else {
                ControllerEffect::Provider(
                    crate::tui::provider_overlay::ProviderOverlayAction::OpenProviderManager,
                )
            }
        }
        OverlayKeyResult::OpenSetting(item) => {
            state.open_settings_item(item);
            if item.category() == crate::tui::settings_overlay::SettingsCategory::Permissions {
                ControllerEffect::RefreshPermissions
            } else {
                ControllerEffect::None
            }
        }
        OverlayKeyResult::AdjustSetting(item, direction) => {
            if state.adjust_setting(item, direction) {
                preferences_effect(item, state.preferences().clone())
            } else {
                ControllerEffect::None
            }
        }
        OverlayKeyResult::ToggleSetting(item) => {
            if state.toggle_setting(item) {
                preferences_effect(item, state.preferences().clone())
            } else {
                ControllerEffect::None
            }
        }
        OverlayKeyResult::ResetSetting(item) => {
            if state.reset_setting(item) {
                preferences_effect(item, state.preferences().clone())
            } else {
                ControllerEffect::None
            }
        }
        OverlayKeyResult::BeginSettingEdit(item) => {
            state.begin_settings_inline_edit(item);
            ControllerEffect::None
        }
        OverlayKeyResult::CommitSettingEdit { item, value } => {
            if state.commit_settings_inline_edit(item, value) {
                preferences_effect(item, state.preferences().clone())
            } else {
                ControllerEffect::None
            }
        }
        OverlayKeyResult::PickSettingModel(item) => match state.settings_model_picker_request(item)
        {
            Some((alias, target)) => ControllerEffect::Provider(
                crate::tui::provider_overlay::ProviderOverlayAction::OpenModelPicker {
                    alias,
                    target,
                },
            ),
            None => {
                state.set_settings_notice(Some(
                    "Add or select a provider first before picking a model".to_owned(),
                ));
                ControllerEffect::None
            }
        },
        OverlayKeyResult::PickSettingReasoning(item) => {
            if !state.open_settings_reasoning_picker(item) {
                state.set_settings_notice(Some(
                    "Add or select a provider first before picking a thinking mode".to_owned(),
                ));
            }
            ControllerEffect::None
        }
        OverlayKeyResult::OpenSettingChoices(item) => {
            if !state.open_settings_choice_menu(item)
                && state.adjust_setting(item, crate::tui::overlay::SettingDirection::Next)
            {
                preferences_effect(item, state.preferences().clone())
            } else {
                ControllerEffect::None
            }
        }
        OverlayKeyResult::PreviewSettingChoice { item, index } => {
            state.preview_setting_choice(item, index);
            ControllerEffect::None
        }
        OverlayKeyResult::CommitSettingChoice => match state.commit_settings_choice() {
            Some(item) => preferences_effect(item, state.preferences().clone()),
            None => ControllerEffect::None,
        },
        OverlayKeyResult::CancelSettingChoice => {
            state.cancel_settings_choice();
            ControllerEffect::None
        }
        OverlayKeyResult::CaptureShortcut { action, key } => {
            if state.apply_shortcut_capture(action, key) {
                ControllerEffect::PersistPreferences(state.preferences().clone())
            } else {
                ControllerEffect::None
            }
        }
        OverlayKeyResult::RevokePermissionEntry(index) => {
            revoke_permission_entry_effect(index, state)
        }
        OverlayKeyResult::ActivatePermissionEntry(index) => {
            use crate::tui::settings_permissions::PermissionManagedItem;
            match state.managed_permission_items().get(index) {
                Some(PermissionManagedItem::TrustWorkspaceReadWrite) => {
                    ControllerEffect::TrustWorkspaceReadWrite
                }
                Some(PermissionManagedItem::ClearAllSessionGrants { .. }) => {
                    ControllerEffect::ClearSessionGrants
                }
                Some(PermissionManagedItem::SavedWorkspace(_)) => {
                    state.set_settings_notice(Some(
                        "Press Backspace or Delete to remove this saved rule".to_owned(),
                    ));
                    ControllerEffect::None
                }
                Some(_) => {
                    state.set_settings_notice(Some(
                        "Press Backspace or Delete to revoke this entry".to_owned(),
                    ));
                    ControllerEffect::None
                }
                None => ControllerEffect::None,
            }
        }
        OverlayKeyResult::InsertSkill(name) => {
            state.close_overlay();
            state.insert_skill_token(&name);
            ControllerEffect::None
        }
        OverlayKeyResult::ConfirmHandoff(spec) => {
            state.close_overlay();
            ControllerEffect::ConfirmHandoff(spec)
        }
        OverlayKeyResult::SessionPicker(command) => session_picker_command_effect(command, state),
        OverlayKeyResult::Provider(
            crate::tui::provider_overlay::ProviderOverlayAction::Consumed
            | crate::tui::provider_overlay::ProviderOverlayAction::Back,
        ) => ControllerEffect::None,
        OverlayKeyResult::Provider(action) => ControllerEffect::Provider(action),
        OverlayKeyResult::SubagentBack => match state.pop_subagent_inspect() {
            crate::tui::subagent_view::SubagentNavOutcome::Navigated => {
                ControllerEffect::RefreshSubagents
            }
            crate::tui::subagent_view::SubagentNavOutcome::Closed
            | crate::tui::subagent_view::SubagentNavOutcome::Unchanged => ControllerEffect::None,
        },
        OverlayKeyResult::SubagentPrevious => {
            state.step_subagent_inspect(-1);
            ControllerEffect::RefreshSubagents
        }
        OverlayKeyResult::SubagentNext => {
            state.step_subagent_inspect(1);
            ControllerEffect::RefreshSubagents
        }
        OverlayKeyResult::SubagentRefresh => ControllerEffect::RefreshSubagents,
        OverlayKeyResult::SubagentStop(agent_id) => ControllerEffect::CancelSubagent(agent_id),
        OverlayKeyResult::SubagentSendMessage { agent_id, message } => {
            ControllerEffect::SendSubagentMessage { agent_id, message }
        }
        OverlayKeyResult::RefreshBackgroundTask(id) => {
            ControllerEffect::InspectBackgroundProcess(id)
        }
        OverlayKeyResult::StopBackgroundTask(id) => ControllerEffect::StopBackgroundProcess(id),
    }
}

fn revoke_permission_entry_effect(index: usize, state: &TuiState) -> ControllerEffect {
    use crate::tui::settings_permissions::PermissionManagedItem;
    match state.managed_permission_items().into_iter().nth(index) {
        Some(PermissionManagedItem::TrustWorkspaceReadWrite) => {
            ControllerEffect::TrustWorkspaceReadWrite
        }
        Some(PermissionManagedItem::ActiveSessionGrant { id, .. }) => {
            ControllerEffect::RevokeSessionGrant(id)
        }
        Some(PermissionManagedItem::ClearAllSessionGrants { .. }) => {
            ControllerEffect::ClearSessionGrants
        }
        Some(PermissionManagedItem::SessionReviewNote { id, .. }) => {
            ControllerEffect::RevokeReviewGuidance(id)
        }
        Some(PermissionManagedItem::SavedWorkspace(item)) => {
            ControllerEffect::DeleteSavedWorkspacePermission(item)
        }
        None => ControllerEffect::None,
    }
}

pub(super) fn press_overlay(state: &mut TuiState, code: KeyCode) -> ControllerEffect {
    let extra_permission_items = state.managed_permission_item_count();
    let Some(overlay) = state.overlay_mut() else {
        return ControllerEffect::None;
    };
    let result = overlay.handle_key_with_permission_count(
        KeyEvent::new(code, KeyModifiers::NONE),
        extra_permission_items,
    );
    overlay_key_effect(result, state)
}

pub(super) fn session_picker_command_effect(
    command: crate::tui::session_picker::SessionPickerCommand,
    state: &mut TuiState,
) -> ControllerEffect {
    use crate::tui::session_picker::SessionPickerCommand;
    match command {
        SessionPickerCommand::None => ControllerEffect::None,
        SessionPickerCommand::Close => {
            state.close_overlay();
            ControllerEffect::None
        }
        other => ControllerEffect::SessionPickerAction(other),
    }
}
