//! On-disk schema, cross-process lock polling, and atomic private persistence
//! helpers for [`super::ChatGptSiwcStore`].

use crate::config::{XdgPaths, secret_file};
use merry::providers::{AuthTokenError, siwc::SiwcError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;

/// Filesystem paths owned by [`super::ChatGptSiwcStore`] inside the protected
/// `$XDG_DATA_HOME/merry/providers/` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcStorePaths {
    pub store_file: PathBuf,
    pub host_id_file: PathBuf,
    pub lock_file: PathBuf,
    pub login_lock_file: PathBuf,
}

impl SiwcStorePaths {
    /// Derives SIWC store paths from [`XdgPaths`].
    #[must_use]
    pub fn from_xdg_paths(paths: &XdgPaths) -> Self {
        Self {
            store_file: paths.chatgpt_siwc_store_file(),
            host_id_file: paths.chatgpt_siwc_host_id_file(),
            lock_file: paths.chatgpt_siwc_lock_file(),
            login_lock_file: paths.chatgpt_siwc_login_lock_file(),
        }
    }

    /// Derives SIWC store paths directly inside a providers directory.
    #[must_use]
    pub fn from_providers_dir(providers_dir: &Path) -> Self {
        Self {
            store_file: providers_dir.join("chatgpt-siwc.json"),
            host_id_file: providers_dir.join("chatgpt-siwc-host-id"),
            lock_file: providers_dir.join("chatgpt-siwc.lock"),
            login_lock_file: providers_dir.join("chatgpt-siwc.login.lock"),
        }
    }
}

/// Errors returned by [`super::ChatGptSiwcStore`] management operations.
#[derive(Debug, Error)]
pub enum SiwcStoreError {
    #[error("another ChatGPT sign-in is already in progress")]
    LoginInProgress,
    #[error("failed to acquire ChatGPT credential store lock within 60s")]
    LockTimeout,
    #[error("ChatGPT credential store is corrupt or has an unsupported version")]
    CorruptStore,
    #[error("SIWC credential store I/O error ({operation}): {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    OAuth(#[from] SiwcError),
}

/// Guard holding the non-blocking interactive login lock (`chatgpt-siwc.login.lock`).
pub struct SiwcLoginLockGuard {
    pub(super) file: Option<Arc<fs::File>>,
}

impl fmt::Debug for SiwcLoginLockGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiwcLoginLockGuard")
            .field("locked", &self.file.is_some())
            .finish()
    }
}

impl Drop for SiwcLoginLockGuard {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

/// Read-only authentication state reported by [`super::ChatGptSiwcStore::status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiwcAuthState {
    SignedIn,
    ReauthRequired,
    SignedOut,
}

/// Redacted status summary for CLI and TUI display (never contains raw tokens).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcAuthStatus {
    pub state: SiwcAuthState,
    pub registration_id: Option<String>,
    pub email: Option<String>,
    pub subject_prefix: Option<String>,
    pub client_id_prefix: Option<String>,
    pub has_plan_usage_scope: bool,
    pub expires_at_unix_secs: Option<u64>,
    pub is_expired: bool,
}

/// Outcome returned by [`super::ChatGptSiwcStore::commit_login`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcCommitOutcome {
    pub registration_id: String,
    pub email: Option<String>,
    pub subject_prefix: String,
    pub client_id_prefix: String,
    pub expires_at_unix_secs: u64,
}

/// Outcome returned by [`super::ChatGptSiwcStore::logout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcLogoutOutcome {
    pub had_session: bool,
    pub forgot_registration: bool,
    pub revocation_warning: Option<String>,
}

pub(super) const STORE_VERSION: u32 = 1;
pub(super) const DEFAULT_REGISTRATION_ID: &str = "reg_default";
pub(super) const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(50);
pub(super) const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SiwcStoreDocument {
    pub(super) version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) default_registration_id: Option<String>,
    #[serde(default)]
    pub(super) registrations: BTreeMap<String, SiwcRegistration>,
}

impl Default for SiwcStoreDocument {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            default_registration_id: None,
            registrations: BTreeMap::new(),
        }
    }
}

impl fmt::Debug for SiwcStoreDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiwcStoreDocument")
            .field("version", &self.version)
            .field("default_registration_id", &self.default_registration_id)
            .field("registration_count", &self.registrations.len())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum SiwcClientModeRecord {
    Dynamic,
    Static,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SiwcRegistration {
    pub(super) issuer: String,
    pub(super) client_id: String,
    pub(super) client_mode: SiwcClientModeRecord,
    pub(super) subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) email: Option<String>,
    pub(super) created_at_unix_secs: u64,
    pub(super) updated_at_unix_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) session: Option<SiwcSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SiwcOAuthProvenance {
    pub(super) issuer: String,
    pub(super) client_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SiwcSession {
    pub(super) authorization_id: String,
    pub(super) oauth_provenance: SiwcOAuthProvenance,
    pub(super) access_token: String,
    pub(super) refresh_token: String,
    pub(super) id_token: String,
    pub(super) expires_at_unix_secs: u64,
    pub(super) granted_scopes: Vec<String>,
    pub(super) refreshed_at_unix_secs: u64,
}

impl fmt::Debug for SiwcSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiwcSession")
            .field("authorization_id", &self.authorization_id)
            .field("oauth_provenance", &self.oauth_provenance)
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("id_token", &"<redacted>")
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .field("granted_scopes", &self.granted_scopes)
            .field("refreshed_at_unix_secs", &self.refreshed_at_unix_secs)
            .finish()
    }
}

