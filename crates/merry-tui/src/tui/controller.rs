//! TUI event-loop and background-task ownership; input translation and effects are separate.

use super::controller_provider::model_cards;
pub(super) use super::controller_provider::provider_discovery_draft;
#[cfg(feature = "web")]
use crate::web::RuntimeWebService;
use crate::{
    cli_error::{CliError, unexpected},
    program_resume::ProgramResumeReport,
    program_status::{ProgramStatusKind, ProgramStatusReport, format_permission_blocked_message},
    provider_management::ProviderManagementService,
    tui::{
        controller::effects::{ControllerServices, InputHistoryController, dispatch_effect},
        input::{DraftImage, TuiSubmission},
        input_history_store::InputHistoryStore,
        layout::{BottomPaneHeights, cockpit_layout},
        preferences::{TuiPreferences, TuiPreferencesStore},
        projector::TuiProjector,
        provider_overlay::{ModelPickerTarget, ProviderFormValues},
        render,
        runtime::TuiRuntimeSession,
        state::{TuiState, TurnOutcome},
        terminal::{TerminalEvent, TerminalSession},
    },
};
pub(super) use effects::apply_preferences_and_sync_model;
#[cfg(test)]
use effects::drain_background_tasks;
#[cfg(test)]
pub(super) use effects::{apply_provider_tier_effect, persist_submitted_input_history};
pub(super) use input::project_local_effect;
pub(crate) use input::{
    apply_clipboard_image_completion, handle_key_action, handle_key_event, handle_paste_event,
};
use merry::coding::{InteractiveError, InteractiveRunMessage};
pub(crate) use pointer::handle_mouse_input;
use ratatui::layout::{Rect, Size};
pub(crate) use scroll::{
    handle_mouse_scroll_down, handle_mouse_scroll_down_by, handle_mouse_scroll_up,
    handle_mouse_scroll_up_by,
};
use std::time::Duration;
use tokio::{sync::mpsc, task::JoinSet, time};
use tokio_util::sync::CancellationToken;

mod coalesce;
mod effects;
mod input;
mod pointer;
mod scroll;
mod session_picker;

use crate::tui::session_picker::{SessionPickerAsyncEvent, spawn_preview_load};
use coalesce::{CoalescedTerminalEvent, coalesce_terminal_events};
use session_picker::apply_overlay_picker_event;

const TUI_REFRESH_INTERVAL: Duration = crate::tui::motion::ACTIVE_MOTION_INTERVAL;
const MAX_DRAINED_TERMINAL_EVENTS: usize = 64;

