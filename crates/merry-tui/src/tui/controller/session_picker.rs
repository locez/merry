//! Async session picker overlay coordination owned by the TUI controller.

use crate::{
    cli_error::CliError,
    tui::{
        clipboard::write_system_clipboard,
        controller::{ControllerExit, effects::close_session},
        overlay::Overlay,
        runtime::TuiRuntimeSession,
        session_list::TuiSessionStore,
        session_picker::{
            SessionPickerCommand, SessionPickerOverlay, delete_session_persisted,
            load_picker_entries, load_session_preview, rename_session_persisted,
            search_session_ids,
        },
        state::TuiState,
        terminal::TerminalSession,
    },
};
use merry::{SessionPreview, events::SessionId};
use tokio::{sync::mpsc, task::JoinSet};

pub(super) enum SessionPickerCompletion {
    FtsResults {
        generation: u64,
        query: String,
        ids: Vec<SessionId>,
    },
    PreviewLoaded {
        session_id: SessionId,
        result: Result<SessionPreview, String>,
    },
}

impl SessionPickerCompletion {
    pub(super) fn apply(self, state: &mut TuiState, current_generation: u64) -> Option<SessionId> {
        let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() else {
            return None;
        };
        match self {
            Self::FtsResults {
                generation,
                query,
                ids,
            } => {
                if generation == current_generation {
                    picker.apply_fts_results(query, ids);
                    return picker.take_pending_preview_request();
                }
                None
            }
            Self::PreviewLoaded { session_id, result } => {
                picker.apply_preview_result(session_id, result);
                None
            }
        }
    }
}

pub(super) async fn open_session_picker_overlay(
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    allow_cross_workspace_resume: bool,
    session_picker_tx: &mpsc::Sender<SessionPickerCompletion>,
    background_tasks: &mut JoinSet<()>,
) -> Result<(), CliError> {
    let entries =
        load_picker_entries(session.session_store(), Some(&session.metadata.session_id)).await?;
    let mut picker = SessionPickerOverlay::new(
        session.workspace_root().to_path_buf(),
        entries,
        Some(session.metadata.session_id.clone()),
        false,
    )
    .with_allow_cross_workspace_resume(allow_cross_workspace_resume);
    if let Some(preview_id) = picker.take_pending_preview_request() {
        spawn_overlay_preview(
            session.session_store().clone(),
            preview_id,
            session_picker_tx.clone(),
            background_tasks,
        );
    }
    state.open_session_picker(picker);
    Ok(())
}

pub(super) async fn dispatch_session_picker_command(
    command: SessionPickerCommand,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    terminal: &mut TerminalSession,
    session_picker_tx: &mpsc::Sender<SessionPickerCompletion>,
    search_generation: &mut u64,
    background_tasks: &mut JoinSet<()>,
) -> Result<Option<ControllerExit>, CliError> {
    match command {
        SessionPickerCommand::None => Ok(None),
        SessionPickerCommand::Close => {
            state.close_overlay();
            Ok(None)
        }
        SessionPickerCommand::NewSession => {
            state.close_overlay();
            close_session(session, state).await?;
            Ok(Some(ControllerExit::NewSession))
        }
        SessionPickerCommand::Resume(metadata) => {
            state.close_overlay();
            if metadata.session_id == session.metadata.session_id {
                return Ok(None);
            }
            close_session(session, state).await?;
            Ok(Some(ControllerExit::SwitchSession(metadata)))
        }
        SessionPickerCommand::SearchFts { query } => {
            *search_generation = search_generation.wrapping_add(1);
            let generation = *search_generation;
            let store = session.session_store().clone();
            let tx = session_picker_tx.clone();
            background_tasks.spawn(async move {
                let ids = search_session_ids(&store, &query).await;
                let _ = tx
                    .send(SessionPickerCompletion::FtsResults {
                        generation,
                        query,
                        ids,
                    })
                    .await;
            });
            Ok(None)
        }
        SessionPickerCommand::LoadPreview(session_id) => {
            spawn_overlay_preview(
                session.session_store().clone(),
                session_id,
                session_picker_tx.clone(),
                background_tasks,
            );
            Ok(None)
        }
        SessionPickerCommand::Rename { session_id, topic } => {
            let result = if session_id == session.metadata.session_id {
                session
                    .rename_topic(topic)
                    .await
                    .map(|updated_topic| {
                        state.set_session_topic(updated_topic);
                        session.metadata.clone()
                    })
                    .map_err(|error| error.to_string())
            } else {
                rename_session_persisted(session.session_store(), &session_id, topic).await
            };
            if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
                match result {
                    Ok(updated) => picker.apply_renamed_metadata(updated),
                    Err(error) => picker.set_feedback(format!("Rename failed: {error}"), true),
                }
            }
            Ok(None)
        }
        SessionPickerCommand::Delete(session_id) => {
            if session_id == session.metadata.session_id {
                if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
                    picker.set_feedback("Cannot delete the active session", true);
                }
                return Ok(None);
            }
            let result = delete_session_persisted(session.session_store(), &session_id).await;
            if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
                match result {
                    Ok(()) => {
                        picker.apply_deleted_session(&session_id);
                        if let Some(next_id) = picker.take_pending_preview_request() {
                            spawn_overlay_preview(
                                session.session_store().clone(),
                                next_id,
                                session_picker_tx.clone(),
                                background_tasks,
                            );
                        }
                    }
                    Err(error) => picker.set_feedback(format!("Delete failed: {error}"), true),
                }
            }
            Ok(None)
        }
        SessionPickerCommand::CopyId(session_id) => {
            let text = session_id.as_str().to_owned();
            let system = write_system_clipboard(&text).await;
            let osc = terminal.copy_text(&text);
            if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
                if system.is_ok() || osc.is_ok() {
                    picker.set_feedback(format!("Copied {text}"), false);
                } else {
                    picker.set_feedback("Copy failed: clipboard is unavailable", true);
                }
            }
            Ok(None)
        }
    }
}

pub(super) fn spawn_overlay_preview(
    store: TuiSessionStore,
    session_id: SessionId,
    tx: mpsc::Sender<SessionPickerCompletion>,
    background_tasks: &mut JoinSet<()>,
) {
    background_tasks.spawn(async move {
        let result = load_session_preview(&store, &session_id).await;
        let _ = tx
            .send(SessionPickerCompletion::PreviewLoaded { session_id, result })
            .await;
    });
}
