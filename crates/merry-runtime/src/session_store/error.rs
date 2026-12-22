//! Backend-agnostic session store error types.

use merry_core::SessionId;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Errors raised by [`crate::SessionStore`] backends and session persistence.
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
        Self::Backend {
            message: message.into(),
            retryable: false,
            source: None,
        }
    }

    /// Constructs a retryable custom backend error (e.g. transient network failure).
    #[must_use]
    pub fn backend_retryable(message: impl Into<String>) -> Self {
        Self::Backend {
            message: message.into(),
            retryable: true,
            source: None,
        }
    }

    /// Constructs a custom backend error preserving the underlying source error.
    #[must_use]
    pub fn backend_with_source(
        message: impl Into<String>,
        retryable: bool,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Backend {
            message: message.into(),
            retryable,
            source: Some(Box::new(source)),
        }
    }

    pub(crate) fn with_optional_path(self, file_path: Option<&Path>) -> Self {
        match file_path {
            Some(path) => self.with_path(path),
            None => self,
        }
    }

    pub(crate) fn with_path(self, file_path: &Path) -> Self {
        match self {
            Self::Json { path: None, source } => Self::Json {
                path: Some(file_path.to_path_buf()),
                source,
            },
            Self::SessionNotFound {
                session_id,
                path: None,
            } => Self::SessionNotFound {
                session_id,
                path: Some(file_path.to_path_buf()),
            },
            Self::UnsupportedFormatVersion {
                path: None,
                actual,
                expected,
            } => Self::UnsupportedFormatVersion {
                path: Some(file_path.to_path_buf()),
                actual,
                expected,
            },
            Self::SessionIdMismatch {
                path: None,
                requested,
                actual,
            } => Self::SessionIdMismatch {
                path: Some(file_path.to_path_buf()),
                requested,
                actual,
            },
            Self::InvalidDocument { path: None, reason } => Self::InvalidDocument {
                path: Some(file_path.to_path_buf()),
                reason,
            },
            other => other,
        }
    }
}

fn format_optional_path(path: &Option<PathBuf>) -> String {
    match path {
        Some(path) => format!(" at {}", path.display()),
        None => String::new(),
    }
}
