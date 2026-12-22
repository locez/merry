//! Local filesystem [`SessionStore`] backed by `<sessions_dir>/<session_id>/journal.jsonl`.

use super::{
    JOURNAL_FILE_NAME, SESSION_LOCK_FILE_NAME, SessionBlobEntry, SessionBlobKey, SessionBlobPrefix,
    SessionPreview, SessionReservation, SessionReservationGuard, SessionStore, SessionStoreError,
    SessionStoreFuture, file_blobs, search,
};
use merry_core::SessionId;
use std::{
    env,
    ffi::OsStr,
    fs::{File, OpenOptions as StdOpenOptions},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{fs::OpenOptions, io::AsyncWriteExt, sync::Mutex};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[cfg(test)]
use super::SessionStoreCommitPause;

/// File-backed session storage. Durable session facts append directly to `journal.jsonl`.
///
/// Store clones share an in-process write lock so runtime savepoints and
/// compaction rotations cannot interleave bytes or write duplicate headers.
/// Callers that create or resume a live run should also hold a
/// [`SessionReservation`] for cross-process exclusion.
#[derive(Debug, Clone)]
pub struct FileSessionStore {
    pub(super) sessions_dir: PathBuf,
    write_lock: Arc<Mutex<()>>,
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
        Box::pin(async move {
            let session_dir = self.session_dir.clone();
            let mut has_other_entries = false;
            match tokio::fs::read_dir(&session_dir).await {
                Ok(mut entries) => {
                    while let Ok(Some(entry)) = entries.next_entry().await {
                        if entry.file_name() != OsStr::new(SESSION_LOCK_FILE_NAME) {
                            has_other_entries = true;
                            break;
                        }
                    }
                }
                Err(_) => {
                    self.lock_file.take();
                    return;
                }
            }
            // Drop the OS lock handle before removing `.session.lock` and the empty dir
            // (required on Windows where open handles block file deletion).
            self.lock_file.take();
            if has_other_entries {
                return;
            }
            let _ = tokio::fs::remove_file(session_dir.join(SESSION_LOCK_FILE_NAME)).await;
            let _ = tokio::fs::remove_dir(&session_dir).await;
        })
    }
}

impl FileSessionStore {
    pub fn default_sessions_dir() -> Result<PathBuf, SessionStoreError> {
        let Some(home) = merry_core::host_paths::user_home_dir() else {
            return Err(SessionStoreError::StateHomeUnavailable);
        };
        let xdg_data_home = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let local_appdata = env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let data_base = merry_core::host_paths::platform_data_base(
            &home,
            xdg_data_home.as_deref(),
            local_appdata.as_deref(),
        );
        Ok(data_base.join("merry").join("sessions"))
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
    #[must_use]
    pub fn subagents_store(&self, parent_session_id: &SessionId) -> Self {
        Self::new(self.session_dir(parent_session_id).join("subagents"))
    }

    /// Synchronously reserves exclusive write ownership of a session id until
    /// the returned guard is dropped or released.
    pub fn try_reserve_session(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionReservation, SessionStoreError> {
        let session_dir = self.session_dir(session_id);
        std::fs::create_dir_all(&session_dir)
            .map_err(|source| io_error(session_dir.clone(), source))?;
        let lock_path = session_dir.join(SESSION_LOCK_FILE_NAME);
        let mut options = StdOpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options
            .open(&lock_path)
            .map_err(|source| io_error(lock_path.clone(), source))?;
        #[cfg(unix)]
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|source| io_error(lock_path.clone(), source))?;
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
            Err(std::fs::TryLockError::Error(source)) => Err(io_error(lock_path, source)),
        }
    }

