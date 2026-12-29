use self::protocol::StoreFut;
type StoreResult<T = ()> = Result<T, SessionStoreError>;
pub use self::{
    memory::InMemorySessionStore,
    protocol::{
        IntoSessionStore, SessionBlobEntry, SessionBlobKey, SessionBlobPrefix, SessionReservation,
        SessionReservationGuard, SessionStore, SessionStoreFuture,
    },
};
pub use crate::session::{SessionPreview, SessionPreviewMessage, SessionPreviewRole};
use merry_core::SessionId;
use std::{
    env,
    ffi::OsStr,
    fs::{File, OpenOptions as StdOpenOptions},
    path::{Path, PathBuf},
    sync::Arc,
};
use thiserror::Error;
use tokio::{fs::OpenOptions, io::AsyncWriteExt, sync::Mutex};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub(crate) const JOURNAL_FILE_NAME: &str = "journal.jsonl";

const SESSION_LOCK_FILE_NAME: &str = ".session.lock";

#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
use tokio::sync::Notify;

#[derive(Debug, Error)]
pub enum SessionStoreError {
    #[error("could not resolve XDG data home: HOME is not set to an absolute path")]
    StateHomeUnavailable,
    #[error("session store path {path} is invalid: {reason}")]
    InvalidPath { path: PathBuf, reason: &'static str },
    #[error("session store IO error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("session state JSON error{}: {source}", format_optional_path(path))]
    Json {
        path: Option<PathBuf>,
        #[source]
        source: serde_json::Error,
    },
    #[error("session {session_id} was not found{}", format_optional_path(path))]
    SessionNotFound {
        session_id: SessionId,
        path: Option<PathBuf>,
    },
    #[error(
        "unsupported session journal format version {actual}{} (expected {expected}); start a new session or remove this session",
        format_optional_path(path)
    )]
    UnsupportedFormatVersion {
        path: Option<PathBuf>,
        actual: u32,
        expected: u32,
    },
    #[error(
        "session document{} id {actual} does not match requested session {requested}",
        format_optional_path(path)
    )]
    SessionIdMismatch {
        path: Option<PathBuf>,
        requested: SessionId,
        actual: SessionId,
    },
    #[error("session {session_id} is already reserved by another run")]
    SessionAlreadyReserved { session_id: SessionId },
    #[error(
        "session store does not support exclusive session locking; disable session_lock or implement reserve_session"
    )]
    LockUnsupported,
    #[error(
        "session {session_id} requires asynchronous session locking; call open() instead of build(), or disable session_lock"
    )]
    AsyncLockRequired { session_id: SessionId },
    #[error("session store does not support operation '{operation}'")]
    Unsupported { operation: &'static str },
    #[error("session store backend error: {message}")]
    Backend {
        message: String,
        retryable: bool,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
    #[error("session commit landed at {path}, but parent directory sync failed: {source}")]
    CommittedButNotSynced {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "session {session_id} has {pending_count} pending tool calls and cannot be saved at an incomplete tool boundary"
    )]
    UnsafePendingToolCalls {
        session_id: SessionId,
        pending_count: usize,
    },
    #[error("session document{} is invalid: {reason}", format_optional_path(path))]
    InvalidDocument {
        path: Option<PathBuf>,
        reason: &'static str,
    },
}

impl From<serde_json::Error> for SessionStoreError {
    fn from(source: serde_json::Error) -> Self {
        Self::Json { path: None, source }
    }
}

impl SessionStoreError {
    /// Constructs a non-retryable custom backend error.
    #[must_use]
    pub fn backend(message: impl Into<String>) -> Self {
        Self::new_backend(message, false)
    }

    /// Constructs a retryable custom backend error (e.g. transient network failure).
    #[must_use]
    pub fn backend_retryable(message: impl Into<String>) -> Self {
        Self::new_backend(message, true)
    }

    fn new_backend(message: impl Into<String>, retryable: bool) -> Self {
        Self::Backend {
            message: message.into(),
            retryable,
            source: None,
        }
    }

    pub(crate) fn with_optional_path(self, file_path: Option<&Path>) -> Self {
        match file_path {
            Some(path) => self.with_path(path),
            None => self,
        }
    }

