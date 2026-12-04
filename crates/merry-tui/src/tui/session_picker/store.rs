//! Async store & background task helpers shared by standalone `runner.rs` and
//! the in-session `controller/session_picker.rs` overlay.

use super::{model::SessionPickerEntry, state::SessionPickerOverlay};
use crate::{
    cli_error::{CliError, unexpected},
    tui::{clipboard::write_system_clipboard, terminal::TerminalSession},
};
use merry::{SessionPreview, events::SessionId};
use merry_app::session_list::{TuiSessionMetadata, TuiSessionStore};
use tokio::{sync::mpsc, task::JoinSet};

const PREVIEW_MAX_MESSAGES: usize = 6;

pub(crate) enum SessionPickerAsyncEvent {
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

impl SessionPickerAsyncEvent {
    pub(crate) fn apply(
        self,
        picker: &mut SessionPickerOverlay,
        current_gen: u64,
    ) -> Option<SessionId> {
        match self {
            Self::FtsResults {
                generation,
                query,
                ids,
            } if generation == current_gen => {
                picker.apply_fts_results(query, ids);
                picker.take_pending_preview_request()
            }
            Self::FtsResults { .. } => None,
            Self::PreviewLoaded { session_id, result } => {
                picker.apply_preview_result(session_id, result);
                None
            }
        }
    }
}

pub(crate) async fn load_picker_entries(
    store: &TuiSessionStore,
    current_id: Option<&SessionId>,
) -> Result<Vec<SessionPickerEntry>, CliError> {
    let cloned = store.clone();
    let sessions = tokio::task::spawn_blocking(move || cloned.all_sessions())
        .await
        .map_err(unexpected)?
        .map_err(unexpected)?;
    let state_store = store.session_state_store();
    let mut entries = Vec::with_capacity(sessions.len());
    for metadata in sessions {
        let in_use = if current_id == Some(&metadata.session_id) {
            false
        } else {
            state_store
                .is_session_reserved(&metadata.session_id)
                .await
                .unwrap_or(false)
        };
        entries.push(SessionPickerEntry { metadata, in_use });
    }
    Ok(entries)
}

pub(crate) fn spawn_preview_load(
    tasks: &mut JoinSet<()>,
    store: TuiSessionStore,
    session_id: SessionId,
    tx: mpsc::Sender<SessionPickerAsyncEvent>,
) {
    tasks.spawn(async move {
        let result = store
            .session_state_store()
            .load_session_preview(&session_id, PREVIEW_MAX_MESSAGES)
            .await
            .map_err(|e| e.to_string());
        let _ = tx
            .send(SessionPickerAsyncEvent::PreviewLoaded { session_id, result })
            .await;
    });
}

pub(crate) fn spawn_fts_search(
    tasks: &mut JoinSet<()>,
    store: TuiSessionStore,
    generation: u64,
    query: String,
    tx: mpsc::Sender<SessionPickerAsyncEvent>,
) {
    tasks.spawn(async move {
        let ids = store.session_state_store().search_session_ids(&query).await;
        let _ = tx
            .send(SessionPickerAsyncEvent::FtsResults {
                generation,
                query,
                ids,
            })
            .await;
    });
}

pub(crate) async fn rename_session_persisted(
    store: &TuiSessionStore,
    session_id: &SessionId,
    topic: Option<String>,
) -> Result<TuiSessionMetadata, String> {
    let (cloned, id) = (store.clone(), session_id.clone());
    let updated = tokio::task::spawn_blocking(move || cloned.rename_session(&id, topic))
        .await
        .map_err(|e| format!("rename task failed: {e}"))?
        .map_err(|e| e.to_string())?;
    store
        .session_state_store()
        .update_session_search_labels(&updated.session_id, updated.topic.as_deref())
        .await;
    Ok(updated)
}

pub(crate) async fn delete_session_persisted(
    store: &TuiSessionStore,
    session_id: &SessionId,
) -> Result<(), String> {
    store
        .session_state_store()
        .delete_session(session_id)
        .await
        .map_err(|e| match e {
            merry::runtime::SessionStoreError::SessionAlreadyReserved { .. } => {
                "Session is currently open in another Merry window".to_owned()
            }
            other => other.to_string(),
        })
}

pub(crate) async fn copy_session_id_to_clipboard(
    terminal: &mut TerminalSession,
    session_id: &SessionId,
) -> (String, bool) {
    let text = session_id.as_str().to_owned();
    let sys = write_system_clipboard(&text).await;
    let osc = terminal.copy_text(&text);
    if sys.is_ok() || osc.is_ok() {
        (format!("Copied {text}"), false)
    } else {
        ("Copy failed: clipboard is unavailable".to_owned(), true)
    }
}
