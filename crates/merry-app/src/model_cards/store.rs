//! Atomic compact disk cache for pruned model cards (`$XDG_CACHE_HOME/merry/model-cards.json`).

use super::ModelCardsError;
use merry::providers::ModelCard;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncWriteExt;

pub(super) const MODEL_CARDS_CACHE_VERSION: u32 = 1;
static CACHE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelCardsCacheDocument {
    pub(super) version: u32,
    pub(super) source_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) etag: Option<String>,
    pub(super) fetched_at_unix_ms: u128,
    #[serde(default)]
    pub(super) providers: BTreeMap<String, BTreeMap<String, ModelCard>>,
}

/// Synchronously reads and validates the cache file for `expected_source_url`.
/// Fails open (returning `None` with a debug log) on I/O, parse, version, or
/// URL mismatch so startup is never blocked or broken.
pub(super) fn load_cache_sync(
    path: &Path,
    expected_source_url: &str,
) -> Option<ModelCardsCacheDocument> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::debug!(path = %path.display(), error = %error, "ignoring unreadable model-cards cache");
            return None;
        }
    };
    parse_cache_bytes(path, &bytes, expected_source_url)
}

/// Asynchronously reads the cache file for `expected_source_url`, failing open
/// to `None` when corrupt, outdated, or bound to a different source URL.
pub(super) async fn load_cache_async(
    path: &Path,
    expected_source_url: &str,
) -> Option<ModelCardsCacheDocument> {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::debug!(path = %path.display(), error = %error, "ignoring unreadable model-cards cache");
            return None;
        }
    };
    parse_cache_bytes(path, &bytes, expected_source_url)
}

fn parse_cache_bytes(
    path: &Path,
    bytes: &[u8],
    expected_source_url: &str,
) -> Option<ModelCardsCacheDocument> {
    let doc = match serde_json::from_slice::<ModelCardsCacheDocument>(bytes) {
        Ok(doc) => doc,
        Err(error) => {
            tracing::debug!(path = %path.display(), error = %error, "ignoring corrupt model-cards cache");
            return None;
        }
    };
    if doc.version != MODEL_CARDS_CACHE_VERSION {
        tracing::debug!(
            path = %path.display(),
            version = doc.version,
            "ignoring unsupported model-cards cache version"
        );
        return None;
    }
    if normalize_source_url(&doc.source_url) != normalize_source_url(expected_source_url) {
        tracing::debug!(
            path = %path.display(),
            "model-cards cache source_url changed; treating as cache miss"
        );
        return None;
    }
    Some(doc)
}

pub(super) fn normalize_source_url(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    match Url::parse(trimmed) {
        Ok(url) => Cow::Owned(url.to_string()),
        Err(_) => Cow::Borrowed(trimmed),
    }
}

/// Atomically writes the compact JSON cache document to `path`.
pub(super) async fn save_cache_async(
    path: &Path,
    document: &ModelCardsCacheDocument,
) -> Result<(), ModelCardsError> {
    let parent = path.parent().ok_or_else(|| {
        ModelCardsError::Payload(format!(
            "model-cards cache path {} has no parent directory",
            path.display()
        ))
    })?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|source| ModelCardsError::Io {
            operation: "create parent directory for",
            path: parent.to_path_buf(),
            source,
        })?;
    let bytes = serde_json::to_vec(document)
        .map_err(|error| ModelCardsError::Payload(format!("failed to serialize cache: {error}")))?;
    let temp_path = parent.join(format!(
        ".model-cards.json.tmp-{}-{}",
        std::process::id(),
        CACHE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = tokio::fs::File::create(&temp_path)
        .await
        .map_err(|source| ModelCardsError::Io {
            operation: "create temporary",
            path: temp_path.clone(),
            source,
        })?;
    file.write_all(&bytes)
        .await
        .map_err(|source| ModelCardsError::Io {
            operation: "write temporary",
            path: temp_path.clone(),
            source,
        })?;
    file.sync_all()
        .await
        .map_err(|source| ModelCardsError::Io {
            operation: "sync temporary",
            path: temp_path.clone(),
            source,
        })?;
    drop(file);
    if let Err(source) = tokio::fs::rename(&temp_path, path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(ModelCardsError::Io {
            operation: "replace",
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

pub(super) fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
