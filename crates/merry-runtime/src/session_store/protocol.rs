//! Backend-agnostic [`SessionStore`] protocol, reservation handle, and validated blob keys.

use super::SessionStoreError;
use merry_core::SessionId;
use std::{fmt, future::Future, path::PathBuf, pin::Pin, sync::Arc};

/// Boxed `Send` future returned across the dyn [`SessionStore`] boundary.
pub type SessionStoreFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub(super) type StoreFut<'a, T = ()> = SessionStoreFuture<'a, Result<T, SessionStoreError>>;

/// Backend-owned handle representing exclusive ownership of one session.
pub trait SessionReservationGuard: Send + Sync + fmt::Debug {
    /// Asynchronously releases the reservation; must be idempotent, `Drop`-safe, and non-panicking.
    fn release(self: Box<Self>) -> SessionStoreFuture<'static, ()>;
}
/// Exclusive ownership handle for one session's durable state.
#[derive(Debug)]
pub struct SessionReservation(Box<dyn SessionReservationGuard>);
impl SessionReservation {
    /// Wraps a backend-specific [`SessionReservationGuard`].
    #[must_use]
    pub fn new(guard: impl SessionReservationGuard + 'static) -> Self {
        Self(Box::new(guard))
    }
    /// Asynchronously releases this reservation and runs backend cleanup.
    pub async fn release(self) {
        self.0.release().await;
    }
}

macro_rules! default_op {
    ($doc:literal; $f:ident($($a:ident: $t:ty),*) -> $r:ty; $b:expr) => {
        #[doc = $doc]
        fn $f<'a>(&'a self $(, $a: $t)*) -> SessionStoreFuture<'a, Result<$r, SessionStoreError>> { $b }
    };
}

