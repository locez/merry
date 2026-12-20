//! On-disk provider model catalog cache (`$XDG_CACHE_HOME/merry/model-catalogs/<alias>.json`).

use super::{CachedModelCatalog, ProviderManagementError, ProviderManagementService};
use crate::config::{ProviderAlias, XdgPaths};
use merry::providers::{ModelCard, ModelCatalog, ModelCatalogEntry, ModelName};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncWriteExt;

const MODEL_CACHE_VERSION: u32 = 1;
static CACHE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl ProviderManagementService {
    pub async fn load_model_cache(
        &self,
        alias: &ProviderAlias,
    ) -> Result<Option<ModelCatalog>, ProviderManagementError> {
        Ok(self
            .load_model_cache_entry(alias)
            .await?
            .map(|entry| entry.catalog))
    }

    /// Loads the cached model catalog and its fetch timestamp for `alias`.
    pub async fn load_model_cache_entry(
        &self,
        alias: &ProviderAlias,
    ) -> Result<Option<CachedModelCatalog>, ProviderManagementError> {
        let path = self.model_cache_path(alias);
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(cache_io("read", &path, source)),
        };
        match parse_cached_catalog(&text) {
            Ok(catalog) => Ok(Some(catalog)),
            Err(reason) => {
                tracing::debug!(
                    path = %path.display(),
                    reason = %reason,
                    "removing stale or corrupt model cache"
                );
                let _ = tokio::fs::remove_file(&path).await;
                Ok(None)
            }
        }
    }

    pub async fn save_model_cache(
        &self,
        alias: &ProviderAlias,
        catalog: &ModelCatalog,
    ) -> Result<(), ProviderManagementError> {
        let directory = self.paths.model_catalog_cache_dir();
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|source| cache_io("create directory for", &directory, source))?;
        let document = ModelCacheDocument {
            version: MODEL_CACHE_VERSION,
            fetched_at_unix_ms: now_unix_ms(),
            models: catalog
                .models()
                .iter()
                .map(|model| ModelCacheEntry {
                    id: model.id().as_str().to_owned(),
                    owner: model.owner().map(str::to_owned),
                    card: model.card().cloned(),
                })
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&document)?;
        let path = self.model_cache_path(alias);
        let temp_path = directory.join(format!(
            ".{}.json.tmp-{}-{}",
            alias.as_str(),
            std::process::id(),
            CACHE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = tokio::fs::File::create(&temp_path)
            .await
            .map_err(|source| cache_io("create temporary", &temp_path, source))?;
        file.write_all(&bytes)
            .await
            .map_err(|source| cache_io("write temporary", &temp_path, source))?;
        file.write_all(b"\n")
            .await
            .map_err(|source| cache_io("write temporary", &temp_path, source))?;
        file.sync_all()
            .await
            .map_err(|source| cache_io("sync temporary", &temp_path, source))?;
        drop(file);
        if let Err(source) = tokio::fs::rename(&temp_path, &path).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(cache_io("replace", &path, source));
        }
        Ok(())
    }

    pub(super) fn model_cache_path(&self, alias: &ProviderAlias) -> PathBuf {
        model_cache_path_for(&self.paths, alias.as_str())
    }
}

/// Best-effort synchronous lookup of a provider-native `ModelCard` from the
/// cached `/models` response for `(alias, model)`.
pub fn load_cached_provider_model_card(
    paths: &XdgPaths,
    alias: &str,
    model: &str,
) -> Option<ModelCard> {
    let alias = ProviderAlias::new(alias).ok()?;
    let path = model_cache_path_for(paths, alias.as_str());
    let text = std::fs::read_to_string(&path).ok()?;
    extract_cached_model_card(&text, model)
}

/// Non-blocking lookup of a provider-native `ModelCard` from the cached
/// `/models` response for `(alias, model)`, parsing JSON off Tokio workers.
pub async fn load_cached_provider_model_card_async(
    paths: &XdgPaths,
    alias: &str,
    model: &str,
) -> Option<ModelCard> {
    let alias = ProviderAlias::new(alias).ok()?;
    let path = model_cache_path_for(paths, alias.as_str());
    let text = tokio::fs::read_to_string(&path).await.ok()?;
    let target = model.to_owned();
    tokio::task::spawn_blocking(move || extract_cached_model_card(&text, &target))
        .await
        .ok()
        .flatten()
}

fn extract_cached_model_card(text: &str, model: &str) -> Option<ModelCard> {
    let document = serde_json::from_str::<ModelCacheDocument>(text).ok()?;
    if document.version != MODEL_CACHE_VERSION {
        return None;
    }
    document
        .models
        .into_iter()
        .find(|entry| entry.id == model)
        .and_then(|entry| entry.card)
        .filter(|card| !card.is_empty())
}

fn model_cache_path_for(paths: &XdgPaths, alias: &str) -> PathBuf {
    paths
        .model_catalog_cache_dir()
        .join(format!("{alias}.json"))
}

fn parse_cached_catalog(text: &str) -> Result<CachedModelCatalog, String> {
    let document =
        serde_json::from_str::<ModelCacheDocument>(text).map_err(|source| source.to_string())?;
    if document.version != MODEL_CACHE_VERSION {
        return Err(format!(
            "unsupported model cache version {} (expected {MODEL_CACHE_VERSION})",
            document.version
        ));
    }
    let mut models = Vec::with_capacity(document.models.len());
    for model in document.models {
        let id = ModelName::new(&model.id).map_err(|error| error.to_string())?;
        models.push(
            ModelCatalogEntry::new(id, model.owner.as_deref())
                .map_err(|error| error.to_string())?
                .with_card(model.card),
        );
    }
    Ok(CachedModelCatalog {
        catalog: ModelCatalog::from_ordered(models),
        fetched_at_unix_ms: document.fetched_at_unix_ms,
    })
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelCacheDocument {
    version: u32,
    fetched_at_unix_ms: u128,
    models: Vec<ModelCacheEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelCacheEntry {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    card: Option<ModelCard>,
}

pub(super) fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn cache_io(operation: &'static str, path: &Path, source: io::Error) -> ProviderManagementError {
    ProviderManagementError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}
