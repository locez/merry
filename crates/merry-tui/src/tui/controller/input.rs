//! Synchronous keyboard and paste input-to-effect translation; pointer routing lives in `pointer.rs`.

use crate::tui::{
    command_details::CommandNavigation,
    controller::ControllerEffect,
    input::{DraftImage, TuiSubmission},
    keymap::KeyAction,
    overlay::{Overlay, OverlayKeyResult},
    preferences::TuiPreferences,
    state::{PendingEditCommit, TuiState},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub(super) const TIMELINE_SCROLL_STEP: usize = 5;

pub(crate) fn handle_key_action(action: KeyAction, state: &mut TuiState) -> ControllerEffect {
    match action {
        KeyAction::Submit => dispatch_submit(state, ControllerEffect::Submit),
        KeyAction::CancelInputOrQuit => {
            if state.discard_comment_draft() {
                ControllerEffect::None
            } else if state.cancel_input_or_mark_quit() {
                ControllerEffect::Quit
            } else {
                ControllerEffect::None
            }
        }
        KeyAction::InsertNewline => {
            state.insert_input_newline();
            ControllerEffect::None
        }
        KeyAction::PasteImage => ControllerEffect::PasteImage,
        #[cfg(feature = "web")]
        KeyAction::OpenSessionInBrowser => ControllerEffect::OpenSessionInBrowser,
        KeyAction::OpenCommandPanel => {
            state.open_command_palette();
            ControllerEffect::None
        }
        KeyAction::OpenCommandDetails => {
            if matches!(state.overlay(), Some(Overlay::CommandDetails(_))) {
                state.close_overlay();
                ControllerEffect::None
            } else {
                crate::tui::command_details::inspect_command(state, CommandNavigation::Latest)
            }
        }
        KeyAction::TogglePlan => {
            if matches!(state.overlay(), Some(Overlay::PlanView(_))) {
                state.close_overlay();
                ControllerEffect::None
            } else if state.plan().has_plans() {
                state.open_plan_view(None);
                ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::RefreshPlans)
            } else {
                ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::SetMode {
                    enabled: !state.plan().is_plan_mode_on(),
                    initial_prompt: None,
                })
            }
        }
        KeyAction::Interrupt => {
            if state.can_interrupt_run() || state.is_distilling_handoff() {
                ControllerEffect::Interrupt
            } else if state.is_interrupting() {
                state.follow_latest();
                state.repeat_stop_feedback();
                ControllerEffect::None
            } else {
                if !state.escape_comment_mode() {
                    state.follow_latest_if_detached();
                }
                ControllerEffect::None
            }
        }
        KeyAction::Quit => ControllerEffect::Quit,
        KeyAction::ScrollUp => {
            match state.scroll_timeline_up_and_maybe_load_archive(TIMELINE_SCROLL_STEP) {
                Some(segment) => ControllerEffect::LoadArchiveSegment(segment),
                None => ControllerEffect::None,
            }
        }
        KeyAction::ScrollDown => {
            state.scroll_timeline_down_by(TIMELINE_SCROLL_STEP);
            ControllerEffect::None
        }
        KeyAction::ReviewPreviousUserInput => {
            state.jump_to_previous_user_input();
            ControllerEffect::None
        }
        KeyAction::JumpToLatestResponse => {
            state.jump_to_latest_response();
            ControllerEffect::None
        }
        KeyAction::HistoryPrevious => {
            state.previous_input_history();
            ControllerEffect::None
        }
        KeyAction::HistoryNext => {
            state.next_input_history();
            ControllerEffect::None
        }
        KeyAction::HistorySearch => {
            state.begin_or_older_history_search();
            ControllerEffect::None
        }
        KeyAction::ToggleComment => {
            state.toggle_comment_mode();
            ControllerEffect::None
        }
        KeyAction::SendComments => send_comments(state, ControllerEffect::Submit),
    }
}

fn dispatch_submit(
    state: &mut TuiState,
    submit: impl FnOnce(TuiSubmission) -> ControllerEffect,
) -> ControllerEffect {
    if !state.is_commenting() {
        return submit_input(state, submit);
    }
    if let Some(effect) = crate::tui::command_controller::slash_input_effect(state) {
        return effect;
    }
    if state.pending_comment_quote().is_some() {
        state.pin_pending_comment();
        return ControllerEffect::None;
    }
    if state.comment_count() > 0 {
        return send_comments(state, submit);
    }
    submit_input(state, submit)
}