    /// Reserves exclusive write ownership of a session id asynchronously.
    pub async fn reserve_session(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionReservation, SessionStoreError> {
        let store = self.clone();
        let session_id = session_id.clone();
        let lock_path = self.session_dir(&session_id).join(SESSION_LOCK_FILE_NAME);
        tokio::task::spawn_blocking(move || store.try_reserve_session(&session_id))
            .await
            .map_err(|source| {
                io_error(
                    lock_path,
                    std::io::Error::other(format!("session reservation task failed: {source}")),
                )
            })?
    }

    /// Reports whether another live handle currently holds the exclusive OS lock
    /// for `session_id` without creating directories or lock files.
    pub async fn is_session_reserved(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, SessionStoreError> {
        let lock_path = self.session_dir(session_id).join(SESSION_LOCK_FILE_NAME);
        let probe_path = lock_path.clone();
        tokio::task::spawn_blocking(move || probe_session_lock(&probe_path))
            .await
            .map_err(|source| {
                io_error(
                    lock_path,
                    std::io::Error::other(format!("session lock probe task failed: {source}")),
                )
            })?
    }

    /// Loads a lightweight read-only conversation preview from `journal.jsonl`.
    pub async fn load_session_preview(
        &self,
        session_id: &SessionId,
        max_messages: usize,
    ) -> Result<SessionPreview, SessionStoreError> {
        const MAX_PREVIEW_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;
        let path = self.journal_path(session_id);
        let read_path = path.clone();
        let session_id = session_id.clone();
        tokio::task::spawn_blocking(move || {
            let file = match File::open(&read_path) {
                Ok(file) => file,
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(SessionPreview {
                        turn_count: 0,
                        messages: Vec::new(),
                        compatible: false,
                    });
                }
                Err(source) => return Err(io_error(read_path, source)),
            };
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(
                &mut std::io::Read::take(file, MAX_PREVIEW_JOURNAL_BYTES),
                &mut bytes,
            )
            .map_err(|source| io_error(read_path.clone(), source))?;
            match crate::session::extract_session_preview(
                &bytes,
                &session_id,
                Some(&read_path),
                max_messages,
            ) {
                Ok(preview) => Ok(preview),
                Err(
                    SessionStoreError::UnsupportedFormatVersion { .. }
                    | SessionStoreError::SessionIdMismatch { .. }
                    | SessionStoreError::InvalidDocument { .. }
                    | SessionStoreError::Json { .. },
                ) => Ok(SessionPreview {
                    turn_count: 0,
                    messages: Vec::new(),
                    compatible: false,
                }),
                Err(other) => Err(other),
            }
        })
        .await
        .map_err(|source| {
            io_error(
                path,
                std::io::Error::other(format!("session preview task failed: {source}")),
            )
        })?
    }

    /// Deletes a persisted session directory and its search index entry after
    /// verifying that no live handle holds the session's exclusive OS lock.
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
        let lock_path = session_dir.join(SESSION_LOCK_FILE_NAME);
        let probe_path = lock_path.clone();
        let reserved = tokio::task::spawn_blocking(move || probe_session_lock(&probe_path))
            .await
            .map_err(|source| {
                io_error(
                    lock_path,
                    std::io::Error::other(format!("session lock probe task failed: {source}")),
                )
            })??;
        if reserved {
            return Err(SessionStoreError::SessionAlreadyReserved {
                session_id: session_id.clone(),
            });
        }
        match tokio::fs::remove_dir_all(&session_dir).await {
            Ok(()) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_error(session_dir, source)),
        }
        self.delete_session_search_entry(session_id).await;
        Ok(())
    }

    /// Reports whether this store already holds committed state for a session id.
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
        session_id: &SessionId,
        bytes: &[u8],
    ) -> Result<(), SessionStoreError> {
        let session_dir = self.session_dir(session_id);
        tokio::fs::create_dir_all(&session_dir)
            .await
            .map_err(|source| io_error(session_dir, source))?;
        let path = self.journal_path(session_id);
        let _guard = self.write_lock.lock().await;
        tokio::fs::write(&path, bytes)
            .await
            .map_err(|source| io_error(path, source))
    }

    #[cfg(test)]
    pub(crate) async fn write_state_bytes(
        &self,
        session_id: &SessionId,
        bytes: &[u8],
    ) -> Result<(), SessionStoreError> {
        self.overwrite_journal_bytes(session_id, bytes).await
    }

    #[cfg(test)]
    pub(crate) async fn read_journal_bytes(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<u8>, SessionStoreError> {
        let path = self.journal_path(session_id);
        tokio::fs::read(&path)
            .await
            .map_err(|source| io_error(path, source))
    }

    #[cfg(test)]
    pub(crate) async fn read_state_bytes(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<u8>, SessionStoreError> {
        self.read_journal_bytes(session_id).await
    }

    async fn finish_journal_commit(
        &self,
        final_path: &Path,
        sync_dir: bool,
    ) -> Result<(), SessionStoreError> {
        #[cfg(test)]
        if let Some(pause) = &self.commit_pause {
            pause.pause_once().await;
        }
        #[cfg(test)]
        if self.fail_directory_sync {
            return Err(SessionStoreError::CommittedButNotSynced {
                path: final_path.parent().unwrap_or(final_path).to_path_buf(),
                source: std::io::Error::other("injected session directory sync failure"),
            });
        }
        if sync_dir {
            sync_parent_directory(final_path).await?;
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

impl SessionStore for FileSessionStore {
    fn read_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        let path = self.journal_path(session_id);
        Box::pin(async move {
            match tokio::fs::read(&path).await {
                Ok(bytes) => Ok(Some(bytes)),
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(source) => Err(io_error(path, source)),
            }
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
            let session_dir = self.session_dir(session_id);
            let final_path = session_dir.join(JOURNAL_FILE_NAME);
            #[cfg(test)]
            if self.fail_commit {
                return Err(io_error(
                    final_path,
                    std::io::Error::other("injected session store commit failure"),
                ));
            }
            tokio::fs::create_dir_all(&session_dir)
                .await
                .map_err(|source| io_error(session_dir.clone(), source))?;
            let created = {
                let _guard = self.write_lock.lock().await;
                append_journal_bytes(&final_path, header, commit).await?
            };
            self.finish_journal_commit(&final_path, created).await
        })
    }

    fn replace_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            let session_dir = self.session_dir(session_id);
            let final_path = session_dir.join(JOURNAL_FILE_NAME);
            #[cfg(test)]
            if self.fail_commit {
                return Err(io_error(
                    final_path,
                    std::io::Error::other("injected session store commit failure"),
                ));
            }
            tokio::fs::create_dir_all(&session_dir)
                .await
                .map_err(|source| io_error(session_dir, source))?;
            {
                let _guard = self.write_lock.lock().await;
                file_blobs::atomic_write_file(&final_path, data).await?;
            }
            self.finish_journal_commit(&final_path, true).await
        })
    }

    fn delete_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(Self::delete_session(self, session_id))
    }

    fn contains_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(Self::contains_session(self, session_id))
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
        Box::pin(file_blobs::put_blob(
            &self.sessions_dir,
            session_id,
            key,
            data,
        ))
    }

    fn get_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        Box::pin(file_blobs::get_blob(&self.sessions_dir, session_id, key))
    }

    fn list_blobs<'a>(
        &'a self,
        session_id: &'a SessionId,
        prefix: &'a SessionBlobPrefix,
    ) -> SessionStoreFuture<'a, Result<Vec<SessionBlobEntry>, SessionStoreError>> {
        Box::pin(file_blobs::list_blobs(
            &self.sessions_dir,
            session_id,
            prefix,
        ))
    }

    fn delete_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(file_blobs::delete_blob(&self.sessions_dir, session_id, key))
    }

    fn reserve_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<SessionReservation, SessionStoreError>> {
        Box::pin(Self::reserve_session(self, session_id))
    }

    fn is_session_reserved<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(Self::is_session_reserved(self, session_id))
    }

    fn try_reserve_session_sync(
        &self,
        session_id: &SessionId,
    ) -> Option<Result<SessionReservation, SessionStoreError>> {
        Some(self.try_reserve_session(session_id))
    }

    fn truncate_journal_tail<'a>(
        &'a self,
        session_id: &'a SessionId,
        valid_len: u64,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            let path = self.journal_path(session_id);
            let _guard = self.write_lock.lock().await;
            let file = match OpenOptions::new().write(true).open(&path).await {
                Ok(file) => file,
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(source) => return Err(io_error(path, source)),
            };
            let current_len = file
                .metadata()
                .await
                .map_err(|source| io_error(path.clone(), source))?
                .len();
            if current_len > valid_len {
                file.set_len(valid_len)
                    .await
                    .map_err(|source| io_error(path.clone(), source))?;
                file.sync_all()
                    .await
                    .map_err(|source| io_error(path, source))?;
            }
            Ok(())
        })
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

    fn on_user_text_committed<'a>(
        &'a self,
        session_id: &'a SessionId,
        user_text: &'a str,
    ) -> SessionStoreFuture<'a, ()> {
        let update = search::SessionSearchUpdate {
            sessions_dir: self.sessions_dir.clone(),
            session_id: session_id.clone(),
            user_text: user_text.to_owned(),
        };
        Box::pin(async move {
            search::upsert_user_text(update).await;
        })
    }
}