    pub(crate) fn with_path(mut self, file_path: &Path) -> Self {
        match &mut self {
            Self::Json { path, .. }
            | Self::SessionNotFound { path, .. }
            | Self::UnsupportedFormatVersion { path, .. }
            | Self::SessionIdMismatch { path, .. }
            | Self::InvalidDocument { path, .. }
                if path.is_none() =>
            {
                *path = Some(file_path.to_path_buf());
            }
            _ => {}
        }
        self
    }
}

fn format_optional_path(path: &Option<PathBuf>) -> String {
    path.as_ref()
        .map_or_else(String::new, |p| format!(" at {}", p.display()))
}

/// File-backed session storage. Durable session facts append directly to `journal.jsonl`.
///
/// Store clones share an in-process append lock so runtime savepoints,
/// compaction, and plan updates cannot interleave bytes or write duplicate
/// headers. Callers that create or resume a live run should also hold a
/// [`SessionReservation`] for cross-process exclusion.
#[derive(Debug, Clone)]
pub struct FileSessionStore {
    sessions_dir: PathBuf,
    write_lock: Arc<Mutex<()>>,
    search_index_enabled: bool,
    #[cfg(test)]
    commit_pause: Option<SessionStoreCommitPause>,
    #[cfg(test)]
    fail_commit: bool,
    #[cfg(test)]
    fail_directory_sync: bool,
}

#[derive(Debug)]
struct FileSessionReservationGuard {
    lock_file: Option<File>,
    session_dir: PathBuf,
}

impl SessionReservationGuard for FileSessionReservationGuard {
    fn release(mut self: Box<Self>) -> SessionStoreFuture<'static, ()> {
        let session_dir = self.session_dir.clone();
        let lock_file = self.lock_file.take();
        Box::pin(FileSessionStore::release_empty_session_dir(
            session_dir,
            lock_file,
        ))
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
struct PauseLatch {
    claimed: AtomicBool,
    reached: Notify,
    resume: Notify,
}

#[cfg(test)]
impl PauseLatch {
    async fn pause_once(&self) {
        if !self.claimed.swap(true, Ordering::AcqRel) {
            self.reached.notify_one();
            self.resume.notified().await;
        }
    }
}

#[cfg(test)]
macro_rules! pause_handle {
    ($name:ident, $wait:ident) => {
        #[derive(Debug, Clone)]
        pub(crate) struct $name(Arc<PauseLatch>);
        impl $name {
            pub(crate) fn new() -> Self {
                Self(Arc::default())
            }
            pub(crate) async fn $wait(&self) {
                self.0.reached.notified().await;
            }
            pub(crate) fn resume(&self) {
                self.0.resume.notify_one();
            }
            pub(crate) async fn pause_once(&self) {
                self.0.pause_once().await;
            }
        }
    };
}
#[cfg(test)]
pause_handle!(SessionStoreStagePause, wait_until_staged);
#[cfg(test)]
pause_handle!(SessionStoreCommitPause, wait_until_committed);

impl FileSessionStore {
    pub fn default_sessions_dir() -> Result<PathBuf, SessionStoreError> {
        use merry_core::host_paths::{platform_data_base, user_home_dir};
        let home = user_home_dir().ok_or(SessionStoreError::StateHomeUnavailable)?;
        let xdg = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let local = env::var_os("LOCALAPPDATA").map(PathBuf::from);
        Ok(platform_data_base(&home, xdg.as_deref(), local.as_deref())
            .join("merry")
            .join("sessions"))
    }

    pub fn default_store() -> Result<Self, SessionStoreError> {
        Ok(Self::new(Self::default_sessions_dir()?))
    }