pub(super) async fn acquire_store_lock(lock_path: &Path) -> Result<Arc<fs::File>, SiwcStoreError> {
    let path = lock_path.to_path_buf();
    let file = tokio::task::spawn_blocking(move || secret_file::open_private_lock_file_sync(&path))
        .await
        .map_err(|error| SiwcStoreError::Io {
            operation: "join open lock task",
            source: io::Error::other(error),
        })?
        .map_err(|source| SiwcStoreError::Io {
            operation: "open store lock",
            source,
        })?;
    let file = Arc::new(file);
    let deadline = tokio::time::Instant::now() + LOCK_ACQUIRE_TIMEOUT;

    loop {
        let candidate = Arc::clone(&file);
        let attempt = tokio::task::spawn_blocking(move || candidate.try_lock())
            .await
            .map_err(|error| SiwcStoreError::Io {
                operation: "join try_lock task",
                source: io::Error::other(error),
            })?;
        match attempt {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(SiwcStoreError::LockTimeout);
                }
                tokio::time::sleep(LOCK_POLL_INTERVAL).await;
            }
            Err(fs::TryLockError::Error(source)) => {
                return Err(SiwcStoreError::Io {
                    operation: "try_lock store lock",
                    source,
                });
            }
        }
    }
}

pub(super) async fn release_store_lock(file: Arc<fs::File>) {
    let _ = tokio::task::spawn_blocking(move || {
        let _ = file.unlock();
        drop(file);
    })
    .await;
}

pub(super) fn ensure_host_id_sync(path: &Path) -> Result<String, SiwcStoreError> {
    if let Ok(existing) = fs::read_to_string(path) {
        let trimmed = existing.trim();
        if is_valid_host_id(trimmed) {
            return Ok(trimmed.to_owned());
        }
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        secret_file::ensure_private_dir_sync(parent).map_err(|source| SiwcStoreError::Io {
            operation: "create providers dir",
            source,
        })?;
    }
    let generated = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    let content = format!("{generated}\n");
    match secret_file::write_new_private_file_sync(path, content.as_bytes()) {
        Ok(()) => Ok(generated),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing = fs::read_to_string(path).map_err(|source| SiwcStoreError::Io {
                operation: "read raced host_id",
                source,
            })?;
            let trimmed = existing.trim();
            if is_valid_host_id(trimmed) {
                Ok(trimmed.to_owned())
            } else {
                Err(SiwcStoreError::CorruptStore)
            }
        }
        Err(source) => Err(SiwcStoreError::Io {
            operation: "write host_id",
            source,
        }),
    }
}

fn is_valid_host_id(value: &str) -> bool {
    value
        .strip_prefix("urn:uuid:")
        .and_then(|rest| uuid::Uuid::parse_str(rest).ok())
        .is_some()
}

pub(super) fn read_document_sync(path: &Path) -> Result<SiwcStoreDocument, SiwcStoreError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SiwcStoreDocument::default());
        }
        Err(source) => {
            return Err(SiwcStoreError::Io {
                operation: "read store",
                source,
            });
        }
    };
    // Never propagate raw `serde_json::Error` text (prevents echoing secret tokens).
    let doc: SiwcStoreDocument =
        serde_json::from_slice(&bytes).map_err(|_| SiwcStoreError::CorruptStore)?;
    if doc.version != STORE_VERSION {
        return Err(SiwcStoreError::CorruptStore);
    }
    Ok(doc)
}

pub(super) fn write_document_sync(
    path: &Path,
    doc: &SiwcStoreDocument,
) -> Result<(), SiwcStoreError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        secret_file::ensure_private_dir_sync(parent).map_err(|source| SiwcStoreError::Io {
            operation: "create store dir",
            source,
        })?;
    }
    let mut bytes = serde_json::to_vec_pretty(doc).map_err(|_| SiwcStoreError::CorruptStore)?;
    bytes.push(b'\n');
    secret_file::atomic_replace_private_file_sync(path, "chatgpt-siwc.json", &bytes).map_err(
        |source| SiwcStoreError::Io {
            operation: "replace store",
            source,
        },
    )
}

pub(super) fn resolve_registration<'a>(
    doc: &'a SiwcStoreDocument,
    explicit_reg_id: Option<&str>,
) -> Option<(&'a str, &'a SiwcRegistration)> {
    if let Some(id) = explicit_reg_id {
        return doc
            .registrations
            .get_key_value(id)
            .map(|(k, v)| (k.as_str(), v));
    }
    if let Some(default_id) = doc.default_registration_id.as_deref()
        && let Some((k, v)) = doc.registrations.get_key_value(default_id)
    {
        return Some((k.as_str(), v));
    }
    doc.registrations
        .iter()
        .next()
        .map(|(k, v)| (k.as_str(), v))
}

pub(super) fn redact_prefix(value: &str, max_chars: usize) -> String {
    let prefix: String = value.chars().take(max_chars).collect();
    if value.chars().count() > max_chars {
        format!("{prefix}…")
    } else {
        prefix
    }
}

pub(super) fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(input);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub(super) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(super) fn map_store_to_auth(error: SiwcStoreError) -> AuthTokenError {
    match error {
        SiwcStoreError::CorruptStore => AuthTokenError::reauth_required(
            "ChatGPT credential store is corrupt; please sign in again",
        ),
        SiwcStoreError::OAuth(siwc) => map_siwc_to_auth(siwc),
        other => AuthTokenError::transient(other.to_string()),
    }
}

pub(super) fn map_siwc_to_auth(error: SiwcError) -> AuthTokenError {
    match error {
        SiwcError::Cancelled => AuthTokenError::Cancelled,
        SiwcError::InvalidGrant { .. }
        | SiwcError::MissingPlanUsageScope
        | SiwcError::InvalidIdToken { .. } => AuthTokenError::reauth_required(error.to_string()),
        other => AuthTokenError::transient(other.to_string()),
    }
}
