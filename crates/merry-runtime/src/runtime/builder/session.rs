//! Session store, reservation, open, and resume methods on [`RuntimeBuilder`].

use super::RuntimeBuilder;
use crate::{
    HistoryRetention, IntoSessionStore, LoadedSession, Runtime, RuntimeError, SessionStore,
    session::{SessionState, TrackedStoreKey},
};
use std::sync::Arc;

impl RuntimeBuilder {
    /// Installs the session store used by explicit and automatic session savepoints.
    #[must_use]
    pub fn session_store(mut self, store: impl IntoSessionStore) -> Self {
        self.session_store = Some(store.into_session_store());
        self
    }

    #[cfg(test)]
    pub(crate) fn with_compaction_stage_pause_for_tests(
        mut self,
        pause: crate::session_store::SessionStoreStagePause,
    ) -> Self {
        self.compaction_stage_pause = Some(pause);
        self
    }

    /// Controls whether this runtime acquires and holds an exclusive
    /// [`crate::SessionReservation`] lock on its configured [`SessionStore`]
    /// for the lifetime of the session.
    ///
    /// Applies to [`Self::build`], [`Self::open`], and [`Self::resume_from_store`]
    /// (and does not affect read-only loading helpers without automatic savepoints).
    /// When enabled, concurrent runs attempting to open or resume the same
    /// `session_id` fail fast with [`crate::SessionStoreError::SessionAlreadyReserved`].
    /// Call [`Runtime::close`] to release the lock deterministically.
    #[must_use]
    pub fn session_lock(mut self, enabled: bool) -> Self {
        self.session_lock = enabled;
        self
    }

    /// Configures how compacted session history is retained in memory and on the session store.
    #[must_use]
    pub fn history_retention(mut self, retention: HistoryRetention) -> Self {
        self.history_retention = retention;
        self.history_retention_explicit = true;
        self
    }

    /// Installs a session that was already loaded by the runtime boundary.
    #[must_use]
    pub fn with_loaded_session(mut self, loaded: LoadedSession) -> Self {
        self.loaded_session = Some(loaded.into_state());
        self
    }

    /// Asynchronously constructs a new session runtime, acquiring an async
    /// exclusive session reservation when `session_lock` is enabled.
    ///
    /// Unlike [`Self::resume_from_store`], this starts a new session without
    /// loading prior journal history. If validation or hydration fails after
    /// acquiring a reservation, the reservation is released asynchronously
    /// before returning.
    pub async fn open(self) -> Result<Runtime, RuntimeError> {
        self.validate_store_retention_compatibility(self.session_store.as_ref())?;
        let mut reservation = if self.session_lock {
            match self.session_store.as_ref() {
                Some(store) => Some(store.reserve_session(&self.session_id).await?),
                None => None,
            }
        } else {
            None
        };
        match self.build_with_reservation(&mut reservation) {
            Ok(runtime) => Ok(runtime),
            Err(error) => {
                if let Some(reservation) = reservation.take() {
                    reservation.release().await;
                }
                Err(error)
            }
        }
    }

    /// Loads persisted session state from an injected store, then builds a runtime.
    pub async fn resume_from_store(
        mut self,
        store: impl IntoSessionStore,
    ) -> Result<Runtime, RuntimeError> {
        let store = store.into_session_store();
        self.validate_store_retention_compatibility(Some(&store))?;
        let mut reservation = if self.session_lock {
            Some(store.reserve_session(&self.session_id).await?)
        } else {
            None
        };
        let mut session = match SessionState::load_from(store.as_ref(), &self.session_id).await {
            Ok(session) => session,
            Err(error) => {
                if let Some(reservation) = reservation.take() {
                    reservation.release().await;
                }
                return Err(error.into());
            }
        };
        session.set_tracked_store(TrackedStoreKey::from_arc(&store));
        self.session_store = Some(store);
        self.loaded_session = Some(session);
        match self.build_with_reservation(&mut reservation) {
            Ok(runtime) => Ok(runtime),
            Err(error) => {
                if let Some(reservation) = reservation.take() {
                    reservation.release().await;
                }
                Err(error)
            }
        }
    }

    /// Loads persisted state without enabling automatic savepoints.
    pub async fn resume_from_store_without_automatic_savepoints(
        mut self,
        store: impl IntoSessionStore,
    ) -> Result<Runtime, RuntimeError> {
        let store = store.into_session_store();
        let mut session = SessionState::load_from(store.as_ref(), &self.session_id).await?;
        session.set_tracked_store(TrackedStoreKey::from_arc(&store));
        self.loaded_session = Some(session);
        self.build()
    }

    /// Loads persisted session state without enabling automatic savepoints.
    pub async fn load_session_from_store(
        mut self,
        store: impl IntoSessionStore,
    ) -> Result<Self, RuntimeError> {
        let store = store.into_session_store();
        let mut session = SessionState::load_from(store.as_ref(), &self.session_id).await?;
        session.set_tracked_store(TrackedStoreKey::from_arc(&store));
        self.loaded_session = Some(session);
        Ok(self)
    }

    pub(super) fn validate_store_retention_compatibility(
        &self,
        store: Option<&Arc<dyn SessionStore>>,
    ) -> Result<(), RuntimeError> {
        if self.history_retention_explicit
            && matches!(self.history_retention, HistoryRetention::Archive(_))
            && store.is_some_and(|store| !store.supports_blobs())
        {
            return Err(RuntimeError::SessionStore {
                source: crate::SessionStoreError::Unsupported {
                    operation: "archive",
                },
            });
        }
        Ok(())
    }
}