    /// Creates a store rooted at a directory.
    ///
    /// Each session is stored below `<root>/<session_id>/journal.jsonl`.
    #[must_use]
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            sessions_dir: root.as_ref().to_path_buf(),
            write_lock: Arc::new(Mutex::new(())),
            search_index_enabled: true,
            #[cfg(test)]
            commit_pause: None,
            #[cfg(test)]
            fail_commit: false,
            #[cfg(test)]
            fail_directory_sync: false,
        }
    }

    #[must_use]
    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// Returns a child-scoped session store rooted at `<sessions_dir>/<parent_id>/subagents`.
    ///
    /// Storing child journals under a nested `subagents/` directory keeps them
    /// durably paired with the parent session without polluting top-level
    /// session discovery listings. Full-text search indexing is disabled on
    /// subagent stores so concurrent child saves do not contend on an unused
    /// `session_search.sqlite`.
    #[must_use]
    pub fn subagents_store(&self, parent_session_id: &SessionId) -> Self {
        let mut store = Self::new(self.session_dir(parent_session_id).join("subagents"));
        store.search_index_enabled = false;
        store
    }

    /// Synchronously reserves exclusive write ownership of a session id until
    /// the returned guard is dropped.
    ///
    /// Uses a non-blocking OS file lock (`try_lock`), so this returns
    /// [`SessionStoreError::SessionAlreadyReserved`] immediately when another
    /// live handle already holds the lock.
    pub fn try_reserve_session(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionReservation, SessionStoreError> {
        let session_dir = self.session_dir(session_id);
        std::fs::create_dir_all(&session_dir)
            .map_err(|source| io_error(session_dir.clone(), source))?;
        let lock_path = session_dir.join(SESSION_LOCK_FILE_NAME);
        let io = |source| io_error(lock_path.clone(), source);
        let mut options = StdOpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(&lock_path).map_err(io)?;
        #[cfg(unix)]
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(io)?;
        match file.try_lock() {
            Ok(()) => Ok(SessionReservation::new(FileSessionReservationGuard {
                lock_file: Some(file),
                session_dir,
            })),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(SessionStoreError::SessionAlreadyReserved {
                    session_id: session_id.clone(),
                })
            }
            Err(std::fs::TryLockError::Error(source)) => Err(io(source)),
        }
    }

    /// Reserves exclusive write ownership of a session id until the returned
    /// guard is dropped.
    ///
    /// The lock is acquired before callers inspect or write `journal.jsonl`, so
    /// independent runs cannot both pass a check-then-save collision window.
    /// The lock file is intentionally retained as an empty per-session inode;
    /// it is not session state and is ignored by session discovery.
    pub async fn reserve_session(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionReservation, SessionStoreError> {
        let (store, session_id) = (self.clone(), session_id.clone());
        let lock_path = self.session_dir(&session_id).join(SESSION_LOCK_FILE_NAME);
        run_blocking(lock_path, "session reservation", move || {
            store.try_reserve_session(&session_id)
        })
        .await
    }

    async fn release_empty_session_dir(session_dir: PathBuf, lock_file: Option<File>) {
        let Ok(mut entries) = tokio::fs::read_dir(&session_dir).await else {
            return drop(lock_file);
        };
        let mut has_other = false;
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_name() != OsStr::new(SESSION_LOCK_FILE_NAME) {
                has_other = true;
                break;
            }
        }
        // Drop OS lock handle before removing `.session.lock` and empty dir (Windows safety).
        drop(lock_file);
        if !has_other {
            let _ = tokio::fs::remove_file(session_dir.join(SESSION_LOCK_FILE_NAME)).await;
            let _ = tokio::fs::remove_dir(&session_dir).await;
        }
    }

    /// Reports whether another live handle currently holds the exclusive OS lock
    /// for `session_id` without creating directories or lock files.
    pub async fn is_session_reserved(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, SessionStoreError> {
        let lock_path = self.session_dir(session_id).join(SESSION_LOCK_FILE_NAME);
        let probe_path = lock_path.clone();
        run_blocking(lock_path, "session lock probe", move || {
            probe_session_lock(&probe_path)
        })
        .await
    }

    /// Loads a lightweight read-only conversation preview from `journal.jsonl`.
    ///
    /// Offloads bounded file IO (up to 16 MiB) and JSONL parsing to a blocking
    /// worker thread; journals larger than the cap preview only the leading
    /// prefix so memory and CPU stay bounded. Returns `compatible = false` with
    /// empty messages when the session has no compatible journal (for example,
    /// a missing journal or an unsupported format version) instead of
    /// failing the picker UI.
    pub async fn load_session_preview(
        &self,
        session_id: &SessionId,
        max_messages: usize,
    ) -> Result<SessionPreview, SessionStoreError> {
        const MAX_PREVIEW_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;
        let path = self.journal_path(session_id);
        let (read_path, session_id) = (path.clone(), session_id.clone());
        run_blocking(path, "session preview", move || {
            let incompatible = || {
                Ok(SessionPreview {
                    turn_count: 0,
                    messages: Vec::new(),
                    compatible: false,
                })
            };
            let file = match File::open(&read_path) {
                Ok(file) => file,
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                    return incompatible();
                }
                Err(source) => return Err(io_error(read_path, source)),
            };
            use crate::session::extract_session_preview;
            use std::io::Read;
            let mut bytes = Vec::new();
            file.take(MAX_PREVIEW_JOURNAL_BYTES)
                .read_to_end(&mut bytes)
                .map_err(|source| io_error(read_path.clone(), source))?;
            match extract_session_preview(&bytes, &session_id, Some(&read_path), max_messages) {
                Ok(preview) => Ok(preview),
                Err(
                    SessionStoreError::UnsupportedFormatVersion { .. }
                    | SessionStoreError::SessionIdMismatch { .. }
                    | SessionStoreError::InvalidDocument { .. }
                    | SessionStoreError::Json { .. },
                ) => incompatible(),
                Err(other) => Err(other),
            }
        })
        .await
    }

    /// Deletes a persisted session directory and its search index entry after
    /// verifying that no live handle holds the session's exclusive OS lock.
    ///
    /// Fails closed with [`SessionStoreError::SessionAlreadyReserved`] when
    /// another window or process currently has the session open.
    pub async fn delete_session(&self, session_id: &SessionId) -> Result<(), SessionStoreError> {
        let _guard = self.write_lock.lock().await;
        let session_dir = self.session_dir(session_id);
        if !tokio::fs::try_exists(&session_dir)
            .await
            .map_err(|source| io_error(session_dir.clone(), source))?
        {
            self.delete_session_search_entry(session_id).await;
            return Ok(());
        }
        if self.is_session_reserved(session_id).await? {
            return Err(SessionStoreError::SessionAlreadyReserved {
                session_id: session_id.clone(),
            });
        }
        if let Err(source) = tokio::fs::remove_dir_all(&session_dir).await
            && source.kind() != std::io::ErrorKind::NotFound
        {
            return Err(io_error(session_dir, source));
        }
        self.delete_session_search_entry(session_id).await;
        Ok(())
    }

    /// Reports whether this store already holds committed state for a session id.
    ///
    /// Saving appends `journal.jsonl`, so a new run that reuses an id would
    /// mix its transcript into an existing session. Callers that start a
    /// session check this first and refuse the id.
    pub async fn contains_session(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, SessionStoreError> {
        let path = self.journal_path(session_id);
        tokio::fs::try_exists(&path)
            .await
            .map_err(|source| io_error(path, source))
    }

    /// Returns the directory containing durable state and archive files for `session_id`.
    #[must_use]
    pub fn session_dir(&self, session_id: &SessionId) -> PathBuf {
        self.sessions_dir.join(session_id.as_str())
    }

    pub(crate) fn journal_path(&self, session_id: &SessionId) -> PathBuf {
        self.session_dir(session_id).join(JOURNAL_FILE_NAME)
    }

    #[cfg(test)]
    pub(crate) async fn overwrite_journal_bytes(
        &self,
        id: &SessionId,
        bytes: &[u8],
    ) -> StoreResult {
        let dir = self.session_dir(id);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|s| io_error(dir, s))?;
        let path = self.journal_path(id);
        let _guard = self.write_lock.lock().await;
        tokio::fs::write(&path, bytes)
            .await
            .map_err(|s| io_error(path, s))
    }

    #[cfg(test)]
    pub(crate) async fn write_state_bytes(&self, id: &SessionId, bytes: &[u8]) -> StoreResult {
        self.overwrite_journal_bytes(id, bytes).await
    }

    #[cfg(test)]
    pub(crate) async fn read_journal_bytes(&self, id: &SessionId) -> StoreResult<Vec<u8>> {
        let path = self.journal_path(id);
        tokio::fs::read(&path).await.map_err(|s| io_error(path, s))
    }

    /// Truncates an incomplete trailing line after a crash so the next append
    /// starts cleanly on a new line instead of gluing onto torn bytes.
    pub(crate) async fn truncate_journal_tail(
        &self,
        id: &SessionId,
        valid_len: u64,
    ) -> StoreResult {
        let path = self.journal_path(id);
        let io = |source| io_error(path.clone(), source);
        let _guard = self.write_lock.lock().await;
        let file = match OpenOptions::new().write(true).open(&path).await {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(source) => return Err(io(source)),
        };
        if file.metadata().await.map_err(io)?.len() > valid_len {
            file.set_len(valid_len).await.map_err(io)?;
            file.sync_all().await.map_err(io)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn read_state_bytes(&self, id: &SessionId) -> StoreResult<Vec<u8>> {
        self.read_journal_bytes(id).await
    }

    async fn write_journal(
        &self,
        id: &SessionId,
        header: Option<&[u8]>,
        data: &[u8],
    ) -> StoreResult {
        if header.is_some() && data.is_empty() {
            return Ok(());
        }
        let dir = self.session_dir(id);
        let final_path = dir.join(JOURNAL_FILE_NAME);
        #[cfg(test)]
        if self.fail_commit {
            return Err(io_error(
                final_path,
                std::io::Error::other("injected session store commit failure"),
            ));
        }
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|s| io_error(dir, s))?;
        let created = {
            let _guard = self.write_lock.lock().await;
            match header {
                Some(header) => append_journal_bytes(&final_path, header, data).await?,
                None => {
                    file_blobs::atomic_write_file(&final_path, data).await?;
                    true
                }
            }
        };
        #[cfg(test)]
        if let Some(pause) = &self.commit_pause {
            pause.pause_once().await;
        }
        #[cfg(test)]
        if self.fail_directory_sync {
            return Err(SessionStoreError::CommittedButNotSynced {
                path: final_path.parent().unwrap_or(&final_path).to_path_buf(),
                source: std::io::Error::other("injected session directory sync failure"),
            });
        }
        if created {
            sync_parent_directory(&final_path).await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn with_commit_pause_for_tests(mut self, pause: SessionStoreCommitPause) -> Self {
        self.commit_pause = Some(pause);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_commit_failure_for_tests(mut self) -> Self {
        self.fail_commit = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_directory_sync_failure_for_tests(mut self) -> Self {
        self.fail_directory_sync = true;
        self
    }
}

#[cfg(test)]
pub(crate) fn sessions_dir_from_env(
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
) -> StoreResult<PathBuf> {
    let home = home
        .filter(|v| !v.is_empty())
        .map(Path::new)
        .ok_or(SessionStoreError::StateHomeUnavailable)?;
    Ok(
        merry_core::host_paths::platform_data_base(home, xdg.map(Path::new), None)
            .join("merry")
            .join("sessions"),
    )
}

fn probe_session_lock(lock_path: &Path) -> StoreResult<bool> {
    let mut options = StdOpenOptions::new();
    options.read(true).write(true);
    let file = match options.open(lock_path) {
        Ok(file) => file,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(io_error(lock_path.to_path_buf(), source)),
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(source)) => Err(io_error(lock_path.to_path_buf(), source)),
    }
}

/// Appends one commit directly to `journal.jsonl`, prepending the header line
/// atomically when the file is empty. Returns `true` when the journal started
/// empty so the caller can sync the parent directory once.
async fn append_journal_bytes(
    final_path: &Path,
    header_bytes: &[u8],
    commit_bytes: &[u8],
) -> Result<bool, SessionStoreError> {
    let io = |source| io_error(final_path.to_path_buf(), source);
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(final_path).await.map_err(io)?;
    let empty = file.metadata().await.map_err(io)?.len() == 0;
    if empty && !header_bytes.is_empty() {
        file.write_all(header_bytes).await.map_err(io)?;
    }
    if !commit_bytes.is_empty() {
        file.write_all(commit_bytes).await.map_err(io)?;
    }
    file.sync_all().await.map_err(io)?;
    Ok(empty)
}

#[cfg(unix)]
async fn sync_parent_directory(path: &Path) -> Result<(), SessionStoreError> {
    let parent = path
        .parent()
        .ok_or_else(|| SessionStoreError::InvalidPath {
            path: path.to_path_buf(),
            reason: "session state path has no parent directory",
        })?;
    let sync_err = |source| SessionStoreError::CommittedButNotSynced {
        path: parent.to_path_buf(),
        source,
    };
    let directory = tokio::fs::File::open(parent).await.map_err(sync_err)?;
    directory.sync_all().await.map_err(sync_err)
}

#[cfg(not(unix))]
async fn sync_parent_directory(_path: &Path) -> Result<(), SessionStoreError> {
    Ok(())
}

macro_rules! fwd_blob {
    ($f:ident($($a:ident: $t:ty),*) -> $r:ty) => {
        fn $f<'a>(&'a self, id: &'a SessionId $(, $a: $t)*) -> StoreFut<'a, $r> {
            Box::pin(file_blobs::$f(&self.sessions_dir, id $(, $a)*))
        }
    };
}

impl SessionStore for FileSessionStore {
    fn read_journal<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a, Option<Vec<u8>>> {
        let path = self.journal_path(id);
        Box::pin(async move {
            match tokio::fs::read(&path).await {
                Ok(bytes) => Ok(Some(bytes)),
                Err(s) if s.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(s) => Err(io_error(path, s)),
            }
        })
    }
    fn append_journal<'a>(&'a self, id: &'a SessionId, h: &'a [u8], c: &'a [u8]) -> StoreFut<'a> {
        Box::pin(self.write_journal(id, Some(h), c))
    }
    fn replace_journal<'a>(&'a self, id: &'a SessionId, data: &'a [u8]) -> StoreFut<'a> {
        Box::pin(self.write_journal(id, None, data))
    }
    fn delete_session<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a> {
        Box::pin(Self::delete_session(self, id))
    }
    fn contains_session<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a, bool> {
        Box::pin(Self::contains_session(self, id))
    }
    fn supports_blobs(&self) -> bool {
        true
    }
    fwd_blob!(put_blob(k: &'a SessionBlobKey, d: &'a [u8]) -> ());
    fwd_blob!(get_blob(k: &'a SessionBlobKey) -> Option<Vec<u8>>);
    fwd_blob!(list_blobs(p: &'a SessionBlobPrefix) -> Vec<SessionBlobEntry>);
    fwd_blob!(delete_blob(k: &'a SessionBlobKey) -> ());
    fn reserve_session<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a, SessionReservation> {
        Box::pin(Self::reserve_session(self, id))
    }
    fn is_session_reserved<'a>(&'a self, id: &'a SessionId) -> StoreFut<'a, bool> {
        Box::pin(Self::is_session_reserved(self, id))
    }
    fn try_reserve_session_sync(
        &self,
        id: &SessionId,
    ) -> Option<Result<SessionReservation, SessionStoreError>> {
        Some(self.try_reserve_session(id))
    }
    fn truncate_journal_tail<'a>(&'a self, id: &'a SessionId, valid_len: u64) -> StoreFut<'a> {
        Box::pin(Self::truncate_journal_tail(self, id, valid_len))
    }
    fn store_identity(&self) -> Option<String> {
        Some(format!("file:{}", self.sessions_dir.display()))
    }
    fn subagents_store(&self, parent_session_id: &SessionId) -> Option<Arc<dyn SessionStore>> {
        Some(Arc::new(Self::subagents_store(self, parent_session_id)))
    }
    fn local_archive_dir(&self, session_id: &SessionId) -> Option<PathBuf> {
        Some(self.session_dir(session_id).join("archive"))
    }
    fn media_blobs(&self) -> Option<Arc<dyn crate::MediaBlobStore>> {
        Some(Arc::new(file_blobs::FileMediaBlobStore {
            sessions_dir: self.sessions_dir.clone(),
        }))
    }
    fn on_user_text_committed<'a>(
        &'a self,
        id: &'a SessionId,
        text: &'a str,
    ) -> SessionStoreFuture<'a, ()> {
        if !self.search_index_enabled {
            return Box::pin(std::future::ready(()));
        }
        let update = search::SessionSearchUpdate {
            sessions_dir: self.sessions_dir.clone(),
            session_id: id.clone(),
            user_text: text.to_owned(),
        };
        Box::pin(search::upsert_user_text(update))
    }
}

async fn run_blocking<T: Send + 'static>(
    path: PathBuf,
    label: &str,
    work: impl FnOnce() -> Result<T, SessionStoreError> + Send + 'static,
) -> Result<T, SessionStoreError> {
    tokio::task::spawn_blocking(work).await.map_err(|source| {
        io_error(
            path,
            std::io::Error::other(format!("{label} task failed: {source}")),
        )
    })?
}

fn io_error(path: PathBuf, source: std::io::Error) -> SessionStoreError {
    SessionStoreError::Io { path, source }
}

mod file_blobs;
mod memory;
mod protocol;
mod search;

#[cfg(test)]
mod tests;
