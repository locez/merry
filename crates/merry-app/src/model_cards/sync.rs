//! Bounded, safe HTTP synchronization for user-side `models.dev` model cards.

use super::{
    ModelCardRegistry, ModelCardsError, ModelCardsIndex,
    models_dev::parse_models_dev_api_json,
    store::{
        MODEL_CARDS_CACHE_VERSION, ModelCardsCacheDocument, load_cache_async, now_unix_ms,
        save_cache_async,
    },
};
use flate2::read::GzDecoder;
use merry::HttpProxyPolicy;
use reqwest::{Client, StatusCode, Url, header, redirect};
use std::{collections::BTreeMap, io::Read, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Default upstream catalog URL.
pub const DEFAULT_MODEL_CARDS_URL: &str = "https://models.dev/api.json";
/// Environment variable overriding the upstream catalog URL.
pub const ENV_MODEL_CARDS_URL: &str = "MERRY_MODEL_CARDS_URL";
/// Environment variable disabling automatic model-card sync.
pub const ENV_NO_MODEL_CARDS_SYNC: &str = "MERRY_NO_MODEL_CARDS_SYNC";
/// Default cache freshness window (24 hours).
pub const DEFAULT_MODEL_CARDS_TTL: Duration = Duration::from_secs(24 * 60 * 60);

const MAX_MODEL_CARDS_WIRE_BYTES: usize = 16 * 1024 * 1024;
const MAX_MODEL_CARDS_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const USER_AGENT: &str = concat!("merry/", env!("CARGO_PKG_VERSION"));

/// Result of a model-cards refresh attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCardsRefreshOutcome {
    /// Local cache was still within TTL; no network call made.
    FreshCache,
    /// Upstream returned `304 Not Modified`; timestamp refreshed.
    NotModified,
    /// Upstream returned updated catalog; cache and in-memory registry updated.
    Updated { model_count: usize },
    /// Sync disabled by environment (`MERRY_NO_MODEL_CARDS_SYNC` / `CI`).
    Suppressed,
}

/// Returns whether automatic model-card sync is disabled via environment.
#[must_use]
pub fn is_sync_suppressed_by_env() -> bool {
    is_truthy_env(std::env::var(ENV_NO_MODEL_CARDS_SYNC).ok().as_deref())
        || is_truthy_env(std::env::var("CI").ok().as_deref())
}

/// Returns the effective upstream URL from `MERRY_MODEL_CARDS_URL` or the
/// default `https://models.dev/api.json`.
#[must_use]
pub fn effective_sync_url() -> String {
    let raw = std::env::var(ENV_MODEL_CARDS_URL)
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL_CARDS_URL.to_owned());
    Url::parse(&raw).map_or(raw, |url| url.to_string())
}

fn is_truthy_env(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty()
            && !matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
    })
}

/// Shared service coordinating single-flight conditional or forced refreshes.
#[derive(Clone)]
pub struct ModelCardsSyncService {
    registry: Arc<ModelCardRegistry>,
    cache_path: PathBuf,
    source_url: String,
    proxy_policy: HttpProxyPolicy,
    ttl: Duration,
    suppressed: bool,
    single_flight: Arc<Mutex<()>>,
}

impl ModelCardsSyncService {
    /// Creates a sync service bound to `registry` and `cache_path`.
    #[must_use]
    pub fn new(
        registry: Arc<ModelCardRegistry>,
        cache_path: PathBuf,
        source_url: String,
        proxy_policy: HttpProxyPolicy,
        suppressed: bool,
    ) -> Self {
        Self {
            registry,
            cache_path,
            source_url,
            proxy_policy,
            ttl: DEFAULT_MODEL_CARDS_TTL,
            suppressed,
            single_flight: Arc::new(Mutex::new(())),
        }
    }

    #[cfg(test)]
    pub(super) fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Returns the shared registry updated by this service.
    #[must_use]
    pub fn registry(&self) -> Arc<ModelCardRegistry> {
        Arc::clone(&self.registry)
    }

