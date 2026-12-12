//! User-side model-card registry, compact XDG cache, deterministic streaming
//! model matching, and background `models.dev` synchronization.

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
    io,
    path::{Path, PathBuf},
    sync::RwLock,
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

/// Single entry in a batched model-card lookup.
#[derive(Debug, Clone, Copy)]
pub struct ModelCardLookupRequest<'a> {
    pub model: &'a str,
    pub ctx: ModelCardLookupContext<'a>,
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

#[derive(Debug, Clone)]
struct CacheSource {
    path: PathBuf,
    expected_source_url: String,
}

/// Thread-safe, zero-resident model-card registry backed by on-demand
/// streaming scans over `$XDG_CACHE_HOME/merry/model-cards.json`.
///
/// Reads acquire a short `std::sync::RwLock` only to clone the small cache path
/// descriptor and never hold a lock across `.await`.
pub struct ModelCardRegistry {
    source: RwLock<Option<CacheSource>>,
    epoch_tx: watch::Sender<u64>,
}

impl Default for ModelCardRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl ModelCardRegistry {
    /// Creates an empty registry without a disk cache source (used by embedded
    /// `TuiConfig` hosts that must not touch desktop XDG paths or env vars).
    #[must_use]
    pub fn empty() -> Self {
        let (epoch_tx, _) = watch::channel(0_u64);
        Self {
            source: RwLock::new(None),
            epoch_tx,
        }
    }

    /// Creates a zero-I/O registry handle targeting
    /// `$XDG_CACHE_HOME/merry/model-cards.json` for `effective_url`.
    #[must_use]
    pub fn for_xdg(paths: &XdgPaths, effective_url: &str) -> Self {
        Self::for_cache_path(&paths.model_cards_cache_file(), effective_url)
    }

    /// Creates a zero-I/O registry handle targeting an explicit cache file path
    /// for `effective_url`.
    #[must_use]
    pub fn for_cache_path(path: &Path, effective_url: &str) -> Self {
        let (epoch_tx, _) = watch::channel(0_u64);
        Self {
            source: RwLock::new(Some(CacheSource {
                path: path.to_path_buf(),
                expected_source_url: store::normalize_source_url(effective_url).into_owned(),
            })),
            epoch_tx,
        }
    }

    /// Subscribes to revision-epoch notifications emitted whenever a background
    /// or manual sync writes an updated cache file.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.epoch_tx.subscribe()
    }

    /// Synchronously resolves and merges model metadata for `model` using `ctx`.
    #[must_use]
    pub fn resolve(
        &self,
        model: &str,
        ctx: ModelCardLookupContext<'_>,
    ) -> Option<ResolvedModelCard> {
        self.resolve_batch(&[ModelCardLookupRequest { model, ctx }])
            .into_iter()
            .next()
            .flatten()
    }

    /// Synchronously resolves a batch of model-card requests in a single
    /// streaming pass over the cache file.
    #[must_use]
    pub fn resolve_batch(
        &self,
        requests: &[ModelCardLookupRequest<'_>],
    ) -> Vec<Option<ResolvedModelCard>> {
        if requests.is_empty() {
            return Vec::new();
        }
        let Some(source) = self.source_snapshot() else {
            return resolver::merge_provider_only(requests);
        };
        if !resolver::has_active_registry_query(requests) {
            return resolver::merge_provider_only(requests);
        }
        let plan = resolver::BatchLookupPlan::new(requests);
        let registry_cards =
            resolver::resolve_plan_from_path(&source.path, &source.expected_source_url, &plan);
        requests
            .iter()
            .zip(registry_cards)
            .map(|(req, reg)| resolver::merge_cards(req.ctx.provider_card, reg))
            .collect()
    }

    /// Asynchronously resolves and merges model metadata for `model` using `ctx`,
    /// running any disk scan inside `tokio::task::spawn_blocking` without cloning
    /// `ctx.provider_card` into the blocking task.
    pub async fn resolve_async(
        &self,
        model: &str,
        ctx: ModelCardLookupContext<'_>,
    ) -> Option<ResolvedModelCard> {
        self.resolve_batch_async(&[ModelCardLookupRequest { model, ctx }])
            .await
            .into_iter()
            .next()
            .flatten()
    }

    /// Asynchronously resolves a batch of model-card requests in a single
    /// streaming pass inside `tokio::task::spawn_blocking`.
    pub async fn resolve_batch_async(
        &self,
        requests: &[ModelCardLookupRequest<'_>],
    ) -> Vec<Option<ResolvedModelCard>> {
        if requests.is_empty() {
            return Vec::new();
        }
        let Some(source) = self.source_snapshot() else {
            return resolver::merge_provider_only(requests);
        };
        if !resolver::has_active_registry_query(requests) {
            return resolver::merge_provider_only(requests);
        }
        let plan = resolver::BatchLookupPlan::new(requests);
        let expected_len = requests.len();
        let registry_cards = tokio::task::spawn_blocking(move || {
            resolver::resolve_plan_from_path(&source.path, &source.expected_source_url, &plan)
        })
        .await
        .unwrap_or_else(|error| {
            tracing::debug!(error = %error, "model-cards lookup task failed");
            vec![None; expected_len]
        });

        requests
            .iter()
            .zip(registry_cards)
            .map(|(req, reg)| resolver::merge_cards(req.ctx.provider_card, reg))
            .collect()
    }

    /// Updates the cache source descriptor after a sync writes `path` and
    /// notifies subscribers via the epoch channel.
    pub(crate) fn notify_cache_updated(&self, path: PathBuf, source_url: String) {
        let next = CacheSource {
            path,
            expected_source_url: store::normalize_source_url(&source_url).into_owned(),
        };
        match self.source.write() {
            Ok(mut guard) => *guard = Some(next),
            Err(poisoned) => *poisoned.into_inner() = Some(next),
        }
        let next_epoch = self.epoch_tx.borrow().wrapping_add(1);
        let _ = self.epoch_tx.send(next_epoch);
    }

    fn source_snapshot(&self) -> Option<CacheSource> {
        self.source
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }
}
