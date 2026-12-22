//! Backend-agnostic session storage protocol and built-in stores.

mod blob;
mod error;
mod file;
mod file_blobs;
mod memory;
mod search;
mod r#trait;

#[cfg(test)]
mod tests;

pub use self::{
    blob::{SessionBlobEntry, SessionBlobKey, SessionBlobPrefix},
    error::SessionStoreError,
    file::FileSessionStore,
    memory::InMemorySessionStore,
    r#trait::{
        IntoSessionStore, SessionReservation, SessionReservationGuard, SessionStore,
        SessionStoreFuture,
    },
};
pub use crate::session::{SessionPreview, SessionPreviewMessage, SessionPreviewRole};

#[cfg(test)]
pub(crate) use self::file::sessions_dir_from_env;

pub(crate) const JOURNAL_FILE_NAME: &str = "journal.jsonl";
pub(super) const SESSION_LOCK_FILE_NAME: &str = ".session.lock";

#[cfg(test)]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
#[cfg(test)]
use tokio::sync::Notify;

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct SessionStoreStagePause {
    inner: Arc<SessionStoreStagePauseInner>,
}

#[cfg(test)]
#[derive(Debug)]
struct SessionStoreStagePauseInner {
    claimed: AtomicBool,
    staged: Notify,
    resume: Notify,
}

#[cfg(test)]
impl SessionStoreStagePause {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(SessionStoreStagePauseInner {
                claimed: AtomicBool::new(false),
                staged: Notify::new(),
                resume: Notify::new(),
            }),
        }
    }

    pub(crate) async fn wait_until_staged(&self) {
        self.inner.staged.notified().await;
    }

    pub(crate) fn resume(&self) {
        self.inner.resume.notify_one();
    }

    pub(crate) async fn pause_once(&self) {
        if self.inner.claimed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.inner.staged.notify_one();
        self.inner.resume.notified().await;
    }
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct SessionStoreCommitPause {
    inner: Arc<SessionStoreCommitPauseInner>,
}

#[cfg(test)]
#[derive(Debug)]
struct SessionStoreCommitPauseInner {
    claimed: AtomicBool,
    committed: Notify,
    resume: Notify,
}

#[cfg(test)]
impl SessionStoreCommitPause {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(SessionStoreCommitPauseInner {
                claimed: AtomicBool::new(false),
                committed: Notify::new(),
                resume: Notify::new(),
            }),
        }
    }

    pub(crate) async fn wait_until_committed(&self) {
        self.inner.committed.notified().await;
    }

    pub(crate) fn resume(&self) {
        self.inner.resume.notify_one();
    }

    pub(crate) async fn pause_once(&self) {
        if self.inner.claimed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.inner.committed.notify_one();
        self.inner.resume.notified().await;
    }
}