fn send_comments(
    state: &mut TuiState,
    submit: impl FnOnce(TuiSubmission) -> ControllerEffect,
) -> ControllerEffect {
    if state.is_distilling_handoff() {
        state.follow_latest_if_detached();
        state.push_timeline_item(crate::tui::state::TimelineItem::Muted {
            title: "Handoff".to_owned(),
            detail: "distillation in progress (press Esc to cancel before sending)".to_owned(),
        });
        return ControllerEffect::None;
    }
    let Some(submission) = state.take_comment_submission() else {
        return ControllerEffect::None;
    };
    state.follow_latest_if_detached();
    submit(submission)
}

pub(super) fn submit_input(
    state: &mut TuiState,
    submit: impl FnOnce(TuiSubmission) -> ControllerEffect,
) -> ControllerEffect {
    if let Some(effect) = crate::tui::command_controller::slash_input_effect(state) {
        return effect;
    }
    if state.is_distilling_handoff() {
        state.follow_latest_if_detached();
        state.push_timeline_item(crate::tui::state::TimelineItem::Muted {
            title: "Handoff".to_owned(),
            detail: "distillation in progress (press Esc to cancel before sending)".to_owned(),
        });
        return ControllerEffect::None;
    }
    state.follow_latest_if_detached();
    if let Some(submission) = state.take_input_for_submit() {
        return submit(submission);
    }
    if !state.is_active_run() && state.queue_preview().paused && state.has_queue_preview_items() {
        return ControllerEffect::FlushPendingInputs;
    }
    ControllerEffect::None
}

fn history_search_key(key: KeyEvent, state: &mut TuiState) -> ControllerEffect {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);
    match key.code {
        KeyCode::Char('r' | 'R') if control && !alt && !super_key => {
            state.begin_or_older_history_search();
            ControllerEffect::None
        }
        KeyCode::Char('s' | 'S') if control && !alt && !super_key => {
            state.newer_history_search();
            ControllerEffect::None
        }
        KeyCode::Down if !control && !alt && !shift && !super_key => {
            state.begin_or_older_history_search();
            ControllerEffect::None
        }
        KeyCode::Up if !control && !alt && !shift && !super_key => {
            state.newer_history_search();
            ControllerEffect::None
        }
        KeyCode::Char('c' | 'C') if (control || super_key) && !alt => {
            if let Some(selected) = state.history_search_selected_text() {
                ControllerEffect::CopyText(selected)
            } else if super_key {
                ControllerEffect::None
            } else {
                state.cancel_history_search();
                ControllerEffect::None
            }
        }
        KeyCode::Char('x' | 'X') if (control || super_key) && !alt => {
            if let Some(cut) = state.history_search_cut_selection() {
                ControllerEffect::CopyText(cut)
            } else {
                ControllerEffect::None
            }
        }
        KeyCode::Char('g' | 'G') if control && !alt && !super_key => {
            state.cancel_history_search();
            ControllerEffect::None
        }
        KeyCode::Esc => {
            if !state.history_search_clear_selection() {
                state.cancel_history_search();
            }
            ControllerEffect::None
        }
        KeyCode::Enter | KeyCode::Tab if !control && !alt && !shift && !super_key => {
            state.accept_history_search();
            ControllerEffect::None
        }
        _ => {
            state.history_search_handle_key(key);
            ControllerEffect::None
        }
    }
}

pub(crate) fn handle_key_event(key: KeyEvent, state: &mut TuiState) -> ControllerEffect {
    let effect = handle_key_event_inner(key, state);
    state.note_timeline_review_activity();
    effect
}

