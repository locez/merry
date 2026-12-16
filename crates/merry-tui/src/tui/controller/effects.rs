//! Explicit runtime, persistence, clipboard, and provider effect dispatch.

#[cfg(feature = "web")]
use crate::web::{RuntimeWebService, open_in_browser};
use crate::{
    cli_error::{CliError, unexpected},
    tui::{
        clipboard::write_system_clipboard,
        controller::{
            ArchiveSegmentCompletion, ClipboardImageCompletion, CommandOutputCompletion,
            CompactionCompletion, ControllerEffect, ControllerExit, OpenUrlCompletion,
            ProviderController, SessionPickerAsyncEvent,
        },
        input_history_store::InputHistoryStore,
        links::{open_external_url, validate_external_url},
        preferences::{TuiPreferences, TuiPreferencesStore},
        runtime::{ApplyPreferencesOutcome, TuiRuntimeSession},
        state::{TimelineItem, TuiState},
    },
};
use merry::QueuedInputId;
use merry::coding::{InterruptReason, RuntimeAgentError};
use tokio::{sync::mpsc, task::JoinSet};

pub(super) struct InputHistoryController<'a> {
    pub(super) store: &'a InputHistoryStore,
    pub(super) warning_shown: &'a mut bool,
}

pub(super) struct ControllerServices<'a> {
    pub(super) preferences_store: &'a TuiPreferencesStore,
    pub(super) input_history: InputHistoryController<'a>,
    pub(super) providers: ProviderController<'a>,
    pub(super) clipboard_image_tx: &'a mpsc::Sender<ClipboardImageCompletion>,
    pub(super) command_output_tx: &'a mpsc::Sender<CommandOutputCompletion>,
    pub(super) archive_segment_tx: &'a mpsc::Sender<ArchiveSegmentCompletion>,
    pub(super) compaction_tx: &'a mpsc::Sender<CompactionCompletion>,
    pub(super) open_url_tx: &'a mpsc::Sender<OpenUrlCompletion>,
    pub(super) model_cards_sync: Option<&'a merry_app::model_cards::ModelCardsSyncService>,
    pub(super) model_cards_refresh_tx:
        &'a mpsc::Sender<crate::tui::controller_provider::model_cards::ModelCardsRefreshCompletion>,
    pub(super) session_picker_tx: &'a mpsc::Sender<SessionPickerAsyncEvent>,
    pub(super) session_picker_search_generation: &'a mut u64,
    pub(super) allow_cross_workspace_resume: bool,
    pub(super) terminal: &'a mut crate::tui::terminal::TerminalSession,
    #[cfg(feature = "web")]
    pub(super) web_service: &'a mut RuntimeWebService,
    pub(super) background_tasks: &'a mut JoinSet<()>,
    pub(super) subagent_live_stream: &'a mut Option<(
        String,
        tokio::sync::broadcast::Receiver<merry::events::RuntimeEvent>,
    )>,
}

