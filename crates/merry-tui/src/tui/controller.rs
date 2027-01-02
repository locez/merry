//! TUI event-loop and background-task ownership; input translation and effects are separate.

use super::{
    controller_provider::{
        ModelDiscoveryController, ProviderController, ProviderDispatchTarget, model_cards,
    },
    provider_overlay::ProviderOverlayAction,
};
#[cfg(feature = "web")]
use crate::web::RuntimeWebService;
use crate::{
    cli_error::{CliError, unexpected},
    program_resume::ProgramResumeReport,
    program_status::{ProgramStatusKind, ProgramStatusReport, format_permission_blocked_message},
    provider_management::ProviderManagementService,
    tui::{
        controller::effects::{ControllerServices, dispatch_effect},
        input_history_store::InputHistoryStore,
        preferences::TuiPreferencesStore,
        projector::TuiProjector,
        render::{self, cockpit_rects},
        runtime::TuiRuntimeSession,
        state::{TuiState, TurnOutcome},
        terminal::{TerminalEvent, TerminalSession},
    },
};
pub(in crate::tui) use completions::{ControllerCompletion, apply_controller_completion};
pub(crate) use effect_types::{ControllerEffect, ControllerExit};
pub(super) use effects::apply_preferences_and_sync_model;
#[cfg(test)]
pub(in crate::tui) use effects::apply_resolve_permission_effect;
#[cfg(test)]
pub(super) use effects::{apply_provider_tier_effect, persist_submitted_input_history};
#[cfg(test)]
use effects::{
    drain_background_tasks, spawn_attach_file, spawn_attach_pasted_paths,
    spawn_background_task_read,
};
pub(super) use input::project_local_effect;
pub(crate) use input::{
    apply_clipboard_image_completion, handle_key_action, handle_key_event, handle_paste_event,
};
use merry::coding::AgentRunMessage;
pub(crate) use pointer::handle_mouse_input;
use ratatui::layout::Size;
pub(crate) use scroll::{
    handle_mouse_scroll_down, handle_mouse_scroll_down_by, handle_mouse_scroll_up,
    handle_mouse_scroll_up_by,
};
use std::time::Duration;
use tokio::{sync::mpsc, task::JoinSet, time};

mod coalesce;
mod completions;
mod effect_types;
mod effects;
mod input;
mod overlay_input;
mod pointer;
mod pointer_overlay;
mod scroll;
mod session_picker;
pub(in crate::tui) mod subagent_effects;
pub(in crate::tui) use effects::InputHistoryController;
pub(in crate::tui) mod user_shell;

use crate::tui::session_picker::{SessionPickerAsyncEvent, spawn_preview_load};
use coalesce::{CoalescedTerminalEvent, coalesce_terminal_events};
use session_picker::apply_overlay_picker_event;

const TUI_REFRESH_INTERVAL: Duration = crate::tui::motion::ACTIVE_MOTION_INTERVAL;
/// Virtual terminal motion cadence (~20 fps) to reduce byte churn over remote/embedded VT pipes.
const VIRTUAL_REFRESH_INTERVAL: Duration = Duration::from_millis(50);
const MAX_DRAINED_TERMINAL_EVENTS: usize = 64;

fn needs_pre_dispatch_render(effect: &ControllerEffect) -> bool {
    matches!(
        effect,
        ControllerEffect::Submit(_)
            | ControllerEffect::Interrupt
            | ControllerEffect::RunUserShell(_)
            | ControllerEffect::CancelUserShell
            | ControllerEffect::LoadCommandOutput(_)
            | ControllerEffect::PasteImage
            | ControllerEffect::Provider(
                ProviderOverlayAction::OpenModelPicker { .. }
                    | ProviderOverlayAction::RefreshModels(_)
                    | ProviderOverlayAction::RefreshFormModels
                    | ProviderOverlayAction::DiscoverFormModels { .. }
            )
    )
}

pub(super) enum ModelDiscoveryKind {
    Catalog {
        alias: String,
        result: Result<
            Vec<super::provider_overlay::ModelListItem>,
            super::provider_overlay::ModelDiscoveryFailure,
        >,
    },
    ConnectionTest(String),
}