/// Backend-agnostic opaque-bytes session storage protocol.
pub trait SessionStore: Send + Sync + fmt::Debug {
    /// Returns the complete live journal bytes for `session_id`, or `Ok(None)` if absent.
    fn read_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>>;
    /// Atomically appends non-empty `commit` (prepending `header` if absent or empty).
    fn append_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        header: &'a [u8],
        commit: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>>;
    /// Atomically replaces the entire live journal with non-empty `data`.
    fn replace_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>>;
    /// Idempotently deletes journal and blobs; fails closed if currently reserved.
    fn delete_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>>;
    /// Reports whether committed journal state exists for `session_id`.
    fn contains_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(async move { Ok(self.read_journal(session_id).await?.is_some()) })
    }
    /// Reports whether this backend implements optional blob operations.
    fn supports_blobs(&self) -> bool {
        false
    }
    default_op!("Stores opaque binary bytes at `key` (idempotent overwrite)."; put_blob(_session_id: &'a SessionId, _key: &'a SessionBlobKey, _data: &'a [u8]) -> (); unsupported("put_blob"));
    default_op!("Reads opaque binary bytes at `key`, or `Ok(None)` if absent."; get_blob(_session_id: &'a SessionId, _key: &'a SessionBlobKey) -> Option<Vec<u8>>; unsupported("get_blob"));
    default_op!("Lists all blobs whose full key starts with `prefix`."; list_blobs(_session_id: &'a SessionId, _prefix: &'a SessionBlobPrefix) -> Vec<SessionBlobEntry>; unsupported("list_blobs"));
    default_op!("Deletes the blob at `key` (idempotent when absent)."; delete_blob(_session_id: &'a SessionId, _key: &'a SessionBlobKey) -> (); unsupported("delete_blob"));
    default_op!("Acquires exclusive ownership of `session_id` asynchronously."; reserve_session(_session_id: &'a SessionId) -> SessionReservation; ready_err(SessionStoreError::LockUnsupported));
    default_op!("Probes whether another live handle currently owns `session_id`."; is_session_reserved(_session_id: &'a SessionId) -> bool; ready_err(SessionStoreError::LockUnsupported));
    default_op!("Truncates an incomplete trailing line after a partial append crash (no-op for atomic stores)."; truncate_journal_tail(_session_id: &'a SessionId, _valid_len: u64) -> (); Box::pin(std::future::ready(Ok(()))));
    /// Optional synchronous fast-path lock for local stores; async-only stores return `None`.
    fn try_reserve_session_sync(
        &self,
        _session_id: &SessionId,
    ) -> Option<Result<SessionReservation, SessionStoreError>> {
        None
    }
    /// Stable logical namespace identity for matching incremental cursors across handles.
    fn store_identity(&self) -> Option<String> {
        None
    }
    /// Returns a child-scoped store for subagent persistence under `parent_session_id`.
    fn subagents_store(&self, _parent_session_id: &SessionId) -> Option<Arc<dyn SessionStore>> {
        None
    }
    /// Returns a local filesystem archive directory path when inspectable via `read_file`.
    fn local_archive_dir(&self, _session_id: &SessionId) -> Option<PathBuf> {
        None
    }
    /// Returns a media blob store adapter when this backend supports direct media blobs.
    fn media_blobs(&self) -> Option<Arc<dyn crate::MediaBlobStore>> {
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

macro_rules! impl_str_newtype {
    ($($ty:ident),+) => { $(
        impl $ty {
            /// Borrows the validated string representation.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl AsRef<str> for $ty {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    )+ };
}
impl_str_newtype!(SessionBlobKey, SessionBlobPrefix);

/// Validated `2..=4`-segment relative blob key within a session (e.g. `"images/<sha256>.png"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionBlobKey(String);
impl SessionBlobKey {
    /// Validates and constructs a [`SessionBlobKey`].
    pub fn new(key: impl Into<String>) -> Result<Self, SessionStoreError> {
        let key = key.into();
        validate_blob(&key, false)?;
        Ok(Self(key))
    }
    pub(super) fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }
}
/// Validated directory-segment prefix for [`SessionStore::list_blobs`] (`""` or `1..=3` segments ending in `'/'`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct SessionBlobPrefix(String);
impl SessionBlobPrefix {
    /// Returns the empty prefix matching all blobs in a session.
    #[must_use]
    pub const fn all() -> Self {
        Self(String::new())
    }
    /// Validates and constructs a [`SessionBlobPrefix`].
    pub fn new(prefix: impl Into<String>) -> Result<Self, SessionStoreError> {
        let p = prefix.into();
        if !p.is_empty() {
            validate_blob(&p, true)?;
        }
        Ok(Self(p))
    }
    /// Reports whether `key` starts with this directory-segment prefix.
    #[must_use]
    pub fn matches(&self, key: &SessionBlobKey) -> bool {
        key.0.starts_with(&self.0)
    }
    pub(super) fn segments(&self) -> impl Iterator<Item = &str> {
        let body = self.0.strip_suffix('/');
        body.into_iter().flat_map(|s| s.split('/'))
    }
}
/// Metadata for one stored session blob returned by [`SessionStore::list_blobs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionBlobEntry {
    /// Full validated blob key usable in `get_blob` and `delete_blob`.
    pub key: SessionBlobKey,
    /// Exact payload length in bytes.
    pub size_bytes: u64,
}

pub(super) fn is_reserved_root_segment(s: &str) -> bool {
    let r = ["subagents", "journal.jsonl", "meta.json"];
    r.iter().any(|x| s.eq_ignore_ascii_case(x))
}
pub(super) fn validate_segment(s: &str) -> Option<&'static str> {
    let ok = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    if s.is_empty() || s.starts_with('.') || s.ends_with('.') {
        Some("session blob segment must be non-empty and not start or end with '.'")
    } else if !s.bytes().all(ok) {
        Some("session blob segment may only contain ASCII [A-Za-z0-9._-]")
    } else {
        None
    }
}
fn validate_blob(raw: &str, prefix: bool) -> Result<(), SessionStoreError> {
    let err = |reason| SessionStoreError::InvalidPath {
        path: raw.into(),
        reason,
    };
    let body = if prefix {
        let m = "non-empty session blob prefix must end with '/'";
        raw.strip_suffix('/').ok_or_else(|| err(m))?
    } else {
        raw
    };
    let segs: Vec<&str> = body.split('/').collect();
    let range = if prefix { 1..=3 } else { 2..=4 };
    let bad = if raw.is_empty() || raw.len() > 256 {
        Some("session blob path must be 1..=256 bytes")
    } else if !range.contains(&segs.len()) {
        Some("session blob segment count out of range")
    } else if is_reserved_root_segment(segs[0]) {
        Some("session blob first segment is reserved")
    } else {
        segs.into_iter().find_map(validate_segment)
    };
    bad.map_or(Ok(()), |r| Err(err(r)))
}
fn unsupported<'a, T: Send + 'a>(operation: &'static str) -> StoreFut<'a, T> {
    ready_err(SessionStoreError::Unsupported { operation })
}
fn ready_err<'a, T: Send + 'a>(err: SessionStoreError) -> StoreFut<'a, T> {
    Box::pin(std::future::ready(Err(err)))
}
