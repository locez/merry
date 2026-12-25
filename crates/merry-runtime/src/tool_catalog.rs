use crate::{RuntimeError, SessionStore, session::SessionState};
use merry_core::SessionId;

/// A validated persisted session loaded once before runtime construction.
///
/// The runtime owns the complete session state. Surface adapters may load and
/// validate a session before transferring this handle into
/// [`crate::RuntimeBuilder`] without loading the session a second time.
pub struct LoadedSession {
    state: SessionState,
}

impl LoadedSession {
    /// Loads and validates one session from the supplied store.
    pub async fn load(
        store: &dyn SessionStore,
        session_id: &SessionId,
    ) -> Result<Self, RuntimeError> {
        Ok(Self {
            state: SessionState::load_from(store, session_id).await?,
        })
    }

    pub(crate) fn into_state(self) -> SessionState {
        self.state
    }

    pub(crate) fn transcript_items(&self) -> Vec<crate::SessionTranscriptItem> {
        self.state
            .full_transcript_snapshot()
            .into_iter()
            .map(crate::SessionTranscriptItem::from)
            .collect()
    }

    pub(crate) fn persisted_subagents(&self) -> &[crate::subagent::PersistedSubagentRecord] {
        self.state.persisted_subagents()
    }
}