fn handle_key_event_inner(key: KeyEvent, state: &mut TuiState) -> ControllerEffect {
    state.clear_all_hovered_links();
    if state.overlay().is_none() && state.clear_text_selection() && key.code == KeyCode::Esc {
        return ControllerEffect::None;
    }
    if state.overlay().is_none() && state.history_search_active() {
        return history_search_key(key, state);
    }
    if state.overlay().is_none() && state.is_editing_pending() {
        return pending_edit_key(key, state);
    }
    if matches!(state.overlay(), Some(Overlay::CommandDetails(_)))
        && state.keymap().action_for(key.into()) == Some(KeyAction::OpenCommandDetails)
    {
        return handle_key_action(KeyAction::OpenCommandDetails, state);
    }
    if matches!(state.overlay(), Some(Overlay::PlanView(_))) {
        if state.keymap().action_for(key.into()) == Some(KeyAction::TogglePlan) {
            state.close_overlay();
            return ControllerEffect::None;
        }
        return handle_plan_view_key(key, state);
    }
    let extra_permission_items = state.managed_permission_item_count();
    if let Some(overlay) = state.overlay_mut() {
        let result = overlay.handle_key_with_permission_count(key, extra_permission_items);
        return overlay_key_effect(result, state);
    }

    if state.completion_menu().is_some() {
        let slash_completion = state
            .completion_menu()
            .is_some_and(crate::tui::completion::CompletionMenu::is_slash);
        match key.code {
            KeyCode::Enter if slash_completion => {
                state.accept_completion();
                if input_is_auto_submittable_slash(state) {
                    return handle_key_action(KeyAction::Submit, state);
                }
                return ControllerEffect::None;
            }
            KeyCode::Enter | KeyCode::Tab => {
                state.accept_completion();
                return ControllerEffect::None;
            }
            KeyCode::Down => {
                state.select_next_completion();
                return ControllerEffect::None;
            }
            KeyCode::Up => {
                state.select_previous_completion();
                return ControllerEffect::None;
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                state.select_next_completion();
                return ControllerEffect::None;
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                state.select_previous_completion();
                return ControllerEffect::None;
            }
            KeyCode::Esc => {
                state.close_completion_menu();
                return ControllerEffect::None;
            }
            _ => {}
        }
    }

    if key.code == KeyCode::BackTab
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && !key.modifiers.contains(KeyModifiers::SUPER)
    {
        return ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::SetMode {
            enabled: !state.plan().is_plan_mode_on(),
            initial_prompt: None,
        });
    }

    if key.code == KeyCode::Backspace && key.modifiers.is_empty() && state.restore_last_comment() {
        return ControllerEffect::None;
    }

    // Composer text-selection & modern editor shortcuts take precedence over
    // global cancel/interrupt when a selection is active in the composer.
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);

    if key.code == KeyCode::Esc && key.modifiers.is_empty() && state.clear_input_selection() {
        return ControllerEffect::None;
    }

    if matches!(key.code, KeyCode::Char('c' | 'C')) && (ctrl || super_key) && !alt {
        let mapped = state.keymap().action_for(key.into());
        let allow_copy = super_key || matches!(mapped, None | Some(KeyAction::CancelInputOrQuit));
        if allow_copy && let Some(selected) = state.selected_input_text() {
            return ControllerEffect::CopyText(selected);
        }
        if super_key {
            return ControllerEffect::None;
        }
    }

    if matches!(key.code, KeyCode::Char('x' | 'X')) && (ctrl || super_key) && !alt {
        let mapped = state.keymap().action_for(key.into());
        if (super_key || mapped.is_none())
            && let Some(cut) = state.cut_input_selection()
        {
            return ControllerEffect::CopyText(cut);
        }
        if super_key {
            return ControllerEffect::None;
        }
    }

    if matches!(key.code, KeyCode::Char('v' | 'V')) && super_key && !ctrl && !alt {
        return ControllerEffect::PasteImage;
    }

    if key.code == KeyCode::Enter && shift && !ctrl && !alt && !super_key {
        state.insert_input_newline();
        return ControllerEffect::None;
    }

    if matches!(key.code, KeyCode::Up | KeyCode::Down) && shift && !ctrl && !alt && !super_key {
        state.select_input_line(key.code == KeyCode::Down);
        return ControllerEffect::None;
    }

    if key.modifiers.is_empty()
        && matches!(key.code, KeyCode::Up | KeyCode::Down)
        && state.move_input_line(key.code == KeyCode::Down)
    {
        return ControllerEffect::None;
    }

    if let Some(action) = state.keymap().action_for(key.into()) {
        return handle_key_action(action, state);
    }
    state.handle_input_key(key);
    ControllerEffect::None
}

pub(super) fn preferences_effect(
    item: crate::tui::overlay::SettingItem,
    preferences: TuiPreferences,
) -> ControllerEffect {
    if item.is_action_only() {
        ControllerEffect::None
    } else if item.is_ui_only() {
        ControllerEffect::PersistPreferences(preferences)
    } else {
        ControllerEffect::ApplyRuntimePreferences(preferences)
    }
}

pub(super) fn input_is_auto_submittable_slash(state: &TuiState) -> bool {
    state.plain_input_text().is_some_and(|text| {
        matches!(
            crate::tui::command::match_slash_input(text),
            crate::tui::command::SlashCommandMatch::Known(command, None)
                if !command.requires_args()
        )
    })
}

