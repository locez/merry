//! In-memory [`SessionStore`] implementation for zero-disk testing and ephemeral hosts.

use super::{
    SessionBlobEntry, SessionBlobKey, SessionBlobPrefix, SessionReservation,
    SessionReservationGuard, SessionStore, SessionStoreError, SessionStoreFuture,
};
use merry_core::SessionId;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

static NEXT_MEMORY_STORE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default)]
struct InMemorySessionEntry {
    journal: Option<Vec<u8>>,
    blobs: BTreeMap<SessionBlobKey, Vec<u8>>,
}

#[derive(Debug, Default)]
struct InMemoryStoreState {
    sessions: BTreeMap<(String, SessionId), InMemorySessionEntry>,
    locks: BTreeMap<(String, SessionId), u64>,
    next_lock_token: u64,
}

#[derive(Debug)]
struct InMemoryReservationGuard {
    namespace: String,
    session_id: SessionId,
    token: u64,
    state: Arc<Mutex<InMemoryStoreState>>,
}

impl InMemoryReservationGuard {
    fn unlock(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (self.namespace.clone(), self.session_id.clone());
        if state.locks.get(&key) == Some(&self.token) {
            state.locks.remove(&key);
        }
    }
}

impl Drop for InMemoryReservationGuard {
    fn drop(&mut self) {
        self.unlock();
    }
}

impl SessionReservationGuard for InMemoryReservationGuard {
    fn release(self: Box<Self>) -> SessionStoreFuture<'static, ()> {
        Box::pin(async move {
            self.unlock();
        })
    }
}

/// Thread-safe, cloneable in-memory [`SessionStore`].
///
/// Clones share the same underlying state and [`SessionStore::store_identity`],
/// while distinct [`Self::new`] calls allocate isolated instances with unique
/// identities. Child views returned by [`SessionStore::subagents_store`] share
/// the backing mutex while using a distinct scoped namespace and identity.
#[derive(Debug, Clone)]
pub struct InMemorySessionStore {
    identity: String,
    state: Arc<Mutex<InMemoryStoreState>>,
}

impl InMemorySessionStore {
    /// Creates a new isolated in-memory session store with a unique identity.
    #[must_use]
    pub fn new() -> Self {
        let id = NEXT_MEMORY_STORE_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            identity: format!("memory:{id}"),
            state: Arc::new(Mutex::new(InMemoryStoreState::default())),
        }
    }

    fn key(&self, session_id: &SessionId) -> (String, SessionId) {
        (self.identity.clone(), session_id.clone())
    }

    fn reserve_sync(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionReservation, SessionStoreError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = self.key(session_id);
        if state.locks.contains_key(&key) {
            return Err(SessionStoreError::SessionAlreadyReserved {
                session_id: session_id.clone(),
            });
        }
        state.next_lock_token = state.next_lock_token.wrapping_add(1);
        let token = state.next_lock_token;
        state.locks.insert(key, token);
        Ok(SessionReservation::new(InMemoryReservationGuard {
            namespace: self.identity.clone(),
            session_id: session_id.clone(),
            token,
            state: Arc::clone(&self.state),
        }))
    }
}

impl Default for InMemorySessionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStore for InMemorySessionStore {
    fn read_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(state
                .sessions
                .get(&self.key(session_id))
                .and_then(|entry| entry.journal.clone()))
        })
    }

    fn append_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        header: &'a [u8],
        commit: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            if commit.is_empty() {
                return Ok(());
            }
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = state.sessions.entry(self.key(session_id)).or_default();
            match &mut entry.journal {
                Some(existing) if !existing.is_empty() => {
                    existing.extend_from_slice(commit);
                }
                slot => {
                    let mut bytes = Vec::with_capacity(header.len() + commit.len());
                    bytes.extend_from_slice(header);
                    bytes.extend_from_slice(commit);
                    *slot = Some(bytes);
                }
            }
            Ok(())
        })
    }

    fn replace_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = state.sessions.entry(self.key(session_id)).or_default();
            entry.journal = Some(data.to_vec());
            Ok(())
        })
    }

    fn delete_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = self.key(session_id);
            if state.locks.contains_key(&key) {
                return Err(SessionStoreError::SessionAlreadyReserved {
                    session_id: session_id.clone(),
                });
            }
            state.sessions.remove(&key);
            Ok(())
        })
    }

    fn contains_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(state
                .sessions
                .get(&self.key(session_id))
                .is_some_and(|entry| entry.journal.is_some()))
        })
    }

    fn supports_blobs(&self) -> bool {
        true
    }

    fn put_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = state.sessions.entry(self.key(session_id)).or_default();
            entry.blobs.insert(key.clone(), data.to_vec());
            Ok(())
        })
    }

    fn get_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(state
                .sessions
                .get(&self.key(session_id))
                .and_then(|entry| entry.blobs.get(key).cloned()))
        })
    }

    fn list_blobs<'a>(
        &'a self,
        session_id: &'a SessionId,
        prefix: &'a SessionBlobPrefix,
    ) -> SessionStoreFuture<'a, Result<Vec<SessionBlobEntry>, SessionStoreError>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(state
                .sessions
                .get(&self.key(session_id))
                .map(|entry| {
                    entry
                        .blobs
                        .iter()
                        .filter(|(blob_key, _)| prefix.matches(blob_key))
                        .map(|(blob_key, bytes)| SessionBlobEntry {
                            key: blob_key.clone(),
                            size_bytes: bytes.len() as u64,
                        })
                        .collect()
                })
                .unwrap_or_default())
        })
    }

    fn delete_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = state.sessions.get_mut(&self.key(session_id)) {
                entry.blobs.remove(key);
            }
            Ok(())
        })
    }

    fn reserve_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<SessionReservation, SessionStoreError>> {
        Box::pin(async move { self.reserve_sync(session_id) })
    }

    fn is_session_reserved<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(state.locks.contains_key(&self.key(session_id)))
        })
    }

    fn try_reserve_session_sync(
        &self,
        session_id: &SessionId,
    ) -> Option<Result<SessionReservation, SessionStoreError>> {
        Some(self.reserve_sync(session_id))
    }

    fn truncate_journal_tail<'a>(
        &'a self,
        session_id: &'a SessionId,
        valid_len: u64,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = state.sessions.get_mut(&self.key(session_id))
                && let Some(bytes) = entry.journal.as_mut()
                && let Ok(valid_len) = usize::try_from(valid_len)
                && bytes.len() > valid_len
            {
                bytes.truncate(valid_len);
            }
            Ok(())
        })
    }

    fn store_identity(&self) -> Option<String> {
        Some(self.identity.clone())
    }

    fn subagents_store(&self, parent_session_id: &SessionId) -> Option<Arc<dyn SessionStore>> {
        Some(Arc::new(Self {
            identity: format!("{}:subagents:{}", self.identity, parent_session_id.as_str()),
            state: Arc::clone(&self.state),
        }))
    }
}
