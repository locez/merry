//! Validated multi-segment binary blob keys and prefixes for [`crate::SessionStore`].

use super::SessionStoreError;
use std::{fmt, path::PathBuf};

/// Maximum UTF-8 byte length of a [`SessionBlobKey`] or [`SessionBlobPrefix`].
const MAX_SESSION_BLOB_KEY_BYTES: usize = 256;

/// Validated multi-segment relative blob key within a session, e.g.:
/// - `"images/<sha256>.png"`
/// - `"archive/seg_0001.jsonl"`, `"archive/seg_0001.md"`, `"archive/INDEX.md"`
/// - Future arbitrary binaries: `"blobs/<sha256>"`, `"media/<sha256>.ogg"`
///
/// Invariants enforced at construction:
/// - UTF-8, `1..=256` bytes, forward-slash `/` separated, `2..=4` segments.
/// - Each segment is non-empty, ASCII `[A-Za-z0-9._-]`, never `.` or `..`,
///   never starts with `.`, and never ends with `.` (Windows path safety).
/// - The first segment must not match reserved session root entries (ASCII
///   case-insensitive for macOS/Windows): `"subagents"`, `"journal.jsonl"`, `"meta.json"`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionBlobKey(String);

impl SessionBlobKey {
    /// Validates and constructs a [`SessionBlobKey`].
    pub fn new(key: impl Into<String>) -> Result<Self, SessionStoreError> {
        let key = key.into();
        if key.is_empty() || key.len() > MAX_SESSION_BLOB_KEY_BYTES {
            return Err(invalid_blob_path(
                key,
                "session blob key must be 1..=256 bytes",
            ));
        }
        let segments = key.split('/').collect::<Vec<_>>();
        if !(2..=4).contains(&segments.len()) {
            return Err(invalid_blob_path(
                key,
                "session blob key must have 2..=4 '/'-separated segments",
            ));
        }
        if is_reserved_root_segment(segments[0]) {
            return Err(invalid_blob_path(
                key,
                "session blob key first segment is reserved",
            ));
        }
        for segment in &segments {
            if let Err(reason) = validate_segment(segment) {
                return Err(invalid_blob_path(key, reason));
            }
        }
        Ok(Self(key))
    }

    /// Borrows the validated key string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes this key and returns the underlying string.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }

    /// Iterates the validated `'/'`-separated path segments.
    pub(crate) fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }
}

impl AsRef<str> for SessionBlobKey {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for SessionBlobKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated directory-segment prefix filter for [`crate::SessionStore::list_blobs`],
/// e.g. `""` (all blobs), `"images/"`, `"archive/"`, `"media/"`.
///
/// Invariants enforced at construction:
/// - Either `""` (empty, matching all session blobs) or `1..=3` validated segments
///   separated by `'/'` and always terminated with `'/'`.
/// - The first segment must not match reserved session root entries (ASCII
///   case-insensitive): `"subagents"`, `"journal.jsonl"`, `"meta.json"`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionBlobPrefix(String);

impl SessionBlobPrefix {
    /// Returns the empty prefix matching all blobs in a session.
    #[must_use]
    pub const fn all() -> Self {
        Self(String::new())
    }

    /// Validates and constructs a [`SessionBlobPrefix`].
    pub fn new(prefix: impl Into<String>) -> Result<Self, SessionStoreError> {
        let prefix = prefix.into();
        if prefix.is_empty() {
            return Ok(Self(prefix));
        }
        if prefix.len() > MAX_SESSION_BLOB_KEY_BYTES {
            return Err(invalid_blob_path(
                prefix,
                "session blob prefix must be at most 256 bytes",
            ));
        }
        let Some(trimmed) = prefix.strip_suffix('/') else {
            return Err(invalid_blob_path(
                prefix,
                "non-empty session blob prefix must end with '/'",
            ));
        };
        let segments = trimmed.split('/').collect::<Vec<_>>();
        if !(1..=3).contains(&segments.len()) {
            return Err(invalid_blob_path(
                prefix,
                "non-empty session blob prefix must have 1..=3 '/'-separated segments",
            ));
        }
        if is_reserved_root_segment(segments[0]) {
            return Err(invalid_blob_path(
                prefix,
                "session blob prefix first segment is reserved",
            ));
        }
        for segment in &segments {
            if let Err(reason) = validate_segment(segment) {
                return Err(invalid_blob_path(prefix, reason));
            }
        }
        Ok(Self(prefix))
    }

    /// Borrows the validated prefix string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Reports whether `key` starts with this directory-segment prefix.
    #[must_use]
    pub fn matches(&self, key: &SessionBlobKey) -> bool {
        key.as_str().starts_with(self.0.as_str())
    }

    /// Iterates the non-empty directory segments of this prefix (empty for `""`).
    pub(crate) fn segments(&self) -> impl Iterator<Item = &str> {
        self.0
            .strip_suffix('/')
            .into_iter()
            .flat_map(|trimmed| trimmed.split('/'))
    }
}

impl Default for SessionBlobPrefix {
    fn default() -> Self {
        Self::all()
    }
}

impl AsRef<str> for SessionBlobPrefix {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for SessionBlobPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Metadata for one stored session blob returned by [`crate::SessionStore::list_blobs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionBlobEntry {
    /// Full validated blob key (e.g. `"archive/seg_0001.jsonl"`), directly usable
    /// in [`crate::SessionStore::get_blob`] and [`crate::SessionStore::delete_blob`].
    pub key: SessionBlobKey,
    /// Exact payload length in bytes.
    pub size_bytes: u64,
}

pub(crate) fn is_reserved_root_segment(segment: &str) -> bool {
    segment.eq_ignore_ascii_case("subagents")
        || segment.eq_ignore_ascii_case("journal.jsonl")
        || segment.eq_ignore_ascii_case("meta.json")
}

pub(crate) fn validate_segment(segment: &str) -> Result<(), &'static str> {
    if segment.is_empty() {
        return Err("session blob segment must not be empty");
    }
    if segment == "." || segment == ".." {
        return Err("session blob segment must not be '.' or '..'");
    }
    if segment.starts_with('.') {
        return Err("session blob segment must not start with '.'");
    }
    if segment.ends_with('.') {
        return Err("session blob segment must not end with '.'");
    }
    if !segment
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err("session blob segment may only contain ASCII [A-Za-z0-9._-]");
    }
    Ok(())
}

fn invalid_blob_path(raw: String, reason: &'static str) -> SessionStoreError {
    SessionStoreError::InvalidPath {
        path: PathBuf::from(raw),
        reason,
    }
}