pub(super) struct ModelDiscoveryCompletion {
    pub(super) generation: u64,
    pub(super) kind: ModelDiscoveryKind,
}

pub(crate) fn derive_tui_program_status(state: &TuiState) -> ProgramStatusReport {
    if let Some(dock) = state.permission_dock() {
        return ProgramStatusReport::blocked(
            ProgramStatusKind::Permission,
            &format_permission_blocked_message(&dock.view().command),
        );
    }
    if state.is_active_run() || state.is_distilling_handoff() {
        return ProgramStatusReport::working();
    }
    if state.plan().is_awaiting_approval() {
        return ProgramStatusReport::blocked(
            ProgramStatusKind::Permission,
            "Plan ready for review",
        );
    }
    match state.unseen_turn_outcome() {
        Some(TurnOutcome::AuthBlocked(message)) => {
            ProgramStatusReport::blocked(ProgramStatusKind::Auth, message)
        }
        Some(TurnOutcome::Failed(message)) => ProgramStatusReport::error(message),
        Some(TurnOutcome::Completed) => ProgramStatusReport::done(),
        Some(TurnOutcome::Cancelled) | None => ProgramStatusReport::idle(),
    }
}

fn derive_tui_program_resume(session: &TuiRuntimeSession) -> ProgramResumeReport {
    if session.resumed || session.is_metadata_written() {
        ProgramResumeReport::for_tui_session(
            session.flag_overrides(),
            &session.metadata.session_id,
            session.workspace_root(),
        )
    } else {
        ProgramResumeReport::for_tui_new(session.flag_overrides(), session.workspace_root())
    }
}

fn sync_tui_status(terminal: &mut TerminalSession, session: &TuiRuntimeSession, state: &TuiState) {
    terminal.report_program_resume(derive_tui_program_resume(session));
    terminal.report_program_status(derive_tui_program_status(state));
}

pub(crate) struct ControllerHost<'a> {
    pub(crate) preferences_store: &'a TuiPreferencesStore,
    pub(crate) input_history_store: &'a InputHistoryStore,
    pub(crate) provider_management: Option<&'a mut ProviderManagementService>,
    pub(crate) allow_cross_workspace_resume: bool,
    pub(crate) update_notice: Option<&'a mut tokio::sync::watch::Receiver<Option<String>>>,
    pub(crate) model_cards_sync: Option<&'a merry_app::model_cards::ModelCardsSyncService>,
}

