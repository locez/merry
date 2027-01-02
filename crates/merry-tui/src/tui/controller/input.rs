//! Synchronous keyboard and paste input-to-effect translation; pointer routing lives in `pointer.rs`.

use super::overlay_input::{
    handle_plan_view_key, overlay_key_effect, session_picker_command_effect,
};
use crate::tui::{
    command::{PaletteCommand, SlashCommandMatch, match_slash_input},
    command_details::CommandNavigation,
    controller::ControllerEffect,
    input::{DraftImage, TuiSubmission},
    keymap::{KeyAction, command_key_from_option_glyph, normalize_command_key},
    overlay::Overlay,
    permission_dock::{PermissionDockKeyResult, PermissionDockMode},
    preferences::TuiPreferences,
    state::{PendingDockItemId, PendingEditCommit, TuiState},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

pub(super) const TIMELINE_SCROLL_STEP: usize = 5;

pub(crate) fn handle_key_action(action: KeyAction, state: &mut TuiState) -> ControllerEffect {
    if state.is_editing_pending() {
        match action {
            KeyAction::CancelInputOrQuit if state.is_running_user_shell() => {
                return ControllerEffect::CancelUserShell;
            }
            KeyAction::Submit => return commit_pending_edit_effect(state),
            KeyAction::Interrupt | KeyAction::CancelInputOrQuit => {
                return cancel_pending_edit_effect(state);
            }
            KeyAction::PasteImage
            | KeyAction::HistoryPrevious
            | KeyAction::HistoryNext
            | KeyAction::HistorySearch
            | KeyAction::ToggleComment
            | KeyAction::SendComments => return ControllerEffect::None,
            _ => {}
        }
    }
    match action {
        KeyAction::Submit => dispatch_submit(state, ControllerEffect::Submit),
        KeyAction::CancelInputOrQuit => {
            if state.is_running_user_shell() {
                ControllerEffect::CancelUserShell
            } else if state.discard_comment_draft() {
                ControllerEffect::None
            } else if state.is_active_run() || state.is_distilling_handoff() {
                if state.clear_cancelable_input() {
                    ControllerEffect::None
                } else if state.can_interrupt_run() || state.is_distilling_handoff() {
                    ControllerEffect::Interrupt
                } else {
                    state.follow_latest();
                    state.repeat_stop_feedback();
                    ControllerEffect::None
                }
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
            } else if state.is_running_user_shell() {
                ControllerEffect::CancelUserShell
            } else if state.exit_shell_mode() {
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
        KeyAction::FocusPendingDock => {
            state.toggle_pending_dock_focus();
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
    if let Some(raw_cmd) = state.pending_user_shell_command() {
        if state.is_running_user_shell() {
            state.show_clipboard_feedback(
                "Shell command already running — press Ctrl+C to stop".into(),
                true,
            );
            return ControllerEffect::None;
        }
        let cmd = raw_cmd.trim().to_owned();
        state.clear_input();
        if cmd.is_empty() {
            state.show_clipboard_feedback("Shell mode exited (empty command)".into(), false);
            return ControllerEffect::None;
        }
        state.follow_latest_if_detached();
        return ControllerEffect::RunUserShell(cmd);
    }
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
    if !state.is_active_run() && state.queue_preview().paused && !state.queue_preview().is_empty() {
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

    // Priority 1: Modal `OverlayState.stack` top always takes precedence over the approval dock.
    if matches!(state.overlay(), Some(Overlay::CommandDetails(_)))
        && resolve_command_action(state, key) == Some(KeyAction::OpenCommandDetails)
    {
        return handle_key_action(KeyAction::OpenCommandDetails, state);
    }
    if matches!(state.overlay(), Some(Overlay::PlanView(_))) {
        if resolve_command_action(state, key) == Some(KeyAction::TogglePlan) {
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

    if state.clear_text_selection() && key.code == KeyCode::Esc {
        return ControllerEffect::None;
    }

    // Priority 2 (`Docked | FullScreen`) and Priority 3 (`MinimizedPeek`):
    // dedicated permission dock takes precedence over Composer, history search, and pending edits.
    if let Some(mode) = state.permission_dock().map(|dock| dock.mode()) {
        if state.is_running_user_shell()
            && resolve_command_action(state, key) == Some(KeyAction::CancelInputOrQuit)
        {
            return ControllerEffect::CancelUserShell;
        }
        return match mode {
            PermissionDockMode::Docked | PermissionDockMode::FullScreen => {
                handle_expanded_permission_key(key, state)
            }
            PermissionDockMode::MinimizedPeek => handle_minimized_permission_key(key, state),
        };
    }

    if state.history_search_active() {
        return history_search_key(key, state);
    }
    if state.is_pending_dock_focused() {
        return pending_dock_key(key, state);
    }

    if let Some(menu) = state.completion_menu() {
        let slash_completion = menu.is_slash();
        let accept_on_enter = menu.accepts_on_enter();
        match key.code {
            KeyCode::Enter if slash_completion => {
                state.accept_completion();
                if !state.is_editing_pending() && input_is_auto_submittable_slash(state) {
                    return handle_key_action(KeyAction::Submit, state);
                }
                return ControllerEffect::None;
            }
            KeyCode::Enter if accept_on_enter => {
                state.accept_completion();
                return ControllerEffect::None;
            }
            KeyCode::Enter => {
                state.close_completion_menu();
            }
            KeyCode::Tab => {
                state.accept_completion();
                return ControllerEffect::None;
            }
            KeyCode::Down if key.modifiers.is_empty() => {
                state.select_next_completion();
                return ControllerEffect::None;
            }
            KeyCode::Up if key.modifiers.is_empty() => {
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

    if state.is_shell_mode() && key.code == KeyCode::Tab && key.modifiers.is_empty() {
        state.trigger_shell_path_completion();
        return ControllerEffect::None;
    }

    if !state.is_editing_pending()
        && key.code == KeyCode::BackTab
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && !key.modifiers.contains(KeyModifiers::SUPER)
    {
        return ControllerEffect::Plan(crate::tui::plan_controller::PlanEffect::SetMode {
            enabled: !state.plan().is_plan_mode_on(),
            initial_prompt: None,
        });
    }

    if !state.is_editing_pending()
        && key.code == KeyCode::Backspace
        && key.modifiers.is_empty()
        && state.is_shell_mode()
        && state.plain_input_text() == Some("")
    {
        state.exit_shell_mode();
        return ControllerEffect::None;
    }

    if !state.is_editing_pending()
        && key.code == KeyCode::Backspace
        && key.modifiers.is_empty()
        && state.restore_last_comment()
    {
        return ControllerEffect::None;
    }

    // Composer text-selection & modern editor shortcuts take precedence over
    // global cancel/interrupt when a selection is active in the composer.
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);

    if !state.is_editing_pending()
        && !state.is_commenting()
        && !state.is_shell_mode()
        && state.plain_input_text() == Some("")
        && key.code == KeyCode::Char('!')
        && !ctrl
        && !alt
        && !super_key
        && !key
            .modifiers
            .intersects(KeyModifiers::HYPER | KeyModifiers::META)
    {
        state.enter_shell_mode();
        return ControllerEffect::None;
    }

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
        return if state.is_editing_pending() {
            ControllerEffect::None
        } else {
            ControllerEffect::PasteImage
        };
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
        if action == KeyAction::CancelInputOrQuit && key.kind != KeyEventKind::Press {
            return ControllerEffect::None;
        }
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

fn handle_expanded_permission_key(key: KeyEvent, state: &mut TuiState) -> ControllerEffect {
    let Some(dock) = state.permission_dock_mut() else {
        return ControllerEffect::None;
    };
    match dock.handle_key(key) {
        PermissionDockKeyResult::Consumed => ControllerEffect::None,
        PermissionDockKeyResult::Submit {
            approval_id,
            action,
            note,
        } => ControllerEffect::ResolvePermission {
            approval_id,
            action,
            note,
        },
    }
}

fn handle_minimized_permission_key(key: KeyEvent, state: &mut TuiState) -> ControllerEffect {
    let plain_key = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    if key.code == KeyCode::Enter && plain_key {
        state.clear_pending_quit_arm();
        if let Some(dock) = state.permission_dock_mut() {
            dock.expand();
        }
        return ControllerEffect::None;
    }
    if key.code == KeyCode::Up && plain_key {
        state.clear_pending_quit_arm();
        return match state.scroll_timeline_up_and_maybe_load_archive(1) {
            Some(segment) => ControllerEffect::LoadArchiveSegment(segment),
            None => ControllerEffect::None,
        };
    }
    if key.code == KeyCode::Down && plain_key {
        state.clear_pending_quit_arm();
        state.scroll_timeline_down_by(1);
        return ControllerEffect::None;
    }

    match resolve_command_action(state, key) {
        Some(KeyAction::CancelInputOrQuit) => {
            if key.kind == KeyEventKind::Press && state.arm_or_confirm_quit_preserving_input() {
                ControllerEffect::Quit
            } else {
                ControllerEffect::None
            }
        }
        Some(KeyAction::Quit) => {
            state.clear_pending_quit_arm();
            ControllerEffect::Quit
        }
        Some(
            allowed @ (KeyAction::OpenCommandPanel
            | KeyAction::OpenCommandDetails
            | KeyAction::TogglePlan
            | KeyAction::ScrollUp
            | KeyAction::ScrollDown
            | KeyAction::ReviewPreviousUserInput
            | KeyAction::JumpToLatestResponse),
        ) => {
            state.clear_pending_quit_arm();
            handle_key_action(allowed, state)
        }
        #[cfg(feature = "web")]
        Some(KeyAction::OpenSessionInBrowser) => {
            state.clear_pending_quit_arm();
            handle_key_action(KeyAction::OpenSessionInBrowser, state)
        }
        // `Esc` (`Interrupt`), `History*`, plain text, `Backspace`, `Delete`, and other
        // composer-mutating actions are safely swallowed while approval is pending.
        _ => {
            state.clear_pending_quit_arm();
            ControllerEffect::None
        }
    }
}

fn resolve_command_action(state: &TuiState, key: KeyEvent) -> Option<KeyAction> {
    let normalized = normalize_command_key(key);
    state.keymap().action_for(normalized.into()).or_else(|| {
        command_key_from_option_glyph(key)
            .and_then(|glyph_key| state.keymap().action_for(glyph_key.into()))
    })
}

pub(crate) fn handle_paste_event(text: &str, state: &mut TuiState) -> ControllerEffect {
    state.clear_text_selection();
    let effect = if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
        let command = picker.handle_paste(text);
        session_picker_command_effect(command, state)
    } else if state.insert_overlay_paste(text) {
        ControllerEffect::None
    } else if let Some(dock) = state.permission_dock_mut() {
        dock.insert_paste(text);
        ControllerEffect::None
    } else if state.history_search_paste(text) {
        ControllerEffect::None
    } else {
        state.unfocus_pending_dock();
        if can_auto_attach_pasted_media(state)
            && let Some(paths) = crate::tui::media_paste::parse_pasted_media_paths(text)
        {
            ControllerEffect::AttachPastedPaths {
                raw_text: text.to_owned(),
                paths,
                draft_generation: state.input_draft_generation(),
            }
        } else {
            state.insert_input_paste(text);
            ControllerEffect::None
        }
    };
    state.note_timeline_review_activity();
    effect
}

pub(super) fn can_auto_attach_pasted_media(state: &TuiState) -> bool {
    state.overlay().is_none()
        && state.permission_dock().is_none()
        && !state.history_search_active()
        && !state.is_pending_dock_focused()
        && !state.is_editing_pending()
        && !state.is_shell_mode()
        && !state.is_commenting()
        && !state.plain_input_text().is_some_and(|draft| {
            matches!(
                match_slash_input(draft),
                SlashCommandMatch::Known(spec, _) if spec.command == PaletteCommand::Attach
            )
        })
}

pub(super) fn pending_edit_commit_to_effect(commit: PendingEditCommit) -> ControllerEffect {
    match commit {
        PendingEditCommit::Update { id, text, resume } => {
            ControllerEffect::UpdatePendingInput { id, text, resume }
        }
        PendingEditCommit::Remove { id, resume } => ControllerEffect::RemovePendingInput {
            id,
            resume: resume.then_some(true),
        },
    }
}

pub(super) fn commit_pending_edit_effect(state: &mut TuiState) -> ControllerEffect {
    state
        .finish_pending_edit(None)
        .map_or(ControllerEffect::None, pending_edit_commit_to_effect)
}

fn cancel_pending_edit_effect(state: &mut TuiState) -> ControllerEffect {
    match state.cancel_pending_edit() {
        Some(false) => ControllerEffect::SetPendingPaused(false),
        _ => ControllerEffect::None,
    }
}

fn pending_dock_key(key: KeyEvent, state: &mut TuiState) -> ControllerEffect {
    if resolve_command_action(state, key) == Some(KeyAction::FocusPendingDock) {
        state.unfocus_pending_dock();
        return ControllerEffect::None;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Esc, KeyModifiers::NONE) => {
            state.unfocus_pending_dock();
            ControllerEffect::None
        }
        (KeyCode::Char('c' | 'C'), KeyModifiers::CONTROL) if state.is_running_user_shell() => {
            ControllerEffect::CancelUserShell
        }
        (KeyCode::Char('c' | 'C'), KeyModifiers::CONTROL) => {
            state.unfocus_pending_dock();
            ControllerEffect::None
        }
        (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('p' | 'P'), KeyModifiers::CONTROL) => {
            state.move_pending_dock_selection(-1);
            ControllerEffect::None
        }
        (KeyCode::Down, KeyModifiers::NONE) | (KeyCode::Char('n' | 'N'), KeyModifiers::CONTROL) => {
            state.move_pending_dock_selection(1);
            ControllerEffect::None
        }
        (code @ (KeyCode::Enter | KeyCode::Char('e' | 'E' | 'v' | 'V')), KeyModifiers::NONE) => {
            match (code, state.selected_pending_dock_item()) {
                (
                    KeyCode::Enter | KeyCode::Char('v' | 'V'),
                    Some(PendingDockItemId::UserShell(id)),
                ) => {
                    state.unfocus_pending_dock();
                    crate::tui::command_details::inspect_user_shell(state, id)
                }
                (
                    KeyCode::Enter | KeyCode::Char('e' | 'E'),
                    Some(PendingDockItemId::PendingMessage(id)),
                ) => {
                    if state.begin_pending_edit(id) == Some(true) {
                        ControllerEffect::SetPendingPaused(true)
                    } else {
                        ControllerEffect::None
                    }
                }
                _ => ControllerEffect::None,
            }
        }
        (KeyCode::Backspace | KeyCode::Delete | KeyCode::Char('x' | 'X'), KeyModifiers::NONE) => {
            match state.selected_pending_dock_item() {
                Some(PendingDockItemId::UserShell(id)) => {
                    state.unstage_user_shell(id);
                    ControllerEffect::None
                }
                Some(PendingDockItemId::PendingMessage(id)) => {
                    state.remove_pending_item_preview(id);
                    ControllerEffect::RemovePendingInput { id, resume: None }
                }
                None => ControllerEffect::None,
            }
        }
        (KeyCode::Char('s' | 'S'), KeyModifiers::NONE)
            if state.queue_preview().paused
                && !state.queue_preview().is_empty()
                && !state.is_distilling_handoff() =>
        {
            state.unfocus_pending_dock();
            state.follow_latest_if_detached();
            ControllerEffect::FlushPendingInputs
        }
        _ => match resolve_command_action(state, key) {
            Some(
                allowed @ (KeyAction::Quit
                | KeyAction::ScrollUp
                | KeyAction::ScrollDown
                | KeyAction::OpenCommandPanel
                | KeyAction::OpenCommandDetails),
            ) => handle_key_action(allowed, state),
            _ => ControllerEffect::None,
        },
    }
}

pub(in crate::tui) fn project_local_effect(effect: &ControllerEffect, state: &mut TuiState) {
    match effect {
        ControllerEffect::Submit(submission) => {
            state.on_tip_user_submit();
            state.follow_latest_if_detached();
            if !state.is_active_run() && !state.queue_preview().paused {
                state.push_local_user_echo(crate::tui::handoff_launch::display_user_message_text(
                    submission.text.clone(),
                ));
                state.project_local_run_start();
            }
        }
        ControllerEffect::FlushPendingInputs => {
            state.on_tip_user_submit();
        }
        ControllerEffect::Interrupt if state.can_interrupt_run() => {
            state.follow_latest();
            state.begin_stop_feedback();
        }
        _ => {}
    }
}

pub(crate) fn apply_clipboard_image_completion(
    result: Result<Vec<DraftImage>, String>,
    state: &mut TuiState,
) {
    let result = result.and_then(|images| {
        for (index, image) in images.into_iter().enumerate() {
            if index > 0 && state.input_image_count() < merry::events::MAX_USER_IMAGES {
                state.insert_input_paste(" ");
            }
            state
                .insert_input_image(image)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    });
    if let Err(error) = result {
        state.push_timeline_item(crate::tui::state::TimelineItem::Diagnostic {
            title: "clipboard_image".to_owned(),
            body: error,
        });
    }
}