    /// Starts an owned background task that refreshes the cache when missing or
    /// past TTL. Dropping or calling [`ModelCardsSyncHandle::shutdown`] cancels
    /// and awaits the task cleanly.
    #[must_use]
    pub fn start_background_sync(&self) -> ModelCardsSyncHandle {
        if self.suppressed {
            return ModelCardsSyncHandle {
                cancel: CancellationToken::new(),
                task: None,
            };
        }
        let service = self.clone();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = service.refresh(false, false, task_cancel).await {
                tracing::debug!(error = %error, "background model-cards sync skipped/failed");
            }
        });
        ModelCardsSyncHandle {
            cancel,
            task: Some(task),
        }
    }

    /// Refreshes model cards conditionally using ETag (ignoring TTL), respecting
    /// `MERRY_NO_MODEL_CARDS_SYNC`. Used by `/model` `Ctrl+R`.
    pub async fn refresh_conditional(
        &self,
        cancel: CancellationToken,
    ) -> Result<ModelCardsRefreshOutcome, ModelCardsError> {
        if self.suppressed {
            return Ok(ModelCardsRefreshOutcome::Suppressed);
        }
        self.refresh(true, false, cancel).await
    }

    /// Forces an unconditional refresh (ignoring TTL and ETag), still respecting
    /// `MERRY_NO_MODEL_CARDS_SYNC`. Used by explicit `Refresh model cards`.
    pub async fn refresh_force(
        &self,
        cancel: CancellationToken,
    ) -> Result<ModelCardsRefreshOutcome, ModelCardsError> {
        if self.suppressed {
            return Ok(ModelCardsRefreshOutcome::Suppressed);
        }
        self.refresh(true, true, cancel).await
    }

    async fn refresh(
        &self,
        ignore_ttl: bool,
        ignore_etag: bool,
        cancel: CancellationToken,
    ) -> Result<ModelCardsRefreshOutcome, ModelCardsError> {
        if cancel.is_cancelled() {
            return Err(ModelCardsError::Cancelled);
        }
        let _guard = tokio::select! {
            () = cancel.cancelled() => return Err(ModelCardsError::Cancelled),
            guard = self.single_flight.lock() => guard,
        };
        if cancel.is_cancelled() {
            return Err(ModelCardsError::Cancelled);
        }

        let url = validate_source_url(&self.source_url)?;
        let existing = load_cache_async(&self.cache_path, url.as_str()).await;
        if !ignore_ttl
            && let Some(ref doc) = existing
            && now_unix_ms().saturating_sub(doc.fetched_at_unix_ms) <= self.ttl.as_millis()
        {
            return Ok(ModelCardsRefreshOutcome::FreshCache);
        }

        let etag = if ignore_etag {
            None
        } else {
            existing.as_ref().and_then(|doc| doc.etag.clone())
        };
        let client = build_http_client(&self.proxy_policy)?;
        let mut request = client
            .get(url.clone())
            .header(header::ACCEPT, "application/json")
            .header(header::ACCEPT_ENCODING, "gzip")
            .header(header::USER_AGENT, USER_AGENT);
        if let Some(ref tag) = etag {
            request = request.header(header::IF_NONE_MATCH, tag);
        }

        let host = url.host_str().unwrap_or("unknown").to_owned();
        let response = tokio::select! {
            () = cancel.cancelled() => return Err(ModelCardsError::Cancelled),
            result = request.send() => result.map_err(|error| map_reqwest_error(&host, &error))?,
        };

        let status = response.status();
        if status == StatusCode::NOT_MODIFIED {
            if let Some(mut doc) = existing {
                doc.fetched_at_unix_ms = now_unix_ms();
                if let Some(new_etag) = extract_etag(response.headers()) {
                    doc.etag = Some(new_etag);
                }
                let _ = save_cache_async(&self.cache_path, &doc).await;
            }
            return Ok(ModelCardsRefreshOutcome::NotModified);
        }
        if !status.is_success() {
            return Err(ModelCardsError::Transport(format!(
                "{host} returned HTTP {status}"
            )));
        }

        let new_etag = extract_etag(response.headers());
        let is_gzip = response
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|enc| {
                enc.split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("gzip"))
            });

        let wire_bytes = read_bounded_wire_bytes(response, &host, &cancel).await?;
        if cancel.is_cancelled() {
            return Err(ModelCardsError::Cancelled);
        }

        // Decompression + JSON pruning runs off Tokio worker threads.
        let providers =
            tokio::task::spawn_blocking(move || decompress_and_parse(wire_bytes, is_gzip))
                .await
                .map_err(|error| {
                    ModelCardsError::Payload(format!("parser task failed: {error}"))
                })??;

        let model_count: usize = providers.values().map(BTreeMap::len).sum();
        let doc = ModelCardsCacheDocument {
            version: MODEL_CARDS_CACHE_VERSION,
            source_url: url.to_string(),
            etag: new_etag,
            fetched_at_unix_ms: now_unix_ms(),
            providers: providers.clone(),
        };
        save_cache_async(&self.cache_path, &doc).await?;
        self.registry.replace_index(ModelCardsIndex { providers });

        Ok(ModelCardsRefreshOutcome::Updated { model_count })
    }
}