pub(super) async fn dispatch_effect(
    effect: ControllerEffect,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    services: ControllerServices<'_>,
) -> Result<Option<ControllerExit>, CliError> {
    let ControllerServices {
        preferences_store,
        input_history,
        providers,
        clipboard_image_tx,
        command_output_tx,
        archive_segment_tx,
        compaction_tx,
        open_url_tx,
        model_cards_sync,
        model_cards_refresh_tx,
        session_picker_tx,
        session_picker_search_generation,
        allow_cross_workspace_resume,
        terminal,
        #[cfg(feature = "web")]
        web_service,
        background_tasks,
        subagent_live_stream,
    } = services;
    if crate::tui::plan_controller::dispatch_effect(&effect, session, state).await {
        return Ok(None);
    }
    if crate::tui::controller_provider::is_provider_effect(&effect) {
        if matches!(effect, ControllerEffect::RefreshModels(_)) {
            crate::tui::controller_provider::model_cards::start_conditional_model_cards_refresh(
                model_cards_sync.cloned(),
                background_tasks,
            );
        }
        let should_quit = crate::tui::controller_provider::dispatch_provider_effect(
            effect,
            session,
            state,
            preferences_store,
            providers,
            background_tasks,
        )
        .await?;
        return Ok(should_quit.then_some(ControllerExit::Quit));
    }
    match effect {
        ControllerEffect::None => Ok(None),
        ControllerEffect::RefreshModelCards => {
            crate::tui::controller_provider::model_cards::start_manual_model_cards_refresh(
                model_cards_sync.cloned(),
                model_cards_refresh_tx.clone(),
                background_tasks,
            );
            Ok(None)
        }
        ControllerEffect::LoadCommandOutput(call_id) => {
            let runtime = session.handle().clone();
            let sender = command_output_tx.clone();
            let generation = state.command_details_generation();
            background_tasks.spawn(async move {
                let result = crate::tui::command_details::load_output(&runtime, &call_id).await;
                let _ = sender
                    .send(CommandOutputCompletion::new(call_id, generation, result))
                    .await;
            });
            Ok(None)
        }
        ControllerEffect::LoadArchiveSegment(segment) => {
            let runtime = session.handle().clone();
            let sender = archive_segment_tx.clone();
            background_tasks.spawn(async move {
                let result = runtime
                    .read_archived_segment_transcript(segment)
                    .await
                    .map_err(|error| error.to_string());
                let _ = sender
                    .send(ArchiveSegmentCompletion::new(segment, result))
                    .await;
            });
            Ok(None)
        }
        ControllerEffect::CopyText(text) => {
            let system = write_system_clipboard(&text).await;
            let terminal_result = terminal.copy_text(&text);
            let (feedback, failed) = crate::tui::copy_controls::copy_result_feedback(
                system.is_ok(),
                terminal_result.is_ok(),
                system.as_ref().err().map(String::as_str).unwrap_or(""),
            );
            show_copy_feedback(state, feedback, failed);
            Ok(None)
        }
        #[cfg(feature = "chatgpt-siwc")]
        ControllerEffect::CopyChatGptAuthorizeUrl(url) => {
            let system = write_system_clipboard(&url).await;
            let terminal_result = terminal.copy_text(&url);
            let notice = if system.is_ok() || terminal_result.is_ok() {
                "✓ Authorization URL copied to clipboard".to_owned()
            } else {
                "✗ Copy failed: clipboard is unavailable".to_owned()
            };
            state.set_provider_form_notice(Some(notice));
            Ok(None)
        }
        ControllerEffect::CopyProviderApiKey => {
            let Some((original_alias, draft_api_key)) = state.provider_form_api_key_for_copy()
            else {
                return Ok(None);
            };
            let secret = if let Some(draft) = draft_api_key {
                Ok(draft)
            } else if let Some(alias) = original_alias {
                match providers.management {
                    Some(management) => crate::config::ProviderAlias::new(&alias)
                        .map_err(|error| error.to_string())
                        .and_then(|alias| {
                            management
                                .copy_retained_api_key(&alias)
                                .map_err(|error| error.to_string())
                        }),
                    None => Err("Providers are managed by the host application".to_owned()),
                }
            } else {
                Err("No API key to copy".to_owned())
            };
            match secret {
                Ok(key) => {
                    let system = write_system_clipboard(&key).await;
                    let terminal_result = terminal.copy_text(&key);
                    let notice = if system.is_ok() || terminal_result.is_ok() {
                        "API key copied to clipboard".to_owned()
                    } else {
                        "Copy failed: clipboard is unavailable".to_owned()
                    };
                    state.set_provider_form_notice(Some(notice));
                }
                Err(message) => {
                    state.set_provider_form_notice(Some(message));
                }
            }
            Ok(None)
        }
        ControllerEffect::CopyTextTooLarge => {
            show_copy_feedback(
                state,
                "Copy failed: selected text exceeds the 1 MiB clipboard limit".to_owned(),
                true,
            );
            Ok(None)
        }
        ControllerEffect::OpenUrl(url) => {
            if let Err(error) = validate_external_url(&url) {
                state.show_clipboard_feedback(format!("Cannot open link: {error}"), true);
                return Ok(None);
            }
            let sender = open_url_tx.clone();
            background_tasks.spawn(async move {
                let result = open_external_url(&url).await;
                let _ = sender.send(OpenUrlCompletion::new(url, result)).await;
            });
            Ok(None)
        }
        ControllerEffect::Submit(submission) => {
            let (message, history_text) = submission
                .into_user_message_and_history()
                .map_err(unexpected)?;
            session
                .submit_message(message, &history_text)
                .await
                .map_err(unexpected)?;
            state.set_session_topic(session.metadata.topic.clone());
            persist_submitted_input_history(
                input_history.store,
                state,
                &history_text,
                input_history.warning_shown,
            )
            .await;
            Ok(None)
        }
        ControllerEffect::SetPendingPaused(paused) => {
            if let Err(error) = session.input.set_paused(paused).await {
                tracing::debug!(error = %error, paused, "pending pause update ignored");
            }
            Ok(None)
        }
        ControllerEffect::UpdatePendingInput { id, text, resume } => {
            match session
                .input
                .update_by_id(QueuedInputId::from_u64(id), &text)
                .await
            {
                Ok(()) => {}
                Err(
                    RuntimeAgentError::AlreadyAccepted
                    | RuntimeAgentError::AlreadyRemoved
                    | RuntimeAgentError::UnknownInput,
                ) => {}
                Err(error) => {
                    state.push_timeline_item(TimelineItem::Diagnostic {
                        title: "Pending edit failed".to_owned(),
                        body: error.to_string(),
                    });
                }
            }
            if resume && let Err(error) = session.input.set_paused(false).await {
                tracing::debug!(error = %error, "pending resume after edit ignored");
            }
            Ok(None)
        }
        ControllerEffect::RemovePendingInput { id, resume } => {
            match session
                .input
                .remove_by_id(QueuedInputId::from_u64(id))
                .await
            {
                Ok(()) => {}
                Err(
                    RuntimeAgentError::AlreadyAccepted
                    | RuntimeAgentError::AlreadyRemoved
                    | RuntimeAgentError::UnknownInput,
                ) => {}
                Err(error) => {
                    tracing::debug!(error = %error, id, "pending remove ignored");
                }
            }
            if let Some(resume) = resume
                && let Err(error) = session.input.set_paused(!resume).await
            {
                tracing::debug!(error = %error, resume, "pending pause restore after remove ignored");
            }
            Ok(None)
        }
        ControllerEffect::FlushPendingInputs => {
            session.input.flush().await.map_err(unexpected)?;
            Ok(None)
        }
        ControllerEffect::PasteImage => {
            start_clipboard_image_read(clipboard_image_tx.clone(), background_tasks);
            Ok(None)
        }
        #[cfg(feature = "web")]
        ControllerEffect::OpenSessionInBrowser => {
            let url = match web_service.session_url(&session.metadata.session_id).await {
                Ok(url) => url,
                Err(error) => {
                    state.push_timeline_item(TimelineItem::Diagnostic {
                        title: "Web service unavailable".to_owned(),
                        body: error.to_string(),
                    });
                    return Ok(None);
                }
            };
            match open_in_browser(&url).await {
                Ok(()) => state.push_timeline_item(TimelineItem::LocalCommand {
                    title: "Trajectory opened".to_owned(),
                    body: url,
                }),
                Err(error) => state.push_timeline_item(TimelineItem::Diagnostic {
                    title: "Could not open browser".to_owned(),
                    body: format!("{error}. Open this URL manually: {url}"),
                }),
            }
            Ok(None)
        }
        ControllerEffect::ResolvePermission {
            approval_id,
            action,
            note,
        } => {
            let outcome = session
                .resolve_permission_review(&approval_id, action, note)
                .await?;
            if let Some(warning) = outcome.warning {
                state.push_timeline_item(TimelineItem::Diagnostic {
                    title: "Workspace permissions".to_owned(),
                    body: warning,
                });
            }
            state.sync_active_permission_grants(session.active_permission_grants());
            state.sync_saved_workspace_permissions(session.saved_workspace_permissions().clone());
            if let Some(next) = outcome.next_view {
                state.open_permission_review_view(next);
            }
            Ok(None)
        }
        ControllerEffect::RefreshPermissions => {
            state.sync_active_permission_grants(session.active_permission_grants());
            state.sync_saved_workspace_permissions(session.saved_workspace_permissions().clone());
            state.set_workspace_read_only_sandbox(session.is_workspace_read_only_sandbox());
            Ok(None)
        }
        ControllerEffect::TrustWorkspaceReadWrite => {
            match session.trust_workspace_read_write().await {
                Ok(()) => {
                    state.set_workspace_read_only_sandbox(session.is_workspace_read_only_sandbox());
                    state.sync_active_permission_grants(session.active_permission_grants());
                    state.set_settings_notice(Some(
                        "Workspace trusted for read-write access".to_owned(),
                    ));
                }
                Err(error) => {
                    state.set_settings_notice(Some(format!("Could not trust workspace: {error}")));
                }
            }
            Ok(None)
        }
        ControllerEffect::RevokeSessionGrant(id) => {
            match session.revoke_session_grant(id) {
                Ok(true) => {
                    state.sync_active_permission_grants(session.active_permission_grants());
                    state.set_settings_notice(Some("Session grant revoked".to_owned()));
                }
                Ok(false) => {
                    state.sync_active_permission_grants(session.active_permission_grants());
                }
                Err(error) => {
                    state.set_settings_notice(Some(format!("Revoke failed: {error}")));
                }
            }
            Ok(None)
        }
        ControllerEffect::ClearSessionGrants => {
            match session.clear_session_grants() {
                Ok(()) => {
                    state.sync_active_permission_grants(session.active_permission_grants());
                    state.set_settings_notice(Some("Cleared all active session grants".to_owned()));
                }
                Err(error) => {
                    state.set_settings_notice(Some(format!("Clear failed: {error}")));
                }
            }
            Ok(None)
        }
        ControllerEffect::RevokeReviewGuidance(id) => {
            if session.revoke_review_guidance(id) {
                state.set_settings_notice(Some("Session review note revoked".to_owned()));
            }
            state.sync_active_permission_grants(session.active_permission_grants());
            Ok(None)
        }
        ControllerEffect::DeleteSavedWorkspacePermission(item) => {
            use crate::tui::settings_permissions::SavedWorkspacePermissionItem;
            let result = match &item {
                SavedWorkspacePermissionItem::Network(_) => {
                    session.clear_saved_workspace_network().await
                }
                SavedWorkspacePermissionItem::ExtraPath { path, .. } => {
                    session.remove_saved_workspace_extra_path(path).await
                }
                SavedWorkspacePermissionItem::AllowedDomain(domain) => {
                    session.remove_saved_workspace_domain(domain).await
                }
                SavedWorkspacePermissionItem::ReviewNote(note) => {
                    session.remove_saved_workspace_review_note(note).await
                }
            };
            match result {
                Ok(()) => {
                    state.sync_active_permission_grants(session.active_permission_grants());
                    state.sync_saved_workspace_permissions(
                        session.saved_workspace_permissions().clone(),
                    );
                    state
                        .set_settings_notice(Some("Saved workspace permission deleted".to_owned()));
                }
                Err(error) => {
                    state.set_settings_notice(Some(format!("Delete failed: {error}")));
                }
            }
            Ok(None)
        }
        ControllerEffect::Interrupt => {
            let control = session.control.clone();
            background_tasks.spawn(async move {
                if let Err(error) = control.interrupt(InterruptReason::UserCancel, None).await {
                    tracing::warn!(error = %error, "interactive interrupt request failed");
                }
            });
            Ok(None)
        }
        ControllerEffect::ShowTasks => {
            let processes = session.handle().background_processes();
            state.sync_background_processes(processes.clone());
            let subagents = session.handle().subagent_snapshot().await;
            if let Some(views) = subagents.as_deref() {
                state.apply_subagent_status_views(views);
            }
            state.push_timeline_item(TimelineItem::LocalCommand {
                title: "Tasks".to_owned(),
                body: crate::tui::tasks::tasks_body(&processes, subagents.as_deref()),
            });
            Ok(None)
        }
        ControllerEffect::RefreshSubagents => {
            state.sync_background_processes(session.handle().background_processes());
            if let Some(views) = session.handle().subagent_snapshot().await {
                state.apply_subagent_status_views(&views);
            }
            if let Some(agent_id) = state.inspected_subagent_id()
                && let Ok(id) = merry::events::SubagentId::new(&agent_id)
                && let Some(inspect) = session.handle().inspect_subagent(&id).await
            {
                state.load_subagent_inspect_transcript(
                    &agent_id,
                    &inspect.task,
                    &inspect.transcript,
                );
                *subagent_live_stream = Some((agent_id, inspect.events));
            }
            Ok(None)
        }
        ControllerEffect::SendSubagentMessage { agent_id, message } => {
            if let Ok(id) = merry::events::SubagentId::new(&agent_id) {
                let already_subscribed = subagent_live_stream
                    .as_ref()
                    .is_some_and(|(current_id, _)| current_id == &agent_id);
                if !already_subscribed
                    && let Some(inspect) = session.handle().inspect_subagent(&id).await
                {
                    *subagent_live_stream = Some((agent_id.clone(), inspect.events));
                }
                if let Err(error) = session.handle().send_subagent_message(&id, message).await {
                    state.apply_subagent_live_event(
                        &agent_id,
                        merry::events::RuntimeEvent::RunFailed {
                            diagnostic: merry::events::ErrorInfo::new(
                                "subagent_message_failed",
                                &error.to_string(),
                            )
                            .expect("static diagnostic code is valid"),
                            source: merry::events::RuntimeEventSource::new(
                                session.metadata.session_id.clone(),
                                0,
                            ),
                        },
                    );
                } else if let Some(views) = session.handle().subagent_snapshot().await {
                    state.apply_subagent_status_views(&views);
                }
            }
            Ok(None)
        }
        ControllerEffect::CancelSubagent(agent_id) => {
            if let Ok(id) = merry::events::SubagentId::new(&agent_id) {
                let _ = session.handle().cancel_subagent(&id).await;
                if let Some(views) = session.handle().subagent_snapshot().await {
                    state.apply_subagent_status_views(&views);
                }
            }
            Ok(None)
        }
        ControllerEffect::InspectBackgroundProcess(process_id) => {
            state.sync_background_processes(session.handle().background_processes());
            match merry::process::BackgroundProcessId::new(process_id.clone()) {
                Ok(id) => match session.handle().read_background_process(&id) {
                    Ok(output) => state.update_background_task_output(output),
                    Err(err) => state.update_background_task_error(&process_id, err.message()),
                },
                Err(message) => state.update_background_task_error(&process_id, message),
            }
            Ok(None)
        }
        ControllerEffect::StopBackgroundProcess(process_id) => {
            if let Ok(id) = merry::process::BackgroundProcessId::new(process_id.clone()) {
                let _ = session.handle().stop_background_process(&id);
                if state.inspected_background_process_id().as_deref() == Some(process_id.as_str()) {
                    match session.handle().read_background_process(&id) {
                        Ok(output) => state.update_background_task_output(output),
                        Err(err) => state.update_background_task_error(&process_id, err.message()),
                    }
                }
            }
            state.sync_background_processes(session.handle().background_processes());
            Ok(None)
        }
        ControllerEffect::CompactContext { focus } => {
            let control = session.control.clone();
            let sender = compaction_tx.clone();
            background_tasks.spawn(async move {
                let result = control.compact(focus, None).await;
                let _ = sender.send(CompactionCompletion::new(result)).await;
            });
            Ok(None)
        }
        ControllerEffect::SaveSession => {
            session.set_topic_if_empty(state.first_user_input_topic());
            match session.save_now().await {
                Ok(()) => state.push_timeline_item(TimelineItem::LocalCommand {
                    title: "Session saved".to_owned(),
                    body: session.metadata.session_id.as_str().to_owned(),
                }),
                Err(error) => {
                    tracing::warn!(error = ?error, "explicit TUI session save failed");
                    state.push_timeline_item(TimelineItem::Diagnostic {
                        title: "Session save failed".to_owned(),
                        body: "Session state could not be written. The TUI is still open; check the logs and retry at an idle boundary."
                            .to_owned(),
                    });
                }
            }
            Ok(None)
        }
        ControllerEffect::PersistPreferences(preferences) => {
            preferences_store
                .save(&preferences)
                .await
                .map_err(unexpected)?;
            Ok(None)
        }
        ControllerEffect::ApplyRuntimePreferences(preferences) => {
            let outcome = match apply_preferences_and_sync_model(session, state, &preferences).await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::warn!(error = %error, "failed to apply TUI runtime preferences live");
                    state.restore_preferences(session.last_applied_preferences().clone());
                    state.set_settings_notice(Some(format!("Not applied: {error}")));
                    return Ok(None);
                }
            };
            preferences_store
                .save(&preferences)
                .await
                .map_err(unexpected)?;
            state.set_current_provider_is_managed_chatgpt(
                session.is_active_provider_managed_chatgpt(),
            );
            state.sync_active_permission_grants(session.active_permission_grants());
            state.sync_saved_workspace_permissions(session.saved_workspace_permissions().clone());
            state.set_workspace_read_only_sandbox(session.is_workspace_read_only_sandbox());
            if let Some(notice) = outcome.notice {
                state.set_settings_notice(Some(notice));
            }
            Ok(None)
        }
        ControllerEffect::ApplyProviderTier { alias, tier, spec } => {
            let t = tier.as_deref();
            apply_provider_tier_effect(state, session, preferences_store, &alias, t, spec).await?;
            Ok(None)
        }
        ControllerEffect::SetPlanMode { .. }
        | ControllerEffect::ApprovePlan { .. }
        | ControllerEffect::RequestPlanChanges { .. }
        | ControllerEffect::AbandonPlan(_) => unreachable!("plan effect handled above"),
        ControllerEffect::NewSession => {
            close_session(session, state).await?;
            Ok(Some(ControllerExit::NewSession))
        }
        ControllerEffect::ResumeSession => {
            super::session_picker::open_session_picker_overlay(
                session,
                state,
                allow_cross_workspace_resume,
                session_picker_tx,
                background_tasks,
            )
            .await?;
            Ok(None)
        }
        ControllerEffect::RenameSession(title) => {
            match session.rename_topic(Some(title)).await {
                Ok(updated) => {
                    state.set_session_topic(updated.clone());
                    let display = updated.as_deref().unwrap_or("Untitled session");
                    state.push_timeline_item(TimelineItem::LocalCommand {
                        title: "Session renamed".to_owned(),
                        body: display.to_owned(),
                    });
                }
                Err(error) => {
                    state.push_timeline_item(TimelineItem::Diagnostic {
                        title: "Rename failed".to_owned(),
                        body: error.to_string(),
                    });
                }
            }
            Ok(None)
        }
        ControllerEffect::SessionPickerAction(command) => {
            super::session_picker::dispatch_session_picker_command(
                command,
                session,
                state,
                terminal,
                session_picker_tx,
                session_picker_search_generation,
                background_tasks,
            )
            .await
        }
        ControllerEffect::Quit => {
            close_session(session, state).await?;
            Ok(Some(ControllerExit::Quit))
        }
        _ => unreachable!("provider effect handled by the provider dispatcher"),
    }
}