#[cfg(test)]
pub(crate) fn sessions_dir_from_env(
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, SessionStoreError> {
    let Some(home) = home.filter(|value| !value.is_empty()).map(Path::new) else {
        return Err(SessionStoreError::StateHomeUnavailable);
    };
    let data_base =
        merry_core::host_paths::platform_data_base(home, xdg_data_home.map(Path::new), None);
    Ok(data_base.join("merry").join("sessions"))
}

fn probe_session_lock(lock_path: &Path) -> Result<bool, SessionStoreError> {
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
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(final_path)
        .await
        .map_err(|source| io_error(final_path.to_path_buf(), source))?;
    let empty = file
        .metadata()
        .await
        .map_err(|source| io_error(final_path.to_path_buf(), source))?
        .len()
        == 0;
    if empty && !header_bytes.is_empty() {
        file.write_all(header_bytes)
            .await
            .map_err(|source| io_error(final_path.to_path_buf(), source))?;
    }
    if !commit_bytes.is_empty() {
        file.write_all(commit_bytes)
            .await
            .map_err(|source| io_error(final_path.to_path_buf(), source))?;
    }
    file.sync_all()
        .await
        .map_err(|source| io_error(final_path.to_path_buf(), source))?;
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
    let directory = tokio::fs::File::open(parent).await.map_err(|source| {
        SessionStoreError::CommittedButNotSynced {
            path: parent.to_path_buf(),
            source,
        }
    })?;
    directory
        .sync_all()
        .await
        .map_err(|source| SessionStoreError::CommittedButNotSynced {
            path: parent.to_path_buf(),
            source,
        })
}

#[cfg(not(unix))]
async fn sync_parent_directory(_path: &Path) -> Result<(), SessionStoreError> {
    Ok(())
}

fn io_error(path: PathBuf, source: std::io::Error) -> SessionStoreError {
    SessionStoreError::Io { path, source }
}
