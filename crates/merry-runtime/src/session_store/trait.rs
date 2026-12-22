//! Backend-agnostic [`SessionStore`] trait, reservation guard, and conversions.

use super::{SessionBlobEntry, SessionBlobKey, SessionBlobPrefix, SessionStoreError};
use merry_core::SessionId;
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};

/// Boxed `Send` future returned across the dyn [`SessionStore`] boundary.
pub type SessionStoreFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Backend-owned handle representing exclusive ownership of one session.
pub trait SessionReservationGuard: Send + Sync + std::fmt::Debug {
    /// Asynchronously releases the reservation during [`crate::Runtime::close`]
    /// or failed open/resume rollback.
    ///
    /// Implementations must:
    /// - make `release` idempotent and `Drop` safe (OS flock drop / TTL fallback);
    /// - perform backend-local cleanup internally (for example removing an untouched
    ///   empty local session directory);
    /// - log and swallow transport/backend errors during release so rollback or
    ///   shutdown never panics or masks a primary error.
    fn release(self: Box<Self>) -> SessionStoreFuture<'static, ()>;
}

/// Exclusive ownership of one session's durable state for the lifetime of a run.
///
/// Dropping releases the underlying lock best-effort (for example OS flock drop);
/// call [`Self::release`] for deterministic asynchronous release and backend cleanup.
#[derive(Debug)]
pub struct SessionReservation {
    inner: Box<dyn SessionReservationGuard>,
}

impl SessionReservation {
    /// Wraps a backend-specific [`SessionReservationGuard`].
    #[must_use]
    pub fn new(guard: impl SessionReservationGuard + 'static) -> Self {
        Self {
            inner: Box::new(guard),
        }
    }

    /// Asynchronously releases this reservation.
    pub async fn release(self) {
        self.inner.release().await;
    }
}

/// Backend-agnostic opaque-bytes session storage protocol.
///
/// Backends store opaque journal and blob bytes without parsing Merry's wire format.
/// Implementing only the 4 required journal methods (`read_journal`, `append_journal`,
/// `replace_journal`, `delete_session`) suffices for full text sessions.
pub trait SessionStore: Send + Sync + std::fmt::Debug {
    // ── Required: Core Journal (4 methods) ──────────────────────────────

    /// Returns the complete live journal bytes for `session_id`, or `Ok(None)` if absent.
    fn read_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>>;

    /// Atomically appends `commit` to `session_id`'s live journal.
    ///
    /// Contract:
    /// - Runtime only invokes `append_journal` with non-empty `commit`.
    /// - If the journal does not exist or is 0 bytes, atomically write `header` + `commit`.
    /// - If a non-empty journal already exists, atomically append only `commit`.
    /// - Concurrent calls for the same `session_id` must not interleave bytes or duplicate headers.
    /// - Returns `Ok(())` only after the write is durable per backend semantics.
    fn append_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        header: &'a [u8],
        commit: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>>;

    /// Atomically replaces the entire live journal for `session_id` with non-empty `data`
    /// (already containing header + retained commits; used during compaction rotation).
    fn replace_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>>;

    /// Deletes the live journal and all associated blobs for `session_id` in this store's
    /// namespace. Must be idempotent when the session does not exist.
    ///
    /// Backends supporting exclusive locking should fail closed with
    /// [`SessionStoreError::SessionAlreadyReserved`] when `session_id` is currently reserved.
    fn delete_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>>;

    // ── Core with Default Override ──────────────────────────────────────