fn handle_plan_view_key(key: KeyEvent, state: &mut TuiState) -> ControllerEffect {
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

fn overlay_key_effect(result: OverlayKeyResult, state: &mut TuiState) -> ControllerEffect {
    match result {
        OverlayKeyResult::Consumed => ControllerEffect::None,
        OverlayKeyResult::PreviousCommand => {
            crate::tui::command_details::inspect_command(state, CommandNavigation::Previous)
        }
        OverlayKeyResult::NextCommand => {
            crate::tui::command_details::inspect_command(state, CommandNavigation::Next)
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
        OverlayKeyResult::ResolvePermission {
            approval_id,
            action,
            note,
        } => {
            state.dismiss_permission_review();
            ControllerEffect::ResolvePermission {
                approval_id,
                action,
                note,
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

pub(crate) fn handle_paste_event(text: &str, state: &mut TuiState) -> ControllerEffect {
    state.clear_text_selection();
    let effect = if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
        let command = picker.handle_paste(text);
        session_picker_command_effect(command, state)
    } else {
        let handled = state.overlay().is_none()
            && (state.history_search_paste(text) || state.paste_into_pending_edit(text));
        if !handled && !state.insert_overlay_paste(text) {
            state.insert_input_paste(text);
        }
        ControllerEffect::None
    };
    state.note_timeline_review_activity();
    effect
}

pub(super) fn commit_pending_edit_effect(state: &mut TuiState, resume: bool) -> ControllerEffect {
    match state.commit_pending_edit() {
        Some(PendingEditCommit::Update { id, text }) => {
            ControllerEffect::UpdatePendingInput { id, text, resume }
        }
        Some(PendingEditCommit::Remove { id }) => ControllerEffect::RemovePendingInput {
            id,
            resume: Some(resume),
        },
        None => ControllerEffect::None,
    }
}

fn pending_edit_key(key: KeyEvent, state: &mut TuiState) -> ControllerEffect {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);
    match key.code {
        KeyCode::Enter if !ctrl && !alt && !shift && !super_key => {
            commit_pending_edit_effect(state, true)
        }
        KeyCode::Esc if key.modifiers.is_empty() => {
            if state.clear_pending_edit_selection() {
                ControllerEffect::None
            } else if let Some(paused_before_edit) = state.cancel_pending_edit() {
                ControllerEffect::SetPendingPaused(paused_before_edit)
            } else {
                ControllerEffect::None
            }
        }
        KeyCode::Char('c' | 'C') if (ctrl || super_key) && !alt => {
            if let Some(selected) = state.selected_pending_edit_text() {
                ControllerEffect::CopyText(selected)
            } else if super_key {
                ControllerEffect::None
            } else if let Some(paused_before_edit) = state.cancel_pending_edit() {
                ControllerEffect::SetPendingPaused(paused_before_edit)
            } else {
                ControllerEffect::None
            }
        }
        KeyCode::Char('x' | 'X') if (ctrl || super_key) && !alt => {
            if let Some(cut) = state.cut_pending_edit_selection() {
                ControllerEffect::CopyText(cut)
            } else {
                ControllerEffect::None
            }
        }
        _ => {
            state.handle_pending_edit_key(key);
            ControllerEffect::None
        }
    }
}

pub(in crate::tui) fn project_local_effect(effect: &ControllerEffect, state: &mut TuiState) {
    match effect {
        ControllerEffect::Submit(submission) => {
            state.follow_latest_if_detached();
            if !state.is_active_run() && !state.queue_preview().paused {
                state.push_local_user_echo(crate::tui::handoff_launch::display_user_message_text(
                    submission.text.clone(),
                ));
                state.project_local_run_start();
            }
        }
        ControllerEffect::Interrupt if state.can_interrupt_run() => {
            state.follow_latest();
            state.begin_stop_feedback();
        }
        _ => {}
    }
}

pub(crate) fn apply_clipboard_image_completion(
    result: Result<DraftImage, String>,
    state: &mut TuiState,
) {
    let result = result.and_then(|image| {
        state
            .insert_input_image(image)
            .map_err(|error| error.to_string())
    });
    if let Err(error) = result {
        state.push_timeline_item(crate::tui::state::TimelineItem::Diagnostic {
            title: "clipboard_image".to_owned(),
            body: error,
        });
    }
}