pub(crate) async fn run_controller(
    terminal: &mut TerminalSession,
    mut session: TuiRuntimeSession,
    mut state: TuiState,
    host: ControllerHost<'_>,
) -> Result<ControllerExit, CliError> {
    let ControllerHost {
        preferences_store,
        input_history_store,
        mut provider_management,
        allow_cross_workspace_resume,
        mut update_notice,
        model_cards_sync,
    } = host;
    let mut projector = TuiProjector::default();
    let mut background_tasks = JoinSet::new();
    let (model_discovery_tx, mut model_discovery_rx) = mpsc::channel(4);
    let mut model_discovery = ModelDiscoveryController::new(model_discovery_tx);
    let (completion_tx, mut completion_rx) = mpsc::channel::<ControllerCompletion>(16);
    let (session_picker_tx, mut session_picker_rx) = mpsc::channel(16);
    let mut model_cards_epoch = session.model_cards().subscribe();
    let mut model_cards_epoch_open = true;
    let mut session_picker_search_generation = 0_u64;
    let mut subagent_activity_open = true;
    let mut permission_requests_open = true;
    let mut input_history_warning_shown = false;
    #[cfg(feature = "web")]
    let mut web_service = RuntimeWebService::new(session.handle(), session.trajectory_handle());
    let mut siwc_flow = super::controller_provider::chatgpt_siwc::ChatGptSiwcFlow::new();
    let mut bg_poll_ticks: u8 = 0;
    let mut stream_dirty = false;
    let mut handoff_cancel: Option<tokio_util::sync::CancellationToken> = None;
    let mut active_user_shell: Option<user_shell::ActiveUserShell> = None;
    let mut subagent_live_stream: Option<(
        String,
        tokio::sync::broadcast::Receiver<merry::events::RuntimeEvent>,
    )> = None;
    let run_result: Result<ControllerExit, CliError> = async {
        state.update_subagent_activity(&session.subagent_activity.borrow().clone());
        state.sync_background_processes(session.handle().background_processes());
        state.sync_active_permission_posture(
            session.active_sandbox_mode(),
            session.active_permission_mode(),
        );
        state.sync_active_permission_grants(session.active_permission_grants());
        state.sync_saved_workspace_permissions(session.saved_workspace_permissions().clone());
        state.set_workspace_read_only_sandbox(session.is_workspace_read_only_sandbox());
        state.set_current_provider_is_managed_chatgpt(session.is_active_provider_managed_chatgpt());
        state.set_active_model_card(session.active_model_card().await);
        if let Some(rx) = update_notice.as_deref_mut() {
            state.set_available_update(rx.borrow_and_update().clone());
        }
        state.warm_completion_paths_in_background(&mut background_tasks);
        let mut refresh_interval = refresh_interval_for(terminal.is_virtual());
        refresh_interval.tick().await;
        render_once(terminal, &mut state)?;
        sync_tui_status(terminal, &session, &state);

        let mut exit_reason = ControllerExit::TerminalClosed;
        loop {
            tokio::select! {
                Some(result) = background_tasks.join_next(), if !background_tasks.is_empty() => {
                    result.map_err(unexpected)?;
                }
                _ = refresh_interval.tick(), if needs_refresh_with_stream(&state, stream_dirty) => {
                    bg_poll_ticks = bg_poll_ticks.wrapping_add(1);
                    let is_virtual = terminal.is_virtual();
                    let bg_poll_period = if is_virtual { 20 } else { 30 };
                    let mut state_changed = false;
                    if bg_poll_ticks.is_multiple_of(bg_poll_period) {
                        if state.has_running_background_processes()
                            || state.inspected_background_process_id().is_some()
                        {
                            if state
                                .sync_background_processes(session.handle().background_processes())
                            {
                                state_changed = true;
                            }
                            if let Some(process_id) = state.inspected_background_process_id() {
                                effects::spawn_background_task_read(
                                    session.handle(),
                                    &mut state,
                                    process_id,
                                    false,
                                    &completion_tx,
                                    &mut background_tasks,
                                );
                            }
                        }
                        if !state.subagents().is_empty()
                            && let Some(views) = session.handle().subagent_tree_snapshot().await
                        {
                            state.apply_subagent_status_views(&views);
                            state_changed = true;
                        }
                    }
                    if let Some(next) = session.prune_cancelled_permission_reviews() {
                        match next {
                            Some(view) => state.open_permission_review_view(view),
                            None => state.dismiss_permission_review(),
                        }
                        sync_tui_status(terminal, &session, &state);
                        state_changed = true;
                    }
                    let had_feedback = state.clipboard_feedback().is_some();
                    refresh_interactions(&mut state, terminal.size().map_err(unexpected)?);
                    if had_feedback && state.clipboard_feedback().is_none() {
                        state_changed = true;
                    }
                    if state.on_tip_active_tick(std::time::Instant::now()) {
                        state_changed = true;
                    }
                    // Redraw at motion cadence when animations/autoscroll are active,
                    // flush dirty stream deltas at ~15-20Hz even with animations off,
                    // and redraw static clocks ~4Hz or on state change.
                    if should_redraw_on_tick(&state, stream_dirty, bg_poll_ticks, state_changed, is_virtual) {
                        stream_dirty = false;
                        render_once(terminal, &mut state)?;
                    }
                }
                event = terminal.next_event() => {
                    let Some(first_event) = event.map_err(unexpected)? else {
                        break;
                    };
                    let mut raw_batch = vec![first_event];
                    let extra = terminal
                        .drain_queued_events(MAX_DRAINED_TERMINAL_EVENTS.saturating_sub(1))
                        .map_err(unexpected)?;
                    raw_batch.extend(extra);
                    let had_user_activity = raw_batch.iter().any(is_user_activity_event);

                    let coalesced = coalesce_terminal_events(raw_batch, state.mouse_scroll_lines());
                    let mut pending_exit: Option<ControllerExit> = None;
                    let hover_before = active_hovered_link(&state);
                    let only_mouse_moves = !coalesced.is_empty()
                        && coalesced.iter().all(|item| {
                            matches!(
                                item,
                                CoalescedTerminalEvent::Event(TerminalEvent::Mouse(
                                    crate::tui::text_interaction::MouseInput::Move(_)
                                ))
                            )
                        });
                    for item in coalesced {
                        let effect = match item {
                            CoalescedTerminalEvent::Event(TerminalEvent::Key(key)) => {
                                Some(handle_key_event(key, &mut state))
                            }
                            CoalescedTerminalEvent::Event(TerminalEvent::Mouse(mouse)) => {
                                let size = terminal.size().map_err(unexpected)?;
                                Some(handle_mouse_input(mouse, size, &mut state))
                            }
                            CoalescedTerminalEvent::MouseScroll { position, up, lines } => {
                                let size = terminal.size().map_err(unexpected)?;
                                let effect = if up {
                                    handle_mouse_scroll_up_by(position, size, lines, &mut state)
                                } else {
                                    handle_mouse_scroll_down_by(position, size, lines, &mut state)
                                };
                                (effect != ControllerEffect::None).then_some(effect)
                            }
                            CoalescedTerminalEvent::Event(TerminalEvent::MouseScrollUp(position)) => {
                                let size = terminal.size().map_err(unexpected)?;
                                let effect = handle_mouse_scroll_up(position, size, &mut state);
                                (effect != ControllerEffect::None).then_some(effect)
                            }
                            CoalescedTerminalEvent::Event(TerminalEvent::MouseScrollDown(position)) => {
                                let size = terminal.size().map_err(unexpected)?;
                                let effect = handle_mouse_scroll_down(position, size, &mut state);
                                (effect != ControllerEffect::None).then_some(effect)
                            }
                            CoalescedTerminalEvent::Event(TerminalEvent::Paste(text)) => {
                                let effect = handle_paste_event(&text, &mut state);
                                (effect != ControllerEffect::None).then_some(effect)
                            }
                            CoalescedTerminalEvent::Event(TerminalEvent::Resize) => {
                                state.clear_all_text_selections();
                                state.clear_all_hovered_links();
                                None
                            }
                        };
                        if let Some(effect) = effect
                            && effect != ControllerEffect::None
                        {
                            if matches!(
                                effect,
                                ControllerEffect::Submit(_) | ControllerEffect::FlushPendingInputs
                            ) {
                                // Drain any already-ready runtime stream messages first so a
                                // just-emitted `WaitingForInput` + staged handoff beats a
                                // racing submit event.
                                loop {
                                    let ready = tokio::select! {
                                        biased;
                                        message = session.stream.next_message() => Some(message),
                                        () = std::future::ready(()) => None,
                                    };
                                    let Some(message) = ready else {
                                        break;
                                    };
                                    let Some(message) = message.map_err(unexpected)? else {
                                        pending_exit = Some(ControllerExit::TerminalClosed);
                                        break;
                                    };
                                    if let Some(exit) = apply_agent_run_message(
                                        message,
                                        &mut session,
                                        &mut state,
                                        &mut projector,
                                        terminal,
                                        &mut stream_dirty,
                                    )
                                    .await?
                                    {
                                        pending_exit = Some(exit);
                                        break;
                                    }
                                }
                                if pending_exit.is_some() {
                                    break;
                                }
                                if !state.is_active_run()
                                    && let Some(launch) = session.take_pending_session_handoff()
                                {
                                    effects::close_session(&mut session, &state).await?;
                                    pending_exit = Some(ControllerExit::Handoff(launch));
                                    break;
                                }
                            }
                            project_local_effect(&effect, &mut state);
                            if needs_pre_dispatch_render(&effect) {
                                terminal.report_program_status(derive_tui_program_status(&state));
                                render_once(terminal, &mut state)?;
                            }
                            let providers = ProviderController {
                                management: provider_management.as_deref_mut(),
                                discovery: &mut model_discovery,
                                #[cfg(feature = "chatgpt-siwc")]
                                siwc_flow: &mut siwc_flow,
                            };
                            let input_history = InputHistoryController {
                                store: input_history_store,
                                warning_shown: &mut input_history_warning_shown,
                            };
                            let services = ControllerServices {
                                preferences_store,
                                input_history,
                                providers,
                                completion_tx: &completion_tx,
                                model_cards_sync,
                                session_picker_tx: &session_picker_tx,
                                session_picker_search_generation: &mut session_picker_search_generation,
                                allow_cross_workspace_resume,
                                terminal,
                                #[cfg(feature = "web")]
                                web_service: &mut web_service,
                                background_tasks: &mut background_tasks,
                                handoff_cancel: &mut handoff_cancel,
                                active_user_shell: &mut active_user_shell,
                                subagent_live_stream: &mut subagent_live_stream,
                            };
                            let resolves_permission =
                                matches!(effect, ControllerEffect::ResolvePermission { .. });
                            if let Some(exit) =
                                dispatch_effect(effect, &mut session, &mut state, services).await?
                            {
                                pending_exit = Some(exit);
                                break;
                            }
                            if resolves_permission {
                                // Stop consuming this drained batch so a rapid double-Enter or
                                // double-click on `[ Confirm ]` cannot submit 2/2 or a revealed
                                // Composer draft before the updated frame renders.
                                break;
                            }
                        }
                    }
                    if had_user_activity {
                        state.note_timeline_review_activity();
                        state.acknowledge_turn_outcome();
                    }
                    model_cards::enrich_open_reasoning_picker(&session, &mut state, false).await;
                    state.poll_completion_refresh(&mut background_tasks);
                    if state.inspected_subagent_id().is_none() {
                        subagent_live_stream = None;
                    }
                    if let Some(exit) = pending_exit {
                        exit_reason = exit;
                        break;
                    }
                    sync_tui_status(terminal, &session, &state);
                    if !only_mouse_moves || active_hovered_link(&state) != hover_before {
                        stream_dirty = false;
                        render_once(terminal, &mut state)?;
                    }
                }
                subagent_event = recv_subagent_live_event(&mut subagent_live_stream), if subagent_live_stream.is_some() => {
                    match subagent_event {
                        Some((agent_id, event)) => {
                            let stream_progress = is_stream_progress_event(&event);
                            state.apply_subagent_live_event(&agent_id, event);
                            if settle_stream_event(&mut stream_dirty, stream_progress, needs_refresh(&state)) {
                                render_once(terminal, &mut state)?;
                            }
                        }
                        None => {
                            subagent_live_stream = None;
                            if stream_dirty {
                                stream_dirty = false;
                                render_once(terminal, &mut state)?;
                            }
                        }
                    }
                }
                message = session.stream.next_message() => {
                    let Some(message) = message.map_err(unexpected)? else {
                        break;
                    };
                    if let Some(exit) = apply_agent_run_message(
                        message,
                        &mut session,
                        &mut state,
                        &mut projector,
                        terminal,
                        &mut stream_dirty,
                    )
                    .await?
                    {
                        exit_reason = exit;
                        break;
                    }
                }
                changed = model_cards_epoch.changed(), if model_cards_epoch_open => {
                    if changed.is_ok() {
                        let _ = model_cards_epoch.borrow_and_update();
                        model_cards::apply_model_cards_epoch_change(
                            &mut session,
                            &mut state,
                            provider_management.as_deref(),
                        )
                        .await;
                        render_once(terminal, &mut state)?;
                    } else {
                        model_cards_epoch_open = false;
                    }
                }
                update_event = recv_update_notice(update_notice.as_deref_mut()), if update_notice.is_some() => {
                    match update_event {
                        Some(version) => {
                            state.set_available_update(version);
                            render_once(terminal, &mut state)?;
                        }
                        None => {
                            update_notice = None;
                        }
                    }
                }
                activity = session.subagent_activity.changed(), if subagent_activity_open => {
                    match activity {
                        Ok(()) => {
                            let snapshots = session.subagent_activity.borrow().clone();
                            state.update_subagent_activity(&snapshots);
                            render_once(terminal, &mut state)?;
                        }
                        Err(_) => {
                            subagent_activity_open = false;
                        }
                    }
                }
                request = session.permission_requests.recv(), if permission_requests_open => {
                    let Some(request) = request else {
                        permission_requests_open = false;
                        continue;
                    };
                    if let Some(view) = session.enqueue_permission_review(request) {
                        state.open_permission_review_view(view);
                    }
                    sync_tui_status(terminal, &session, &state);
                    render_once(terminal, &mut state)?;
                }
                completion = model_discovery_rx.recv() => {
                    let Some(completion) = completion else {
                        continue;
                    };
                    if completion.generation == model_discovery.generation() {
                        match completion.kind {
                            ModelDiscoveryKind::Catalog { alias, mut result } => {
                                if let Ok(items) = result.as_mut() {
                                    super::controller_provider::model_cards::enrich_discovered_catalog_items(
                                        items,
                                        &alias,
                                        provider_management.as_deref(),
                                        &session,
                                    )
                                    .await;
                                }
                                state.update_model_picker(&alias, result);
                            }
                            ModelDiscoveryKind::ConnectionTest(notice) => {
                                state.set_provider_form_notice(Some(notice));
                            }
                        }
                        render_once(terminal, &mut state)?;
                    }
                }
                Some(completion) = completion_rx.recv() => {
                    let is_shell_stream =
                        matches!(completion, ControllerCompletion::UserShellOutput { .. });
                    if let ControllerCompletion::UserShellFinished { id, .. } = &completion {
                        user_shell::ActiveUserShell::join_if_matching(&mut active_user_shell, *id)
                            .await;
                    }
                    if apply_controller_completion(
                        completion,
                        &mut state,
                        &mut projector,
                        &mut handoff_cancel,
                    ) {
                        if is_shell_stream {
                            if settle_stream_event(&mut stream_dirty, true, needs_refresh(&state)) {
                                render_once(terminal, &mut state)?;
                            }
                        } else {
                            sync_tui_status(terminal, &session, &state);
                            render_once(terminal, &mut state)?;
                        }
                    }
                }
                Some(completion) = session_picker_rx.recv() => {
                    if let Some(next_preview_id) =
                        apply_overlay_picker_event(completion, &mut state, session_picker_search_generation)
                    {
                        spawn_preview_load(
                            &mut background_tasks,
                            session.session_store().clone(),
                            next_preview_id,
                            session_picker_tx.clone(),
                        );
                    }
                    render_once(terminal, &mut state)?;
                }
                Some(siwc_event) = siwc_flow.next_event(), if cfg!(feature = "chatgpt-siwc") => {
                    super::controller_provider::chatgpt_siwc::handle_siwc_event(
                        siwc_event,
                        &mut siwc_flow,
                        provider_management.as_deref_mut(),
                        ProviderDispatchTarget::Live(&mut session),
                        &mut state,
                        preferences_store,
                    )
                    .await?;
                    sync_tui_status(terminal, &session, &state);
                    render_once(terminal, &mut state)?;
                }
            }
        }

        Ok(exit_reason)
    }.await;

    session.stream.request_cancel();
    if let Some(cancel) = handoff_cancel.take() {
        cancel.cancel();
    }
    model_discovery.cancel();
    siwc_flow.shutdown().await;
    model_discovery_rx.close();
    completion_rx.close();
    drop(completion_rx);
    session_picker_rx.close();
    if let Some(shell) = active_user_shell.take() {
        shell.shutdown().await;
    }
    let session_result = session.stream.wait_until_closed().await.map_err(unexpected);
    session.discard_if_empty().await;
    let tasks_result = effects::drain_background_tasks(&mut background_tasks).await;
    #[cfg(feature = "web")]
    let web_result = web_service.shutdown().await.map_err(unexpected);
    #[cfg(not(feature = "web"))]
    let web_result = Ok(());
    let mut cleanup_result = Ok(());
    for result in [session_result, tasks_result, web_result] {
        if let Err(error) = result {
            tracing::warn!(error = ?error, "TUI shutdown failed");
            if cleanup_result.is_ok() {
                cleanup_result = Err(error);
            }
        }
    }
    match (run_result, cleanup_result) {
        (Ok(exit), Ok(())) => Ok(exit),
        (Err(error), _) | (Ok(_), Err(error)) => Err(error),
    }
}