pub(super) async fn close_session(
    session: &mut TuiRuntimeSession,
    state: &TuiState,
) -> Result<(), CliError> {
    let should_save =
        state.first_user_input_topic().is_some() || session.has_persistable_activity().await;
    if should_save {
        session.set_topic_if_empty(state.first_user_input_topic());
    }
    session.control.close().await.map_err(unexpected)?;
    session
        .stream
        .wait_until_closed()
        .await
        .map_err(unexpected)?;
    if should_save {
        session.save_on_exit().await?;
    } else {
        session.discard_if_empty().await;
    }
    Ok(())
}

fn show_copy_feedback(state: &mut TuiState, feedback: String, failed: bool) {
    if let Some(crate::tui::overlay::Overlay::CommandDetails(details)) = state.overlay_mut() {
        details.set_feedback(feedback);
    } else {
        state.show_clipboard_feedback(feedback, failed);
    }
}

pub(in crate::tui) async fn persist_submitted_input_history(
    store: &InputHistoryStore,
    state: &mut TuiState,
    text: &str,
    warning_shown: &mut bool,
) {
    if text.trim().is_empty() {
        return;
    }
    state.record_input_history(text);
    match store.record(text).await {
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(error = %error, "could not persist accepted TUI input history");
            if !*warning_shown {
                state.push_timeline_item(TimelineItem::Diagnostic {
                    title: "Input history not saved".to_owned(),
                    body: "The message was accepted, but shared input history could not be written. In-memory history remains available for this session."
                        .to_owned(),
                });
                *warning_shown = true;
            }
        }
    }
}