fn needs_pre_dispatch_render(effect: &ControllerEffect) -> bool {
    matches!(
        effect,
        ControllerEffect::Submit(_)
            | ControllerEffect::Interrupt
            | ControllerEffect::LoadCommandOutput(_)
            | ControllerEffect::PasteImage
            | ControllerEffect::OpenModelPicker(_)
            | ControllerEffect::OpenTargetedModelPicker { .. }
            | ControllerEffect::RefreshModels(_)
            | ControllerEffect::RefreshFormModels
            | ControllerEffect::DiscoverFormModels { .. }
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

struct ClipboardImageCompletion {
    result: Result<DraftImage, String>,
}

pub(super) struct OpenUrlCompletion {
    url: String,
    result: Result<(), String>,
}

impl OpenUrlCompletion {
    pub(super) fn new(url: String, result: Result<(), String>) -> Self {
        Self { url, result }
    }

    pub(super) fn apply(self, state: &mut TuiState) {
        let (message, failed) = crate::tui::links::open_url_feedback(&self.url, self.result);
        state.show_clipboard_feedback(message, failed);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControllerExit {
    Quit,
    TerminalClosed,
    NewSession,
    SwitchSession(merry_app::session_list::TuiSessionMetadata),
}

pub(super) struct CompactionCompletion {
    result: Result<Option<merry::CompactionOutcome>, InteractiveError>,
}

impl CompactionCompletion {
    pub(super) fn new(result: Result<Option<merry::CompactionOutcome>, InteractiveError>) -> Self {
        Self { result }
    }

    pub(super) fn apply(self, state: &mut TuiState) {
        match self.result {
            Ok(Some(_)) => {}
            Ok(None) => {
                state.follow_latest();
                state.push_timeline_item(crate::tui::state::TimelineItem::LocalCommand {
                    title: "Nothing to compact".to_owned(),
                    body: "Conversation history is already within the retained tail.".to_owned(),
                });
            }
            Err(InteractiveError::CompactRequiresIdle) => {
                state.follow_latest();
                state.push_timeline_item(crate::tui::state::TimelineItem::LocalCommand {
                    title: "Compaction unavailable".to_owned(),
                    body: "Stop the active run before compacting context.".to_owned(),
                });
            }
            Err(_) => {
                // Runtime compaction failures and cancellations emit RunFailed /
                // RunCancelled events that TuiProjector already renders.
            }
        }
    }
}

pub(super) struct CommandOutputCompletion {
    call_id: merry::events::ToolCallId,
    generation: u64,
    result: Result<super::command_details::CapturedOutput, String>,
}

impl CommandOutputCompletion {
    pub(super) fn new(
        call_id: merry::events::ToolCallId,
        generation: u64,
        result: Result<super::command_details::CapturedOutput, String>,
    ) -> Self {
        Self {
            call_id,
            generation,
            result,
        }
    }

    pub(super) fn apply(self, state: &mut TuiState) {
        if self.generation == state.command_details_generation() {
            super::command_details::apply_output(state, &self.call_id, self.result);
        }
    }
}

pub(super) struct ArchiveSegmentCompletion {
    segment: u32,
    result: Result<Vec<merry::events::SessionTranscriptItem>, String>,
}

impl ArchiveSegmentCompletion {
    pub(super) fn new(
        segment: u32,
        result: Result<Vec<merry::events::SessionTranscriptItem>, String>,
    ) -> Self {
        Self { segment, result }
    }

    pub(super) fn apply(self, state: &mut TuiState, projector: &mut TuiProjector) {
        match self.result {
            Ok(transcript_items) => {
                let items =
                    TuiProjector::project_archived_transcript_items(transcript_items, state);
                let shift = state.prepend_archived_segment_items(self.segment, items);
                projector.shift_timeline_indices(shift);
            }
            Err(error) => {
                tracing::warn!(
                    segment = self.segment,
                    error = %error,
                    "failed to load archived session segment for TUI timeline"
                );
                state.fail_archive_segment_load(self.segment);
            }
        }
    }
}

pub(super) struct ProviderController<'a> {
    pub(super) management: Option<&'a mut ProviderManagementService>,
    pub(super) discovery_tx: &'a mpsc::Sender<ModelDiscoveryCompletion>,
    pub(super) discovery_generation: &'a mut u64,
    pub(super) discovery_token: &'a mut Option<CancellationToken>,
    #[cfg(feature = "chatgpt-siwc")]
    pub(super) siwc_flow: &'a mut super::controller_provider::chatgpt_siwc::ChatGptSiwcFlow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControllerEffect {
    None,
    Submit(TuiSubmission),
    SetPendingPaused(bool),
    UpdatePendingInput {
        id: u64,
        text: String,
        resume: bool,
    },
    RemovePendingInput {
        id: u64,
        resume: Option<bool>,
    },
    FlushPendingInputs,
    PasteImage,
    LoadCommandOutput(merry::events::ToolCallId),
    LoadArchiveSegment(u32),
    CopyText(String),
    CopyTextTooLarge,
    OpenUrl(String),
    Interrupt,
    PersistPreferences(TuiPreferences),
    ApplyRuntimePreferences(TuiPreferences),
    ApplyProviderTier {
        alias: String,
        tier: Option<String>,
        spec: merry::providers::ProviderTierSpec,
    },
    #[cfg(feature = "web")]
    OpenSessionInBrowser,
    OpenProviderManager,
    OpenModelPicker(String),
    OpenTargetedModelPicker {
        alias: String,
        target: ModelPickerTarget,
    },
    DiscoverFormModels {
        original_alias: Option<String>,
        values: ProviderFormValues,
    },
    TestProviderConnection {
        original_alias: Option<String>,
        values: ProviderFormValues,
    },
    TestSavedProvider(String),
    UpdateChatGptSetting {
        alias: String,
        change: crate::config::ChatGptPlanSettingPatch,
    },
    #[cfg(feature = "chatgpt-siwc")]
    StartChatGptLogin {
        alias: String,
        reauth: bool,
    },
    #[cfg(feature = "chatgpt-siwc")]
    SubmitChatGptCallbackUrl(String),
    #[cfg(feature = "chatgpt-siwc")]
    CancelChatGptLogin,
    #[cfg(feature = "chatgpt-siwc")]
    CopyChatGptAuthorizeUrl(String),
    #[cfg(feature = "chatgpt-siwc")]
    SignOutChatGpt(String),
    CopyProviderApiKey,
    SaveProvider(ProviderFormValues),
    UpdateProvider {
        original_alias: String,
        values: ProviderFormValues,
    },
    RefreshModels(String),
    RefreshModelCards,
    RefreshFormModels,
    DeleteProvider(String),
    SelectProvider {
        alias: String,
    },
    ApplyProviderModel {
        alias: String,
        model: String,
        target: ModelPickerTarget,
    },
    ApplyProviderReasoning {
        alias: String,
        model: String,
        reasoning_effort: Option<merry::providers::ReasoningEffort>,
        target: ModelPickerTarget,
    },
    ApplyRoleModel {
        alias: String,
        model: String,
        target: crate::tui::provider_selection::ModelBindingTarget,
    },
    SetPlanMode {
        enabled: bool,
        initial_prompt: Option<String>,
    },
    ApprovePlan {
        plan_id: merry::events::PlanId,
        note: Option<String>,
    },
    RequestPlanChanges {
        plan_id: merry::events::PlanId,
        feedback: String,
    },
    AbandonPlan(merry::events::PlanId),
    ResolvePermission {
        approval_id: String,
        action: crate::permission_prompt::PermissionOptionAction,
        note: Option<String>,
    },
    RefreshPermissions,
    TrustWorkspaceReadWrite,
    RevokeSessionGrant(merry::permissions::SessionGrantId),
    ClearSessionGrants,
    RevokeReviewGuidance(merry::permissions::ReviewGuidanceId),
    DeleteSavedWorkspacePermission(crate::tui::settings_permissions::SavedWorkspacePermissionItem),
    NewSession,
    ResumeSession,
    RenameSession(String),
    SessionPickerAction(crate::tui::session_picker::SessionPickerCommand),
    CompactContext {
        focus: Option<String>,
    },
    SaveSession,
    ShowTasks,
    RefreshSubagents,
    SendSubagentMessage {
        agent_id: String,
        message: String,
    },
    CancelSubagent(String),
    InspectBackgroundProcess(String),
    StopBackgroundProcess(String),
    Quit,
}

fn cockpit_rects(terminal_size: Size, state: &TuiState) -> super::layout::TimelineRects {
    let area = Rect::new(0, 0, terminal_size.width, terminal_size.height);
    let pane_heights = render::pane_heights_for_area(state, area);
    cockpit_layout(
        area,
        BottomPaneHeights {
            queue: pane_heights.queue,
            completion: pane_heights.completion,
            input: pane_heights.input,
            status: render::STATUS_HEIGHT,
        },
    )
}

pub(crate) fn derive_tui_program_status(state: &TuiState) -> ProgramStatusReport {
    if let Some(crate::tui::overlay::Overlay::PermissionReview(review)) = state.overlay() {
        return ProgramStatusReport::blocked(
            ProgramStatusKind::Permission,
            &format_permission_blocked_message(&review.view().command),
        );
    }
    if state.is_active_run() {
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
    let (clipboard_image_tx, mut clipboard_image_rx) = mpsc::channel(4);
    let (command_output_tx, mut command_output_rx) = mpsc::channel(4);
    let (archive_segment_tx, mut archive_segment_rx) = mpsc::channel(4);
    let (compaction_tx, mut compaction_rx) = mpsc::channel(2);
    let (open_url_tx, mut open_url_rx) = mpsc::channel(4);
    let (model_cards_refresh_tx, mut model_cards_refresh_rx) = mpsc::channel(4);
    let (session_picker_tx, mut session_picker_rx) = mpsc::channel(16);
    let mut model_cards_epoch = session.model_cards().subscribe();
    let mut model_cards_epoch_open = true;
    let mut model_discovery_generation = 0_u64;
    let mut model_discovery_token: Option<CancellationToken> = None;
    let mut session_picker_search_generation = 0_u64;
    let mut subagent_activity_open = true;
    let mut permission_requests_open = true;
    let mut input_history_warning_shown = false;
    #[cfg(feature = "web")]
    let mut web_service = RuntimeWebService::new(session.trajectory_handle());
    let mut siwc_flow = super::controller_provider::chatgpt_siwc::ChatGptSiwcFlow::new();
    let mut bg_poll_ticks: u8 = 0;
    let mut subagent_live_stream: Option<(
        String,
        tokio::sync::broadcast::Receiver<merry::events::RuntimeEvent>,
    )> = None;
    let run_result: Result<ControllerExit, CliError> = async {
        state.update_subagent_activity(&session.subagent_activity.borrow().clone());
        state.sync_background_processes(session.handle().background_processes());
        state.sync_active_permission_grants(session.active_permission_grants());
        state.sync_saved_workspace_permissions(session.saved_workspace_permissions().clone());
        state.set_workspace_read_only_sandbox(session.is_workspace_read_only_sandbox());
        state.set_current_provider_is_managed_chatgpt(session.is_active_provider_managed_chatgpt());
        state.set_active_model_card(session.active_model_card().await);
        if let Some(rx) = update_notice.as_deref_mut() {
            state.set_available_update(rx.borrow_and_update().clone());
        }
        state.warm_completion_paths_in_background(&mut background_tasks);
        let mut refresh_interval = new_refresh_interval();
        refresh_interval.tick().await;
        render_once(terminal, &mut state)?;
        sync_tui_status(terminal, &session, &state);

        let mut exit_reason = ControllerExit::TerminalClosed;
        loop {
            tokio::select! {
                Some(result) = background_tasks.join_next(), if !background_tasks.is_empty() => {
                    result.map_err(unexpected)?;
                }
                _ = refresh_interval.tick(), if needs_refresh(&state) => {
                    bg_poll_ticks = bg_poll_ticks.wrapping_add(1);
                    let high_fps = needs_high_fps_refresh(&state);
                    let mut state_changed = false;
                    if bg_poll_ticks.is_multiple_of(30)
                        && (state.has_running_background_processes()
                            || state.inspected_background_process_id().is_some())
                    {
                        state.sync_background_processes(session.handle().background_processes());
                        state_changed = true;
                        if let Some(process_id) = state.inspected_background_process_id()
                            && let Ok(id) = merry::process::BackgroundProcessId::new(process_id.clone())
                        {
                            match session.handle().read_background_process(&id) {
                                Ok(output) => state.update_background_task_output(output),
                                Err(err) => {
                                    state.update_background_task_error(&process_id, err.message())
                                }
                            }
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
                    // Only redraw at 30fps when true animations / autoscroll are active;
                    // static elapsed clocks and status timers redraw ~4Hz or on state change.
                    if high_fps || state_changed || bg_poll_ticks.is_multiple_of(8) {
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
                                state.clear_text_selection();
                                state.clear_all_hovered_links();
                                None
                            }
                        };
                        if let Some(effect) = effect
                            && effect != ControllerEffect::None
                        {
                            project_local_effect(&effect, &mut state);
                            if needs_pre_dispatch_render(&effect) {
                                terminal.report_program_status(derive_tui_program_status(&state));
                                render_once(terminal, &mut state)?;
                            }
                            let providers = ProviderController {
                                management: provider_management.as_deref_mut(),
                                discovery_tx: &model_discovery_tx,
                                discovery_generation: &mut model_discovery_generation,
                                discovery_token: &mut model_discovery_token,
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
                                clipboard_image_tx: &clipboard_image_tx,
                                command_output_tx: &command_output_tx,
                                archive_segment_tx: &archive_segment_tx,
                                compaction_tx: &compaction_tx,
                                open_url_tx: &open_url_tx,
                                model_cards_sync,
                                model_cards_refresh_tx: &model_cards_refresh_tx,
                                session_picker_tx: &session_picker_tx,
                                session_picker_search_generation: &mut session_picker_search_generation,
                                allow_cross_workspace_resume,
                                terminal,
                                #[cfg(feature = "web")]
                                web_service: &mut web_service,
                                background_tasks: &mut background_tasks,
                                subagent_live_stream: &mut subagent_live_stream,
                            };
                            if let Some(exit) =
                                dispatch_effect(effect, &mut session, &mut state, services).await?
                            {
                                pending_exit = Some(exit);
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
                        render_once(terminal, &mut state)?;
                    }
                }
                subagent_event = recv_subagent_live_event(&mut subagent_live_stream), if subagent_live_stream.is_some() => {
                    match subagent_event {
                        Some((agent_id, event)) => {
                            let stream_progress = matches!(
                                event,
                                merry::events::RuntimeEvent::AssistantMessageDelta { .. }
                                    | merry::events::RuntimeEvent::ReasoningDelta { .. }
                                    | merry::events::RuntimeEvent::ToolCallOutputDelta { .. }
                                    | merry::events::RuntimeEvent::ModelOutputRateUpdated { .. }
                            );
                            state.apply_subagent_live_event(&agent_id, event);
                            if !stream_progress || !needs_refresh(&state) {
                                render_once(terminal, &mut state)?;
                            }
                        }
                        None => {
                            subagent_live_stream = None;
                        }
                    }
                }
                message = session.stream.next_message() => {
                    let Some(message) = message.map_err(unexpected)? else {
                        break;
                    };
                    match message {
                        InteractiveRunMessage::Event(event) => {
                            let was_active = state.is_active_run();
                            let stream_progress = matches!(event,
                                merry::events::RuntimeEvent::AssistantMessageDelta { .. }
                                | merry::events::RuntimeEvent::ReasoningDelta { .. }
                                | merry::events::RuntimeEvent::ToolCallOutputDelta { .. }
                                | merry::events::RuntimeEvent::ModelOutputRateUpdated { .. });
                            let tool_finished = matches!(
                                event,
                                merry::events::RuntimeEvent::ToolCallFinished { .. }
                            );
                            projector.apply(event, &mut state);
                            if tool_finished {
                                state.sync_background_processes(
                                    session.handle().background_processes(),
                                );
                                state.sync_active_permission_grants(
                                    session.active_permission_grants(),
                                );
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
                            sync_tui_status(terminal, &session, &state);
                            if !stream_progress || !state.is_active_run() {
                                render_once(terminal, &mut state)?;
                            }
                        }
                        InteractiveRunMessage::ToolInvocations { batch } => {
                            return Err(unexpected(format!(
                                "Rust TUI received {} host tool invocations, but its coding profile requires runtime-owned tools",
                                batch.calls().len()
                            )));
                        }
                        _ => {
                            return Err(unexpected(
                                "Rust TUI received an unsupported interactive run message",
                            ));
                        }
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
                Some(completion) = model_cards_refresh_rx.recv() => {
                    completion.apply(&mut state);
                    render_once(terminal, &mut state)?;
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
                    } else {
                        state.set_permission_review_queue_total(
                            session.pending_permission_review_count(),
                        );
                    }
                    sync_tui_status(terminal, &session, &state);
                    render_once(terminal, &mut state)?;
                }
                completion = model_discovery_rx.recv() => {
                    let Some(completion) = completion else {
                        continue;
                    };
                    if completion.generation == model_discovery_generation {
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
                completion = clipboard_image_rx.recv() => {
                    let Some(completion) = completion else {
                        continue;
                    };
                    apply_clipboard_image_completion(completion.result, &mut state);
                    render_once(terminal, &mut state)?;
                }
                Some(completion) = command_output_rx.recv() => {
                    completion.apply(&mut state);
                    render_once(terminal, &mut state)?;
                }
                Some(completion) = archive_segment_rx.recv() => {
                    completion.apply(&mut state, &mut projector);
                    render_once(terminal, &mut state)?;
                }
                Some(completion) = compaction_rx.recv() => {
                    completion.apply(&mut state);
                    render_once(terminal, &mut state)?;
                }
                Some(completion) = open_url_rx.recv() => {
                    completion.apply(&mut state);
                    render_once(terminal, &mut state)?;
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
                        super::controller_provider::chatgpt_siwc::SiwcEventTarget::Live(&mut session),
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
    if let Some(token) = model_discovery_token.take() {
        token.cancel();
    }
    siwc_flow.shutdown().await;
    model_discovery_rx.close();
    clipboard_image_rx.close();
    command_output_rx.close();
    archive_segment_rx.close();
    compaction_rx.close();
    open_url_rx.close();
    session_picker_rx.close();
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

fn active_hovered_link(state: &TuiState) -> Option<crate::tui::links::HoveredLink> {
    match state.overlay() {
        Some(crate::tui::overlay::Overlay::PlanView(view)) => {
            view.child_state().hovered_link().cloned()
        }
        Some(crate::tui::overlay::Overlay::SubagentInspect(takeover)) => {
            takeover.child_state().hovered_link().cloned()
        }
        Some(_) => None,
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

fn needs_high_fps_refresh(state: &TuiState) -> bool {
    let animated_work =
        state.animations_enabled() && (state.is_active_run() || state.has_active_subagents());
    animated_work
        || state.has_active_timeline_scroll_animation()
        || state.text_selection_is_autoscrolling()
}

fn needs_refresh(state: &TuiState) -> bool {
    state.is_active_run()
        || state.has_active_subagents()
        || state.has_running_background_processes()
        || state.inspected_background_process_id().is_some()
        || state.has_active_timeline_scroll_animation()
        || state.clipboard_feedback().is_some()
        || state.text_selection_is_autoscrolling()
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
        state.validate_text_selection_area(render::timeline_text_area(state, rects.timeline));
        state.autoscroll_text_selection();
    }
    state.expire_idle_timeline_review();
}

fn new_refresh_interval() -> time::Interval {
    let mut interval = time::interval(TUI_REFRESH_INTERVAL);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    interval
}

#[cfg(test)]
mod tests;