async fn apply_agent_run_message(
    message: AgentRunMessage,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    projector: &mut TuiProjector,
    terminal: &mut TerminalSession,
    stream_dirty: &mut bool,
) -> Result<Option<ControllerExit>, CliError> {
    match message {
        AgentRunMessage::Event(event) => {
            let was_active = state.is_active_run();
            let stream_progress = is_stream_progress_event(&event);
            let tool_finished =
                matches!(event, merry::events::RuntimeEvent::ToolCallFinished { .. });
            let subagent_lifecycle = matches!(
                event,
                merry::events::RuntimeEvent::SubagentSpawned { .. }
                    | merry::events::RuntimeEvent::SubagentCompleted { .. }
                    | merry::events::RuntimeEvent::SubagentFailed { .. }
                    | merry::events::RuntimeEvent::SubagentCancelled { .. }
            );
            projector.apply(event, state);
            if subagent_lifecycle
                && let Some(views) = session.handle().subagent_tree_snapshot().await
            {
                state.apply_subagent_status_views(&views);
            }
            if tool_finished {
                state.sync_background_processes(session.handle().background_processes());
                state.sync_active_permission_grants(session.active_permission_grants());
                if !session.is_metadata_written() {
                    session
                        .ensure_metadata_written(state.first_user_input_topic())
                        .await;
                    state.set_session_topic(session.metadata.topic.clone());
                }
            }
            if was_active && !state.is_active_run() {
                session
                    .sync_metadata_on_turn_settled(state.first_user_input_topic())
                    .await;
                state.set_session_topic(session.metadata.topic.clone());
            }
            if !state.is_active_run()
                && let Some(launch) = session.take_pending_session_handoff()
            {
                effects::close_session(session, state).await?;
                return Ok(Some(ControllerExit::Handoff(launch)));
            }
            sync_tui_status(terminal, session, state);
            if settle_stream_event(stream_dirty, stream_progress, state.is_active_run()) {
                render_once(terminal, state)?;
            }
            Ok(None)
        }
        AgentRunMessage::ToolInvocations { batch } => Err(unexpected(format!(
            "Rust TUI received {} host tool invocations, but its coding profile requires runtime-owned tools",
            batch.calls().len()
        ))),
        _ => Err(unexpected(
            "Rust TUI received an unsupported interactive run message",
        )),
    }
}