/// Applies `preferences` to the live session, then mirrors the model identity
/// the runtime recorded into `state` — on failure as well as on success.
///
/// The runtime switches models as soon as `update_settings` succeeds, so a
/// later process-execution commit failure can leave the session serving the
/// new model. Every controller that owns a [`TuiState`] goes through this
/// helper rather than [`TuiRuntimeSession::apply_preferences`], so the header
/// cannot drift from the model actually serving requests.
pub(in crate::tui) async fn apply_preferences_and_sync_model(
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    preferences: &TuiPreferences,
) -> Result<ApplyPreferencesOutcome, CliError> {
    let result = session.apply_preferences(preferences).await;
    state.set_model(session.model_identity());
    state.set_active_model_card(session.active_model_card().await);
    result
}

pub(crate) async fn apply_provider_tier_effect(
    state: &mut TuiState,
    session: &mut TuiRuntimeSession,
    preferences_store: &TuiPreferencesStore,
    alias: &str,
    tier: Option<&str>,
    spec: merry::providers::ProviderTierSpec,
) -> Result<(), CliError> {
    let label = crate::tui::state::tier_display_label(spec);
    let mut updated = state.preferences().clone();
    let Some(kind) = state.tier_kind_for_provider(alias, spec) else {
        state.push_timeline_item(TimelineItem::Muted {
            title: format!("{label} not applied"),
            detail: "Active provider does not support configurable service tiers.".to_owned(),
        });
        return Ok(());
    };
    let protocol = state.settings_defaults().provider_protocol(Some(alias));
    let res = match updated.set_tier_for_provider(alias, kind, protocol, tier) {
        Ok(()) => apply_preferences_and_sync_model(session, state, &updated)
            .await
            .map(|_| ())
            .map_err(|e| {
                tracing::warn!(alias, error = %e, "failed to apply provider tier live");
                e.to_string()
            }),
        Err(e) => Err(e.to_string()),
    };
    if let Err(detail) = res {
        let title = format!("{label} not applied");
        state.push_timeline_item(TimelineItem::Muted { title, detail });
        return Ok(());
    }
    preferences_store.save(&updated).await.map_err(unexpected)?;
    state.replace_preferences(updated);
    let lower = label.to_ascii_lowercase();
    let body = match tier {
        Some(v) => format!("Set {alias} {lower} to {v}."),
        None => format!("Cleared {alias} {lower} override (inheriting default)."),
    };
    let title = label.to_owned();
    state.push_timeline_item(TimelineItem::LocalCommand { title, body });
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(super) fn start_clipboard_image_read(
    sender: mpsc::Sender<ClipboardImageCompletion>,
    background_tasks: &mut JoinSet<()>,
) {
    background_tasks.spawn(async move {
        let result = tokio::task::spawn_blocking(|| {
            crate::tui::clipboard_image::read_clipboard_image()
                .map_err(|error| error.to_string())
                .and_then(|image| image.into_draft_image().map_err(|error| error.to_string()))
        })
        .await
        .unwrap_or_else(|error| Err(format!("clipboard image task failed: {error}")));
        let _ = sender.send(ClipboardImageCompletion { result }).await;
    });
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(super) fn start_clipboard_image_read(
    sender: mpsc::Sender<ClipboardImageCompletion>,
    background_tasks: &mut JoinSet<()>,
) {
    background_tasks.spawn(async move {
        let _ = sender
            .send(ClipboardImageCompletion {
                result: Err(
                    "clipboard image paste is currently supported only on Linux, macOS, and Windows"
                        .to_owned(),
                ),
            })
            .await;
    });
}

pub(super) async fn drain_background_tasks(tasks: &mut JoinSet<()>) -> Result<(), CliError> {
    let mut first_error = None;
    while let Some(result) = tasks.join_next().await {
        if let Err(error) = result {
            tracing::warn!(error = %error, "TUI background task failed");
            first_error.get_or_insert_with(|| unexpected(error));
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
