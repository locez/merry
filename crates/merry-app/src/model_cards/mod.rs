//! User-side model-card registry, compact XDG cache, deterministic model
//! matching, and background `models.dev` synchronization.

mod models_dev;
mod resolver;
mod store;
mod sync;
#[cfg(test)]
mod tests;

pub use sync::{
    DEFAULT_MODEL_CARDS_TTL, DEFAULT_MODEL_CARDS_URL, ENV_MODEL_CARDS_URL, ENV_NO_MODEL_CARDS_SYNC,
    ModelCardsRefreshOutcome, ModelCardsSyncHandle, ModelCardsSyncService, effective_sync_url,
    is_sync_suppressed_by_env,
};

use crate::config::{ConfiguredProviderKind, XdgPaths};
use merry::{coding::CatalogContextWindowHint, providers::ModelCard};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
use thiserror::Error;
use tokio::sync::watch;

/// Provenance of the effective context window in a [`ResolvedModelCard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCardWindowSource {
    /// Window came directly from the provider's `/models` catalog metadata.
    ProviderCatalog,
    /// Window came from the synced local `models.dev` registry cache.
    Registry,
}

/// Merged model metadata with independent context-window provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelCard {
    pub card: ModelCard,
    pub window_source: Option<ModelCardWindowSource>,
}

impl ResolvedModelCard {
    /// Converts the resolved card's effective context window into a typed
    /// runtime hint, preserving whether the window came from the provider
    /// catalog or from the external registry.
    #[must_use]
    pub fn catalog_window_hint(&self) -> Option<CatalogContextWindowHint> {
        let tokens = self.card.effective_context_window()?;
        match self.window_source? {
            ModelCardWindowSource::ProviderCatalog => {
                Some(CatalogContextWindowHint::ProviderCatalog(tokens))
            }
            ModelCardWindowSource::Registry => {
                Some(CatalogContextWindowHint::ModelRegistry(tokens))
            }
        }
    }
}

/// Context passed when resolving a model card for `(provider, model)`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModelCardLookupContext<'a> {
    pub provider_kind: Option<ConfiguredProviderKind>,
    pub base_url: Option<&'a str>,
    pub provider_card: Option<&'a ModelCard>,
}

/// Errors returned by model-card sync and cache operations.
#[derive(Debug, Error)]
pub enum ModelCardsError {
    #[error("invalid model-cards URL: {0}")]
    InvalidUrl(String),
    #[error("model-cards sync failed: {0}")]
    Transport(String),
    #[error("model-cards payload invalid: {0}")]
    Payload(String),
    #[error("model-cards sync cancelled")]
    Cancelled,
    #[error("failed to {operation} model-cards cache at {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// In-memory pruned index of `provider_key -> model_id -> ModelCard`.
#[derive(Debug, Clone, Default)]
pub(crate) struct ModelCardsIndex {
    pub(crate) providers: BTreeMap<String, BTreeMap<String, ModelCard>>,
}

/// Thread-safe, hot-reloadable model-card registry backed by `Arc` snapshots.
///
/// Reads acquire a short `std::sync::RwLock` only to clone the `Arc` and never
/// hold a lock across `.await`.
pub struct ModelCardRegistry {
    index: RwLock<Arc<ModelCardsIndex>>,
    epoch_tx: watch::Sender<u64>,
}

impl Default for ModelCardRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl ModelCardRegistry {
    /// Creates an empty in-memory registry (used by embedded `TuiConfig` hosts
    /// that must not touch desktop XDG paths or environment variables).
    #[must_use]
    pub fn empty() -> Self {
        let (epoch_tx, _) = watch::channel(0_u64);
        Self {
            index: RwLock::new(Arc::new(ModelCardsIndex::default())),
            epoch_tx,
        }
    }

    /// Synchronously loads the pruned local cache from `$XDG_CACHE_HOME/merry/model-cards.json`
    /// for `effective_url`. Corrupt, stale-URL, or missing caches fail open to an
    /// empty index so startup is never blocked or broken.
    #[must_use]
    pub fn load_from_xdg(paths: &XdgPaths, effective_url: &str) -> Self {
        Self::load_from_cache_path(&paths.model_cards_cache_file(), effective_url)
    }

    /// Synchronously loads the pruned local cache from an explicit file path
    /// (failing open to an empty index on any error).
    #[must_use]
    pub fn load_from_cache_path(path: &Path, effective_url: &str) -> Self {
        let index = store::load_cache_sync(path, effective_url)
            .map(|doc| ModelCardsIndex {
                providers: doc.providers,
            })
            .unwrap_or_default();
        let (epoch_tx, _) = watch::channel(0_u64);
        Self {
            index: RwLock::new(Arc::new(index)),
            epoch_tx,
        }
    }

    /// Subscribes to revision-epoch notifications emitted whenever a background
    /// or manual sync replaces the in-memory index.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.epoch_tx.subscribe()
    }

    /// Resolves and merges model metadata for `model` using `ctx`.
    #[must_use]
    pub fn resolve(
        &self,
        model: &str,
        ctx: ModelCardLookupContext<'_>,
    ) -> Option<ResolvedModelCard> {
        let snapshot = self.snapshot();
        resolver::resolve_card(&snapshot, model, ctx)
    }

    /// Replaces the in-memory index and notifies subscribers.
    pub(crate) fn replace_index(&self, next: ModelCardsIndex) {
        if let Ok(mut guard) = self.index.write() {
            *guard = Arc::new(next);
        }
        let next_epoch = self.epoch_tx.borrow().wrapping_add(1);
        let _ = self.epoch_tx.send(next_epoch);
    }

    fn snapshot(&self) -> Arc<ModelCardsIndex> {
        self.index
            .read()
            .map(|guard| Arc::clone(&guard))
            .unwrap_or_else(|poisoned| Arc::clone(&poisoned.into_inner()))
    }
}
