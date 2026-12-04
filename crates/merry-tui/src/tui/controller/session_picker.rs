//! Async session picker overlay coordination owned by the TUI controller.

use crate::{
    cli_error::CliError,
    tui::{
        controller::{ControllerExit, effects::close_session},
        overlay::Overlay,
        runtime::TuiRuntimeSession,
        session_picker::{
            SessionPickerAsyncEvent, SessionPickerCommand, SessionPickerOverlay,
            copy_session_id_to_clipboard, delete_session_persisted, load_picker_entries,
            rename_session_persisted, spawn_fts_search, spawn_preview_load,
        },
        state::TuiState,
        terminal::TerminalSession,
    },
};
use merry::events::SessionId;
use tokio::{sync::mpsc, task::JoinSet};

pub(super) fn apply_overlay_picker_event(
    event: SessionPickerAsyncEvent,
    state: &mut TuiState,
    current_gen: u64,
) -> Option<SessionId> {
    let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() else {
        return None;
    };
    event.apply(picker, current_gen)
}

pub(super) async fn open_session_picker_overlay(
    session: &TuiRuntimeSession,
    state: &mut TuiState,
    allow_cross_workspace_resume: bool,
    tx: &mpsc::Sender<SessionPickerAsyncEvent>,
    tasks: &mut JoinSet<()>,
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
    if let Some(id) = picker.take_pending_preview_request() {
        spawn_preview_load(tasks, session.session_store().clone(), id, tx.clone());
    }
    state.open_session_picker(picker);
    Ok(())
}

pub(super) async fn dispatch_session_picker_command(
    command: SessionPickerCommand,
    session: &mut TuiRuntimeSession,
    state: &mut TuiState,
    terminal: &mut TerminalSession,
    tx: &mpsc::Sender<SessionPickerAsyncEvent>,
    search_gen: &mut u64,
    tasks: &mut JoinSet<()>,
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
        SessionPickerCommand::Resume(meta) => {
            state.close_overlay();
            if meta.session_id == session.metadata.session_id {
                return Ok(None);
            }
            close_session(session, state).await?;
            Ok(Some(ControllerExit::SwitchSession(meta)))
        }
        SessionPickerCommand::SearchFts { query } => {
            *search_gen = search_gen.wrapping_add(1);
            spawn_fts_search(
                tasks,
                session.session_store().clone(),
                *search_gen,
                query,
                tx.clone(),
            );
            Ok(None)
        }
        SessionPickerCommand::LoadPreview(id) => {
            spawn_preview_load(tasks, session.session_store().clone(), id, tx.clone());
            Ok(None)
        }
        SessionPickerCommand::Rename { session_id, topic } => {
            let res = if session_id == session.metadata.session_id {
                session
                    .rename_topic(topic)
                    .await
                    .map(|t| {
                        state.set_session_topic(t);
                        session.metadata.clone()
                    })
                    .map_err(|e| e.to_string())
            } else {
                rename_session_persisted(session.session_store(), &session_id, topic).await
            };
            if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
                match res {
                    Ok(updated) => picker.apply_renamed_metadata(updated),
                    Err(err) => picker.set_feedback(format!("Rename failed: {err}"), true),
                }
            }
            Ok(None)
        }
        SessionPickerCommand::Delete(id) => {
            if id == session.metadata.session_id {
                if let Some(Overlay::SessionPicker(p)) = state.overlay_mut() {
                    p.set_feedback("Cannot delete the active session", true);
                }
                return Ok(None);
            }
            let res = delete_session_persisted(session.session_store(), &id).await;
            if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
                match res {
                    Ok(()) => {
                        picker.apply_deleted_session(&id);
                        if let Some(next_id) = picker.take_pending_preview_request() {
                            spawn_preview_load(
                                tasks,
                                session.session_store().clone(),
                                next_id,
                                tx.clone(),
                            );
                        }
                    }
                    Err(err) => picker.set_feedback(format!("Delete failed: {err}"), true),
                }
            }
            Ok(None)
        }
        SessionPickerCommand::CopyId(id) => {
            let (msg, err) = copy_session_id_to_clipboard(terminal, &id).await;
            if let Some(Overlay::SessionPicker(picker)) = state.overlay_mut() {
                picker.set_feedback(msg, err);
            }
            Ok(None)
        }
    }
}