/// Owned handle for the background model-cards refresh task.
pub struct ModelCardsSyncHandle {
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ModelCardsSyncHandle {
    /// Cancels and awaits the background refresh task cleanly.
    pub async fn shutdown(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ModelCardsSyncHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(super) fn validate_source_url(raw: &str) -> Result<Url, ModelCardsError> {
    let url = Url::parse(raw.trim())
        .map_err(|error| ModelCardsError::InvalidUrl(format!("malformed URL: {error}")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ModelCardsError::InvalidUrl(
            "URL must not contain embedded credentials".to_owned(),
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(ModelCardsError::InvalidUrl(
            "URL must include a host".to_owned(),
        ));
    };
    let scheme_ok = match url.scheme() {
        "https" => true,
        "http" => is_loopback_host(host),
        _ => false,
    };
    if !scheme_ok {
        return Err(ModelCardsError::InvalidUrl(format!(
            "scheme `{}` is only allowed over https (or http for loopback hosts)",
            url.scheme()
        )));
    }
    Ok(url)
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn build_http_client(policy: &HttpProxyPolicy) -> Result<Client, ModelCardsError> {
    let redirect_policy = redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let target = attempt.url();
        if !target.username().is_empty() || target.password().is_some() {
            return attempt.error("redirect URL contains credentials");
        }
        let prev_https = attempt
            .previous()
            .last()
            .is_some_and(|prev| prev.scheme() == "https");
        if prev_https && target.scheme() != "https" {
            return attempt.error("HTTPS to HTTP redirect downgrade is forbidden");
        }
        match target.scheme() {
            "https" => attempt.follow(),
            "http" if target.host_str().is_some_and(is_loopback_host) => attempt.follow(),
            _ => attempt.error("disallowed redirect scheme"),
        }
    });

    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirect_policy);
    match policy {
        HttpProxyPolicy::SystemEnv => {}
        HttpProxyPolicy::Disabled => {
            builder = builder.no_proxy();
        }
        HttpProxyPolicy::Explicit(proxy_url) => {
            let proxy = reqwest::Proxy::all(proxy_url.as_str()).map_err(|_| {
                ModelCardsError::Transport("invalid configured proxy URL".to_owned())
            })?;
            builder = builder.proxy(proxy);
        }
    }
    builder
        .build()
        .map_err(|error| ModelCardsError::Transport(format!("HTTP client setup failed: {error}")))
}

async fn read_bounded_wire_bytes(
    mut response: reqwest::Response,
    host: &str,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ModelCardsError> {
    if let Some(len) = response.content_length()
        && len > MAX_MODEL_CARDS_WIRE_BYTES as u64
    {
        return Err(ModelCardsError::Payload(format!(
            "response from {host} exceeded {MAX_MODEL_CARDS_WIRE_BYTES} byte wire limit"
        )));
    }
    let mut out = Vec::new();
    loop {
        let chunk = tokio::select! {
            () = cancel.cancelled() => return Err(ModelCardsError::Cancelled),
            next = response.chunk() => next.map_err(|error| map_reqwest_error(host, &error))?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        if out.len().saturating_add(chunk.len()) > MAX_MODEL_CARDS_WIRE_BYTES {
            return Err(ModelCardsError::Payload(format!(
                "response from {host} exceeded {MAX_MODEL_CARDS_WIRE_BYTES} byte wire limit"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn decompress_and_parse(
    wire_bytes: Vec<u8>,
    is_gzip: bool,
) -> Result<BTreeMap<String, BTreeMap<String, merry::providers::ModelCard>>, ModelCardsError> {
    let json_bytes = if is_gzip {
        let decoder = GzDecoder::new(wire_bytes.as_slice());
        let mut limited = decoder.take((MAX_MODEL_CARDS_DECOMPRESSED_BYTES + 1) as u64);
        let mut decompressed = Vec::new();
        limited
            .read_to_end(&mut decompressed)
            .map_err(|error| ModelCardsError::Payload(format!("gzip decode failed: {error}")))?;
        if decompressed.len() > MAX_MODEL_CARDS_DECOMPRESSED_BYTES {
            return Err(ModelCardsError::Payload(format!(
                "decompressed payload exceeded {MAX_MODEL_CARDS_DECOMPRESSED_BYTES} byte limit"
            )));
        }
        decompressed
    } else {
        wire_bytes
    };
    parse_models_dev_api_json(&json_bytes)
}

fn extract_etag(headers: &header::HeaderMap) -> Option<String> {
    let raw = headers.get(header::ETAG)?.to_str().ok()?.trim();
    if raw.is_empty() || raw.len() > 256 || raw.chars().any(char::is_control) {
        return None;
    }
    Some(raw.to_owned())
}

fn map_reqwest_error(host: &str, error: &reqwest::Error) -> ModelCardsError {
    let kind = if error.is_timeout() {
        "request timed out"
    } else if error.is_redirect() {
        "redirect rejected"
    } else if error.is_connect() {
        "connection failed"
    } else {
        "transport error"
    };
    ModelCardsError::Transport(format!("{host}: {kind}"))
}