fn active_hovered_link(state: &TuiState) -> Option<crate::tui::links::HoveredLink> {
    match state.overlay() {
        Some(overlay) => overlay
            .child_timeline_state()
            .and_then(|child| child.hovered_link().cloned()),
        None => state.hovered_link().cloned(),
    }
}

fn render_once(terminal: &mut TerminalSession, state: &mut TuiState) -> Result<(), CliError> {
    render::prepare_viewport(state, terminal.size().map_err(unexpected)?);
    terminal
        .draw(|frame| render::render(frame, state))
        .map_err(unexpected)?;
    Ok(())
}

/// Updates `stream_dirty` for an incoming runtime event and returns `true`
/// when the caller should flush immediately with `render_once`.
fn settle_stream_event(
    stream_dirty: &mut bool,
    stream_progress: bool,
    keep_coalescing: bool,
) -> bool {
    if !stream_progress || !keep_coalescing {
        *stream_dirty = false;
        true
    } else {
        *stream_dirty = true;
        false
    }
}

fn is_stream_progress_event(event: &merry::events::RuntimeEvent) -> bool {
    matches!(
        event,
        merry::events::RuntimeEvent::AssistantMessageDelta { .. }
            | merry::events::RuntimeEvent::ReasoningDelta { .. }
            | merry::events::RuntimeEvent::ToolCallOutputDelta { .. }
            | merry::events::RuntimeEvent::ModelOutputRateUpdated { .. }
    )
}

