//! Explicit runtime, persistence, clipboard, and provider effect dispatch.

#[cfg(feature = "web")]
use crate::web::{RuntimeWebService, open_in_browser};
use crate::{
    cli_error::{CliError, unexpected},
    tui::{
        clipboard::write_system_clipboard,
        controller::{
            ControllerCompletion, ControllerEffect, ControllerExit, SessionPickerAsyncEvent,
        },
        controller_provider::{ProviderController, ProviderDispatchEnv, ProviderDispatchTarget},
        input_history_store::InputHistoryStore,
        links::{open_external_url, validate_external_url},
        preferences::{TuiPreferences, TuiPreferencesStore},
        provider_overlay::ProviderOverlayAction,
        runtime::{ApplyPreferencesOutcome, TuiRuntimeSession},
        state::{TimelineItem, TuiState},
    },
};
use merry::QueuedInputId;
use merry::coding::{InterruptReason, RuntimeAgentError};
use tokio::{sync::mpsc, task::JoinSet};

pub(in crate::tui) async fn apply_resolve_permission_effect(
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    approval_id: &str,
    action: crate::permission_prompt::PermissionOptionAction,
    note: Option<String>,
) -> Result<(), CliError> {
    let outcome = match session
        .resolve_permission_review(approval_id, action, note)
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            state.clear_permission_submitting();
            return Err(error);
        }
    };
    state.clear_permission_submitting();
    if let Some(warning) = outcome.warning {
        state.push_timeline_item(TimelineItem::Diagnostic {
            title: "Workspace permissions".to_owned(),
            body: warning,
        });
    }
    state.sync_active_permission_grants(session.active_permission_grants());
    state.sync_saved_workspace_permissions(session.saved_workspace_permissions().clone());
    match outcome.next_view {
        Some(next) => state.open_permission_review_view(next),
        None => state.dismiss_permission_review(),
    }
    Ok(())
}

pub(in crate::tui) struct InputHistoryController<'a> {
    pub(in crate::tui) store: &'a InputHistoryStore,
    pub(in crate::tui) warning_shown: &'a mut bool,
}

