//! Pure async store adapter shared by the standalone picker runner and the
//! in-session controller overlay.
//!
//! Strictly lower-triangular: depends only on `model`, `merry`, `merry-app`,
//! and `tokio` (no `ratatui`, no `state`, no `TerminalSession`, no `controller`).

use super::model::SessionPickerEntry;
use crate::cli_error::{CliError, unexpected};
use merry::{SessionPreview, events::SessionId};
use merry_app::session_list::{TuiSessionMetadata, TuiSessionStore};

pub(crate) const PREVIEW_MAX_MESSAGES: usize = 6;

/// Loads all saved sessions across every workspace together with a non-blocking
/// OS lock probe for each non-current session.
pub(crate) async fn load_picker_entries(
    store: &TuiSessionStore,
    current_session_id: Option<&SessionId>,
) -> Result<Vec<SessionPickerEntry>, CliError> {
    let cloned = store.clone();
    let sessions = tokio::task::spawn_blocking(move || cloned.all_sessions())
        .await
        .map_err(unexpected)?
        .map_err(unexpected)?;

    let state_store = store.session_state_store();
    let mut entries = Vec::with_capacity(sessions.len());
    for metadata in sessions {
        let is_current = current_session_id.is_some_and(|current| current == &metadata.session_id);
        let in_use = if is_current {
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

/// Loads a bounded conversation preview for `session_id`.
pub(crate) async fn load_session_preview(
    store: &TuiSessionStore,
    session_id: &SessionId,
) -> Result<SessionPreview, String> {
    store
        .session_state_store()
        .load_session_preview(session_id, PREVIEW_MAX_MESSAGES)
        .await
        .map_err(|error| error.to_string())
}

/// Queries the SQLite FTS5 index for session IDs whose topic or user messages
/// match `query`.
pub(crate) async fn search_session_ids(store: &TuiSessionStore, query: &str) -> Vec<SessionId> {
    store.session_state_store().search_session_ids(query).await
}

/// Persists a user rename to `meta.json` and updates the FTS5 search labels.
pub(crate) async fn rename_session_persisted(
    store: &TuiSessionStore,
    session_id: &SessionId,
    topic: Option<String>,
) -> Result<TuiSessionMetadata, String> {
    let cloned = store.clone();
    let id = session_id.clone();
    let updated = tokio::task::spawn_blocking(move || cloned.rename_session(&id, topic))
        .await
        .map_err(|error| format!("rename task failed: {error}"))?
        .map_err(|error| error.to_string())?;
    store
        .session_state_store()
        .update_session_search_labels(&updated.session_id, updated.topic.as_deref())
        .await;
    Ok(updated)
}

/// Deletes a session directory and purges its FTS5 search index entry after
/// verifying no live window holds the session lock.
pub(crate) async fn delete_session_persisted(
    store: &TuiSessionStore,
    session_id: &SessionId,
) -> Result<(), String> {
    store
        .session_state_store()
        .delete_session(session_id)
        .await
        .map_err(|error| match error {
            merry::runtime::SessionStoreError::SessionAlreadyReserved { .. } => {
                "Session is currently open in another Merry window".to_owned()
            }
            other => other.to_string(),
        })
}