/// Static fullscreen document modals completely cover the parent timeline, so
/// background decorative animations can pause; `Overlay::SubagentInspect` owns
/// live child animations and is deliberately excluded.
fn is_opaque_static_fullscreen_modal(state: &TuiState) -> bool {
    matches!(
        state.overlay(),
        Some(
            crate::tui::overlay::Overlay::PlanView(_)
                | crate::tui::overlay::Overlay::HandoffPreview(_)
        )
    )
}

fn needs_high_fps_refresh(state: &TuiState) -> bool {
    let animated_work = state.animations_enabled()
        && !is_opaque_static_fullscreen_modal(state)
        && (state.is_active_run()
            || state.is_distilling_handoff()
            || state.has_active_subagents()
            || state.is_running_user_shell());
    animated_work
        || state.has_active_timeline_scroll_animation()
        || state.text_selection_is_autoscrolling()
}

fn needs_refresh(state: &TuiState) -> bool {
    state.is_active_run()
        || state.is_distilling_handoff()
        || state.has_active_subagents()
        || state.is_running_user_shell()
        || state.permission_dock().is_some()
        || state.has_running_background_processes()
        || state.inspected_background_process_id().is_some()
        || state.has_active_timeline_scroll_animation()
        || state.clipboard_feedback().is_some()
        || state.text_selection_is_autoscrolling()
}