pub(super) struct ControllerServices<'a> {
    pub(super) preferences_store: &'a TuiPreferencesStore,
    pub(super) input_history: InputHistoryController<'a>,
    pub(super) providers: ProviderController<'a>,
    pub(super) completion_tx: &'a mpsc::Sender<ControllerCompletion>,
    pub(super) model_cards_sync: Option<&'a merry_app::model_cards::ModelCardsSyncService>,
    pub(super) session_picker_tx: &'a mpsc::Sender<SessionPickerAsyncEvent>,
    pub(super) session_picker_search_generation: &'a mut u64,
    pub(super) allow_cross_workspace_resume: bool,
    pub(super) terminal: &'a mut crate::tui::terminal::TerminalSession,
    #[cfg(feature = "web")]
    pub(super) web_service: &'a mut RuntimeWebService,
    pub(super) background_tasks: &'a mut JoinSet<()>,
    pub(super) handoff_cancel: &'a mut Option<tokio_util::sync::CancellationToken>,
    pub(super) active_user_shell: &'a mut Option<super::user_shell::ActiveUserShell>,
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
        completion_tx,
        model_cards_sync,
        session_picker_tx,
        session_picker_search_generation,
        allow_cross_workspace_resume,
        terminal,
        #[cfg(feature = "web")]
        web_service,
        background_tasks,
        handoff_cancel,
        active_user_shell,
        subagent_live_stream,
    } = services;
    match effect {
        ControllerEffect::None => Ok(None),
        ControllerEffect::Plan(plan_effect) => {
            let exit =
                crate::tui::plan_controller::dispatch_effect(plan_effect, session, state).await;
            if exit.is_some() {
                close_session(session, state).await?;
            }
            Ok(exit)
        }
        ControllerEffect::Provider(action) => {
            if matches!(action, ProviderOverlayAction::RefreshModels(_)) {
                crate::tui::controller_provider::model_cards::start_conditional_model_cards_refresh(
                    model_cards_sync.cloned(),
                    background_tasks,
                );
            }
            crate::tui::controller_provider::dispatch_provider_action(
                action,
                ProviderDispatchTarget::Live(session),
                state,
                ProviderDispatchEnv {
                    preferences_store,
                    providers,
                    terminal,
                    background_tasks,
                },
            )
            .await?;
            Ok(None)
        }
        ControllerEffect::RefreshModelCards => {
            crate::tui::controller_provider::model_cards::start_manual_model_cards_refresh(
                model_cards_sync.cloned(),
                completion_tx.clone(),
                background_tasks,
            );
            Ok(None)
        }
        ControllerEffect::LoadCommandOutput(call_id) => {
            let runtime = session.handle().clone();
            let sender = completion_tx.clone();
            let generation = state.command_details_generation();
            background_tasks.spawn(async move {
                let result = crate::tui::command_details::load_output(&runtime, &call_id).await;
                let _ = sender
                    .send(ControllerCompletion::CommandOutput {
                        call_id,
                        generation,
                        result,
                    })
                    .await;
            });
            Ok(None)
        }
        ControllerEffect::LoadArchiveSegment(segment) => {
            let runtime = session.handle().clone();
            let sender = completion_tx.clone();
            background_tasks.spawn(async move {
                let result = runtime
                    .read_archived_segment_transcript(segment)
                    .await
                    .map_err(|error| error.to_string());
                let _ = sender
                    .send(ControllerCompletion::ArchiveSegment { segment, result })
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
            let sender = completion_tx.clone();
            background_tasks.spawn(async move {
                let result = open_external_url(&url).await;
                let _ = sender
                    .send(ControllerCompletion::OpenUrl { url, result })
                    .await;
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
        ControllerEffect::RunUserShell(command) => {
            super::user_shell::dispatch_run_user_shell(
                command,
                session,
                state,
                input_history,
                completion_tx,
                active_user_shell,
            )
            .await;
            Ok(None)
        }
        ControllerEffect::CancelUserShell => {
            super::user_shell::dispatch_cancel_user_shell(active_user_shell, state);
            Ok(None)
        }
        ControllerEffect::PasteImage => {
            start_clipboard_image_read(completion_tx.clone(), background_tasks);
            Ok(None)
        }
        ControllerEffect::AttachFile(raw_path) => {
            spawn_attach_file(
                raw_path,
                state.workspace_root().to_path_buf(),
                completion_tx.clone(),
                background_tasks,
            );
            Ok(None)
        }
        ControllerEffect::AttachPastedPaths {
            raw_text,
            paths,
            draft_generation,
        } => {
            spawn_attach_pasted_paths(
                raw_text,
                paths,
                draft_generation,
                state.workspace_root().to_path_buf(),
                completion_tx.clone(),
                background_tasks,
            );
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
            if let Err(error) =
                apply_resolve_permission_effect(session, state, &approval_id, action, note).await
            {
                state.push_timeline_item(TimelineItem::Diagnostic {
                    title: "Permission review".to_owned(),
                    body: error.to_string(),
                });
                match session.current_permission_review_view() {
                    Some(view) => state.open_permission_review_view(view),
                    None => state.dismiss_permission_review(),
                }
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
            if let Some(cancel) = handoff_cancel.take() {
                cancel.cancel();
                state.cancel_handoff_distillation();
            }
            if state.can_interrupt_run() || state.is_interrupting() {
                let control = session.control.clone();
                background_tasks.spawn(async move {
                    if let Err(error) = control.interrupt(InterruptReason::UserCancel, None).await {
                        tracing::warn!(error = %error, "interactive interrupt request failed");
                    }
                });
            }
            Ok(None)
        }
        ControllerEffect::ShowTasks => {
            super::subagent_effects::dispatch_show_tasks(session, state).await;
            Ok(None)
        }
        ControllerEffect::RefreshSubagents => {
            super::subagent_effects::dispatch_refresh_subagents(
                session,
                state,
                subagent_live_stream,
            )
            .await;
            Ok(None)
        }
        ControllerEffect::SendSubagentMessage { agent_id, message } => {
            super::subagent_effects::dispatch_send_subagent_message(
                session,
                state,
                agent_id,
                message,
                subagent_live_stream,
            )
            .await;
            Ok(None)
        }
        ControllerEffect::CancelSubagent(agent_id) => {
            super::subagent_effects::dispatch_cancel_subagent(session, state, agent_id).await;
            Ok(None)
        }
        ControllerEffect::InspectBackgroundProcess(process_id) => {
            state.sync_background_processes(session.handle().background_processes());
            spawn_background_task_read(
                session.handle(),
                state,
                process_id,
                true,
                completion_tx,
                background_tasks,
            );
            Ok(None)
        }
        ControllerEffect::StopBackgroundProcess(process_id) => {
            if let Ok(id) = merry::process::BackgroundProcessId::new(process_id.clone()) {
                let _ = session.handle().stop_background_process(&id);
                if state.inspected_background_process_id().as_deref() == Some(process_id.as_str()) {
                    spawn_background_task_read(
                        session.handle(),
                        state,
                        process_id,
                        true,
                        completion_tx,
                        background_tasks,
                    );
                }
            }
            state.sync_background_processes(session.handle().background_processes());
            Ok(None)
        }
        ControllerEffect::CompactContext { focus } => {
            let control = session.control.clone();
            let sender = completion_tx.clone();
            background_tasks.spawn(async move {
                let result = control.compact(focus, None).await;
                let _ = sender.send(ControllerCompletion::Compaction(result)).await;
            });
            Ok(None)
        }
        ControllerEffect::StartHandoff { focus } => {
            if handoff_cancel.is_some() {
                state.push_timeline_item(TimelineItem::Muted {
                    title: "Handoff".to_owned(),
                    detail: "distillation already running (Esc to cancel)".to_owned(),
                });
                return Ok(None);
            }
            let token = tokio_util::sync::CancellationToken::new();
            *handoff_cancel = Some(token.clone());
            let generation = state.begin_handoff_distillation();
            let handle = session.handle();
            let sender = completion_tx.clone();
            background_tasks.spawn(async move {
                let result = match handle.distill_handoff(focus, token).await {
                    Ok(outcome) => Ok(Some(outcome)),
                    Err(merry::coding::RuntimeError::HandoffCancelled) => Ok(None),
                    Err(error) => Err(error.to_string()),
                };
                let _ = sender
                    .send(ControllerCompletion::HandoffDistilled { generation, result })
                    .await;
            });
            Ok(None)
        }
        ControllerEffect::ConfirmHandoff(spec) => {
            close_session(session, state).await?;
            Ok(Some(ControllerExit::Handoff(spec)))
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
    state.sync_active_permission_posture(
        session.active_sandbox_mode(),
        session.active_permission_mode(),
    );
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

pub(super) fn spawn_attach_file(
    raw_path: String,
    root: std::path::PathBuf,
    sender: mpsc::Sender<ControllerCompletion>,
    background_tasks: &mut JoinSet<()>,
) {
    background_tasks.spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            crate::tui::media_paste::resolve_attach_command_path(&raw_path, &root)
                .map(|media| vec![media])
        })
        .await
        .unwrap_or_else(|error| Err(format!("attach file task failed: {error}")));
        let _ = sender
            .send(ControllerCompletion::AttachedMedia(result))
            .await;
    });
}

pub(super) fn spawn_attach_pasted_paths(
    raw_text: String,
    paths: Vec<String>,
    draft_generation: u64,
    root: std::path::PathBuf,
    sender: mpsc::Sender<ControllerCompletion>,
    background_tasks: &mut JoinSet<()>,
) {
    background_tasks.spawn(async move {
        let attachments = tokio::task::spawn_blocking(move || {
            crate::tui::media_paste::resolve_attached_media_paths(&paths, &root).ok()
        })
        .await
        .ok()
        .flatten();
        let _ = sender
            .send(ControllerCompletion::PastedMediaOrFallback {
                raw_text,
                attachments,
                draft_generation,
            })
            .await;
    });
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(super) fn start_clipboard_image_read(
    sender: mpsc::Sender<ControllerCompletion>,
    background_tasks: &mut JoinSet<()>,
) {
    background_tasks.spawn(async move {
        let result = tokio::task::spawn_blocking(|| {
            crate::tui::clipboard_image::read_clipboard_media().map_err(|error| error.to_string())
        })
        .await
        .unwrap_or_else(|error| Err(format!("clipboard image task failed: {error}")));
        let _ = sender
            .send(ControllerCompletion::AttachedMedia(result))
            .await;
    });
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(super) fn start_clipboard_image_read(
    sender: mpsc::Sender<ControllerCompletion>,
    background_tasks: &mut JoinSet<()>,
) {
    background_tasks.spawn(async move {
        let _ = sender
            .send(ControllerCompletion::AttachedMedia(Err(
                "clipboard image paste is currently supported only on Linux, macOS, and Windows"
                    .to_owned(),
            )))
            .await;
    });
}

const BACKGROUND_INSPECT_TAIL_MAX_BYTES: usize = 64 * 1024;

pub(super) fn spawn_background_task_read(
    runtime: merry::coding::CodingSessionHandle,
    state: &mut TuiState,
    process_id: String,
    explicit: bool,
    completion_tx: &mpsc::Sender<ControllerCompletion>,
    background_tasks: &mut JoinSet<()>,
) -> bool {
    let id = match merry::process::BackgroundProcessId::new(process_id.clone()) {
        Ok(id) => id,
        Err(message) => {
            if explicit {
                state.invalidate_bg_inspect();
            }
            state.update_background_task_error(&process_id, message);
            return false;
        }
    };
    let Some(generation) = state.begin_background_task_inspect_read(explicit) else {
        return false;
    };
    let sender = completion_tx.clone();
    background_tasks.spawn(async move {
        let result = runtime
            .read_background_process_tail(&id, BACKGROUND_INSPECT_TAIL_MAX_BYTES)
            .await
            .map(Box::new);
        let _ = sender
            .send(ControllerCompletion::BackgroundTaskOutput {
                process_id,
                generation,
                result,
            })
            .await;
    });
    true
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