    /// Reports whether committed journal state exists for `session_id`.
    ///
    /// Defaults to checking `read_journal(session_id)?.is_some()`.
    fn contains_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(async move { Ok(self.read_journal(session_id).await?.is_some()) })
    }

    // ── Optional: Binary Blobs (default: disabled / Unsupported) ────────

    /// Reports whether this backend implements the optional blob methods
    /// (`put_blob`, `get_blob`, `list_blobs`, `delete_blob`).
    fn supports_blobs(&self) -> bool {
        false
    }

    /// Stores opaque binary bytes at `key` (idempotent overwrite).
    fn put_blob<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _key: &'a SessionBlobKey,
        _data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(std::future::ready(Err(SessionStoreError::Unsupported {
            operation: "put_blob",
        })))
    }

    /// Reads opaque binary bytes at `key`, or `Ok(None)` if absent.
    fn get_blob<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        Box::pin(std::future::ready(Err(SessionStoreError::Unsupported {
            operation: "get_blob",
        })))
    }

    /// Lists all blobs whose full key starts with `prefix` (e.g. `"images/"`, `"archive/"`, `""`).
    fn list_blobs<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _prefix: &'a SessionBlobPrefix,
    ) -> SessionStoreFuture<'a, Result<Vec<SessionBlobEntry>, SessionStoreError>> {
        Box::pin(std::future::ready(Err(SessionStoreError::Unsupported {
            operation: "list_blobs",
        })))
    }

    /// Deletes the blob at `key` (idempotent when absent).
    fn delete_blob<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(std::future::ready(Err(SessionStoreError::Unsupported {
            operation: "delete_blob",
        })))
    }

    // ── Optional: Exclusive Session Locking (default: fail-closed) ──────

    /// Acquires exclusive ownership of `session_id` asynchronously.
    ///
    /// Must return [`SessionStoreError::SessionAlreadyReserved`] on contention.
    fn reserve_session<'a>(
        &'a self,
        _session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<SessionReservation, SessionStoreError>> {
        Box::pin(std::future::ready(Err(SessionStoreError::LockUnsupported)))
    }

    /// Probes whether another live handle currently owns `session_id`.
    fn is_session_reserved<'a>(
        &'a self,
        _session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(std::future::ready(Err(SessionStoreError::LockUnsupported)))
    }

    /// Optional synchronous fast-path lock for local OS file locks (`FileSessionStore`)
    /// and in-process locks (`InMemorySessionStore`), keeping sync `build()` compatible.
    /// Async-only remote stores return `None`.
    fn try_reserve_session_sync(
        &self,
        _session_id: &SessionId,
    ) -> Option<Result<SessionReservation, SessionStoreError>> {
        None
    }

    // ── Optional: Backend Hints & Hooks (all default no-op / None) ──────

    /// Truncates an incomplete trailing line after a partial append crash.
    /// Atomic backends leave this as a no-op.
    fn truncate_journal_tail<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _valid_len: u64,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Stable logical namespace identity used to match incremental cursors across
    /// separate handles to the same backing store. When `None`, Runtime falls back
    /// to `Weak<dyn SessionStore>` identity.
    fn store_identity(&self) -> Option<String> {
        None
    }

    /// Returns a child-scoped store for subagent persistence under `parent_session_id`.
    fn subagents_store(&self, _parent_session_id: &SessionId) -> Option<Arc<dyn SessionStore>> {
        None
    }

    /// Returns a local filesystem archive directory path if the model can inspect
    /// exported Markdown archives with `read_file`. Remote stores return `None`.
    fn local_archive_dir(&self, _session_id: &SessionId) -> Option<PathBuf> {
        None
    }

    /// Best-effort post-commit hook for local search indexing.
    fn on_user_text_committed<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _user_text: &'a str,
    ) -> SessionStoreFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }
}

/// Conversion into a shared [`SessionStore`] trait object without double-`Arc` wrapping.
pub trait IntoSessionStore {
    /// Converts `self` into `Arc<dyn SessionStore>`.
    fn into_session_store(self) -> Arc<dyn SessionStore>;
}

impl<S: SessionStore + 'static> IntoSessionStore for S {
    fn into_session_store(self) -> Arc<dyn SessionStore> {
        Arc::new(self)
    }
}

impl IntoSessionStore for Arc<dyn SessionStore> {
    fn into_session_store(self) -> Arc<dyn SessionStore> {
        self
    }
}

impl<S: SessionStore + 'static> IntoSessionStore for Arc<S> {
    fn into_session_store(self) -> Arc<dyn SessionStore> {
        self
    }
}