fn needs_refresh_with_stream(state: &TuiState, stream_dirty: bool) -> bool {
    stream_dirty || needs_refresh(state)
}

fn should_redraw_on_tick(
    state: &TuiState,
    stream_dirty: bool,
    bg_poll_ticks: u8,
    state_changed: bool,
    is_virtual: bool,
) -> bool {
    let high_fps = needs_high_fps_refresh(state);
    let stream_flush = stream_dirty && (is_virtual || bg_poll_ticks.is_multiple_of(2));
    let slow_tick = bg_poll_ticks.is_multiple_of(if is_virtual { 5 } else { 8 });
    high_fps || state_changed || stream_flush || slow_tick
}

async fn recv_update_notice(
    rx: Option<&mut tokio::sync::watch::Receiver<Option<String>>>,
) -> Option<Option<String>> {
    let rx = rx?;
    rx.changed().await.ok()?;
    Some(rx.borrow_and_update().clone())
}

async fn recv_subagent_live_event(
    stream: &mut Option<(
        String,
        tokio::sync::broadcast::Receiver<merry::events::RuntimeEvent>,
    )>,
) -> Option<(String, merry::events::RuntimeEvent)> {
    let (agent_id, receiver) = stream.as_mut()?;
    loop {
        match receiver.recv().await {
            Ok(event) => return Some((agent_id.clone(), event)),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
        }
    }
}

fn is_user_activity_event(event: &TerminalEvent) -> bool {
    matches!(
        event,
        TerminalEvent::Key(_)
            | TerminalEvent::Mouse(_)
            | TerminalEvent::MouseScrollUp(_)
            | TerminalEvent::MouseScrollDown(_)
            | TerminalEvent::Paste(_)
    )
}

fn refresh_interactions(state: &mut TuiState, size: Size) {
    state.expire_clipboard_feedback();
    if state.text_selection().is_some() {
        let rects = cockpit_rects(size, state);
        state.validate_text_selection_area(render::timeline_text_area(
            state,
            rects.timeline,
            rects.profile,
        ));
        state.autoscroll_text_selection();
    }
    state.expire_idle_timeline_review();
}

fn refresh_interval_for(is_virtual: bool) -> time::Interval {
    let period = if is_virtual {
        VIRTUAL_REFRESH_INTERVAL
    } else {
        TUI_REFRESH_INTERVAL
    };
    let mut interval = time::interval(period);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    interval
}

#[cfg(test)]
mod tests;
