//! Google Gemini GenerateContent and Files API provider adapter for Merry.

mod files;
mod wire;

use crate::{
    files::GeminiFileStore,
    wire::{GeminiStreamOutcome, GeminiStreamParser, ThoughtSignatureCache, render_gemini_request},
};
use futures_util::stream;
use merry_core::{HttpProxyPolicy, ProviderName, SessionId};
use merry_llm::{
    MediaCapabilities, ModelCapabilities, ModelCard, ModelCatalog, ModelCatalogEntry,
    ModelCatalogError as CErr, ModelCatalogErrorKind as CK, ModelCatalogFuture,
    ModelCatalogProvider, ModelError, ModelEvent, ModelEventStream, ModelFileStore,
    ModelModalities, ModelName, ModelProvider, ModelProviderFuture, ModelRequest,
    ModelStreamContext, ProviderErrorKind as Kind, ProviderExtraBody, ProviderHeaders,
    ReasoningCapability, ReasoningInputReplay, ResolvedHttpHeader, provider_support as ps,
};
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::BTreeSet,
    fmt,
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub(crate) const MAX_INLINE_BYTES: u64 = 20 * 1024 * 1024;
const PROTOCOL: &str = "Gemini GenerateContent";

/// Errors returned by the Google Gemini provider adapter.
#[derive(Debug, Error)]
pub enum GeminiProviderError {
    #[error("invalid Gemini provider config: {0}")]
    InvalidConfig(String),
    #[error("invalid Gemini provider request: {0}")]
    InvalidRequest(String),
    #[error("invalid Gemini tool call: {0}")]
    InvalidToolCall(String),
    #[error("Gemini provider protocol error: {0}")]
    Protocol(String),
    #[error("Gemini provider request failed ({0:?}): {1}")]
    Provider(Kind, String, Option<Duration>),
}

pub(crate) fn e_cfg(e: impl fmt::Display) -> GeminiProviderError {
    GeminiProviderError::InvalidConfig(e.to_string())
}
pub(crate) fn e_req(e: impl fmt::Display) -> GeminiProviderError {
    GeminiProviderError::InvalidRequest(e.to_string())
}
pub(crate) fn e_proto(e: impl fmt::Display) -> GeminiProviderError {
    GeminiProviderError::Protocol(e.to_string())
}
pub(crate) fn e_api(k: Kind, m: impl Into<String>, retry: Option<Duration>) -> GeminiProviderError {
    GeminiProviderError::Provider(k, m.into(), retry)
}

impl From<GeminiProviderError> for ModelError {
    fn from(e: GeminiProviderError) -> Self {
        use GeminiProviderError as E;
        match e {
            E::InvalidConfig(r) | E::InvalidRequest(r) => Self::invalid_request(r),
            E::InvalidToolCall(r) => Self::provider(Kind::InvalidToolCall, r),
            E::Protocol(r) => Self::provider(Kind::Protocol, r),
            E::Provider(k, m, r) => Self::provider_with_retry_after(k, m, r),
        }
    }
}

/// Public Google Gemini GenerateContent provider configuration.
#[derive(Clone)]
pub struct GeminiProviderConfig {
    pub(crate) api_key: String,
    base_url: String,
    model: Option<ModelName>,
    provider_name: ProviderName,
    capabilities: ModelCapabilities,
    files_api_enabled: bool,
    thinking_budget: Option<u32>,
    headers: ProviderHeaders,
    extra_body: ProviderExtraBody,
    proxy_policy: HttpProxyPolicy,
}

impl GeminiProviderConfig {
    /// Creates a validated config with Google Gemini API defaults.
    pub fn new(api_key: &str) -> Result<Self, GeminiProviderError> {
        ps::validate_required_config_text("api_key", api_key).map_err(e_cfg)?;
        let mods = ModelModalities {
            text: true,
            image: true,
            pdf: true,
            audio: true,
            video: true,
        };
        let media = MediaCapabilities {
            input_modalities: mods,
            supports_files_api: true,
            supports_remote_urls: false,
            supports_tool_result_media: true,
            supports_assistant_media: true,
            max_inline_request_bytes: Some(MAX_INLINE_BYTES),
            max_inline_part_bytes: Some(MAX_INLINE_BYTES),
            max_inline_image_bytes: None,
            max_media_items_per_request: None,
        };
        let capabilities = ModelCapabilities::new(true, true, true, true, None, None)
            .expect("static valid")
            .with_reasoning_input_replay(ReasoningInputReplay::ReplayBlocksOnly)
            .with_structured_output(true)
            .with_json_object(true)
            .with_media(media);
        Ok(Self {
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.into(),
            model: None,
            provider_name: ProviderName::new("gemini").expect("static valid"),
            capabilities,
            files_api_enabled: true,
            thinking_budget: None,
            headers: ProviderHeaders::default(),
            extra_body: ProviderExtraBody::default(),
            proxy_policy: HttpProxyPolicy::SystemEnv,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }
    pub fn model(&self) -> Option<&ModelName> {
        self.model.as_ref()
    }
    pub fn provider_name(&self) -> &ProviderName {
        &self.provider_name
    }
    pub fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }
    pub const fn files_api_enabled(&self) -> bool {
        self.files_api_enabled
    }
    pub const fn thinking_budget(&self) -> Option<u32> {
        self.thinking_budget
    }
    pub fn headers(&self) -> &ProviderHeaders {
        &self.headers
    }
    pub fn extra_body(&self) -> &ProviderExtraBody {
        &self.extra_body
    }
    pub fn proxy_policy(&self) -> &HttpProxyPolicy {
        &self.proxy_policy
    }

    /// Overrides the Gemini API base URL (`http://` or `https://`, no userinfo/query/fragment).
    pub fn with_base_url(mut self, base: &str) -> Result<Self, GeminiProviderError> {
        ps::validate_required_config_text("base_url", base).map_err(e_cfg)?;
        let u = reqwest::Url::parse(base).map_err(e_cfg)?;
        let ok = matches!(u.scheme(), "http" | "https")
            && u.host_str().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none();
        if !ok {
            return Err(e_cfg("invalid Gemini base_url"));
        }
        self.base_url = base.into();
        Ok(self)
    }
    pub fn with_model(mut self, model: &str) -> Result<Self, GeminiProviderError> {
        self.model = Some(ModelName::new(model).map_err(e_cfg)?);
        Ok(self)
    }
    pub fn with_provider_name(mut self, name: &str) -> Result<Self, GeminiProviderError> {
        self.provider_name = ProviderName::new(name).map_err(e_cfg)?;
        Ok(self)
    }
    pub fn with_capabilities(mut self, c: ModelCapabilities) -> Self {
        self.capabilities = c;
        self
    }
    pub fn with_context_window_tokens(mut self, t: NonZeroU64) -> Self {
        self.capabilities = self.capabilities.with_max_input_tokens(t);
        self
    }
    /// Folds model-card modalities, structured-output support, and context window.
    pub fn with_model_card(mut self, card: &ModelCard) -> Self {
        self.capabilities = self.capabilities.with_model_card(card);
        if let Some(t) = card.effective_context_window() {
            self.capabilities = self.capabilities.with_max_input_tokens(t);
        }
        self
    }
    /// Enables or disables the Gemini Files API (`ModelProvider::file_store`).
    pub fn with_files_api_enabled(mut self, enabled: bool) -> Self {
        self.files_api_enabled = enabled;
        let mut m = *self.capabilities.media();
        m.supports_files_api = enabled;
        self.capabilities = self.capabilities.with_media(m);
        self
    }
    pub const fn with_thinking_budget(mut self, b: Option<u32>) -> Self {
        self.thinking_budget = b;
        self
    }
    pub fn with_headers(mut self, h: ProviderHeaders) -> Self {
        self.headers = h;
        self
    }
    pub fn with_extra_body(mut self, b: ProviderExtraBody) -> Self {
        self.extra_body = b;
        self
    }
    pub fn with_proxy_policy(mut self, p: HttpProxyPolicy) -> Self {
        self.proxy_policy = p;
        self
    }
}

impl fmt::Debug for GeminiProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiProviderConfig")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("provider_name", &self.provider_name)
            .field("capabilities", &self.capabilities)
            .field("files_api_enabled", &self.files_api_enabled)
            .field("thinking_budget", &self.thinking_budget)
            .field("headers", &self.headers)
            .field("extra_body", &self.extra_body)
            .field("proxy_policy", &self.proxy_policy)
            .finish()
    }
}

/// Config-backed Google Gemini GenerateContent provider.
#[derive(Debug, Clone)]
pub struct GeminiProvider {
    config: GeminiProviderConfig,
    client: reqwest::Client,
    sigs: Arc<Mutex<ThoughtSignatureCache>>,
    file_store: Option<Arc<GeminiFileStore>>,
}

impl GeminiProvider {
    /// Creates a provider from validated config and proxy policy.
    pub fn new(config: GeminiProviderConfig) -> Result<Self, GeminiProviderError> {
        let scrub = |e: reqwest::Error| merry_core::redact_url_userinfo_in_text(&e.to_string());
        let mut b = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .tcp_keepalive(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(300))
            .redirect(reqwest::redirect::Policy::none());
        match config.proxy_policy() {
            HttpProxyPolicy::SystemEnv => {}
            HttpProxyPolicy::Disabled => b = b.no_proxy(),
            HttpProxyPolicy::Explicit(u) => {
                let p = reqwest::Proxy::all(u.as_str())
                    .map_err(|e| e_cfg(format!("proxy {}: {}", u.redacted(), scrub(e))))?;
                b = b.no_proxy().proxy(p);
            }
        }
        let client = b.build().map_err(|e| e_cfg(scrub(e)))?;
        let mk = || Arc::new(GeminiFileStore::new(config.clone(), client.clone()));
        let file_store = config.files_api_enabled().then(mk);
        Ok(Self {
            config,
            client,
            sigs: Arc::default(),
            file_store,
        })
    }

    /// Returns the provider configuration.
    pub fn config(&self) -> &GeminiProviderConfig {
        &self.config
    }

    async fn open_stream(
        &self,
        req: ModelRequest,
        ctx: ModelStreamContext,
        span: tracing::Span,
    ) -> Result<ModelEventStream, ModelError> {
        let token = ctx.cancellation_token().clone();
        let raw = req.model().as_str();
        let id = raw.strip_prefix("models/").unwrap_or(raw);
        let bad = |b: u8| b.is_ascii_control() || b.is_ascii_whitespace() || b"/?#:".contains(&b);
        if id.is_empty() || id.bytes().any(bad) {
            return Err(e_req("invalid model ID").into());
        }
        let leaf = format!("{id}:streamGenerateContent");
        let mut ep = gemini_url(self.config.base_url(), false, &["models", &leaf])?;
        ep.query_pairs_mut().append_pair("alt", "sse");
        let (body, has_files) = render_gemini_request(&self.config, &req, &self.sigs)?;
        let http = self
            .client
            .post(ep.clone())
            .header("Content-Type", "application/json");
        let (sid, acc) = (ctx.session_id(), "text/event-stream");
        let resp = send_gemini(&self.config, http.body(body), &ep, acc, sid, &token).await?;
        if !resp.status().is_success() {
            let pname = self.config.provider_name().as_str();
            return Err(map_status_error(resp, &token, pname, has_files).await);
        }
        let outcome = Arc::new(Mutex::new(GeminiStreamOutcome::default()));
        let parser = GeminiStreamParser::new(Arc::clone(&outcome), Arc::clone(&self.sigs));
        let st = StreamState {
            host: url_host(resp.url()),
            resp,
            buf: ps::SseEventStreamBuffer::new(parser),
            outcome,
            token,
            done: false,
        };
        let s = stream::unfold(st, move |s| s.next_item().instrument(span.clone()));
        Ok(merry_llm::receive_model_stream(
            Box::pin(s),
            ctx.cancellation_token(),
        ))
    }

    async fn list_models_inner(&self, cancel: CancellationToken) -> Result<ModelCatalog, CErr> {
        let proto = |m: &str| CErr::new(CK::Protocol, m);
        let map_e = |e: ModelError| match e {
            ModelError::Cancelled => CErr::cancelled(),
            e if e.kind() == Kind::Unavailable => CErr::new(CK::Transport, e.message()),
            e => proto(e.message()),
        };
        let base = gemini_url(self.config.base_url(), false, &["models"])
            .map_err(|_| proto("bad base URL"))?;
        let (mut tok, mut seen, mut out) = (None::<String>, BTreeSet::new(), Vec::new());
        for _ in 0..100 {
            let mut url = base.clone();
            if let Some(t) = tok.as_deref() {
                url.query_pairs_mut().append_pair("pageToken", t);
            }
            let req = self.client.get(url.clone());
            let r = send_gemini(&self.config, req, &url, "application/json", None, &cancel).await;
            let resp = r.map_err(map_e)?;
            if !resp.status().is_success() {
                let s = resp.status();
                let k = ps::classify_model_catalog_status_code(s.as_u16());
                return Err(CErr::new(k, &format!("Gemini catalog HTTP {s}")));
            }
            let max = ps::MAX_MODEL_CATALOG_BODY_BYTES;
            let page = read_bounded_json(resp, max, &cancel).await.map_err(map_e)?;
            let items = page["models"].as_array().map_or(&[][..], Vec::as_slice);
            if out.len().saturating_add(items.len()) > ps::MAX_MODEL_CATALOG_ENTRIES {
                return Err(proto("Gemini catalog exceeded 10000 entries"));
            }
            for m in items {
                let ok = m["supportedGenerationMethods"].as_array().is_none_or(|a| {
                    a.is_empty() || a.iter().any(|x| x.as_str() == Some("generateContent"))
                });
                if !ok {
                    continue;
                }
                let raw = m["name"].as_str().unwrap_or("");
                let name = raw.strip_prefix("models/").unwrap_or(raw);
                let id = ModelName::new(name).map_err(|_| proto("bad model ID"))?;
                let nz = |k: &str| m[k].as_u64().and_then(NonZeroU64::new);
                let dn = m["displayName"].as_str();
                let card = ModelCard {
                    display_name: dn.and_then(ModelCard::sanitize_display_name),
                    max_input_tokens: nz("inputTokenLimit"),
                    max_output_tokens: nz("outputTokenLimit"),
                    reasoning: m["thinking"]
                        .as_bool()
                        .map(|supported| ReasoningCapability {
                            supported,
                            ..Default::default()
                        }),
                    ..Default::default()
                };
                let e = ModelCatalogEntry::new(id, Some("google"))?;
                out.push(e.with_card((!card.is_empty()).then_some(card)));
            }
            match page["nextPageToken"]
                .as_str()
                .filter(|t| !t.trim().is_empty())
            {
                None => return Ok(ModelCatalog::new(out)),
                Some(t) if seen.insert(t.to_owned()) => tok = Some(t.to_owned()),
                Some(_) => return Err(proto("repeated catalog pageToken")),
            }
        }
        Err(proto("Gemini catalog exceeded 100 pages"))
    }
}

impl ModelProvider for GeminiProvider {
    fn name(&self) -> &ProviderName {
        self.config.provider_name()
    }
    fn capabilities(&self) -> &ModelCapabilities {
        self.config.capabilities()
    }
    fn file_store(&self) -> Option<Arc<dyn ModelFileStore>> {
        self.file_store
            .as_ref()
            .map(|s| Arc::clone(s) as Arc<dyn ModelFileStore>)
    }
    fn stream_model<'a>(
        &'a self,
        req: ModelRequest,
        ctx: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        let (p, m) = (self.config.provider_name().as_str(), req.model().as_str());
        let span = tracing::debug_span!("runtime.provider.stream", provider = p, model = m);
        Box::pin(self.open_stream(req, ctx, span.clone()).instrument(span))
    }
}

impl ModelCatalogProvider for GeminiProvider {
    fn list_models<'a>(&'a self, cancel: CancellationToken) -> ModelCatalogFuture<'a> {
        Box::pin(self.list_models_inner(cancel))
    }
}

struct StreamState {
    resp: reqwest::Response,
    buf: ps::SseEventStreamBuffer<GeminiStreamParser>,
    outcome: Arc<Mutex<GeminiStreamOutcome>>,
    token: CancellationToken,
    host: Option<String>,
    done: bool,
}

impl StreamState {
    fn end(
        mut self,
        r: Result<ModelEvent, ModelError>,
    ) -> Option<(Result<ModelEvent, ModelError>, Self)> {
        self.done = true;
        Some((r, self))
    }
    fn fail_e(self, e: GeminiProviderError) -> Option<(Result<ModelEvent, ModelError>, Self)> {
        let w = ps::add_stream_endpoint_context(e.into(), PROTOCOL, self.host.as_deref());
        self.end(Err(w))
    }
    async fn next_item(mut self) -> Option<(Result<ModelEvent, ModelError>, Self)> {
        loop {
            if self.done {
                return None;
            }
            if let Some(ev) = self.buf.pop_pending() {
                if self.token.is_cancelled() {
                    return self.end(Err(ModelError::Cancelled));
                }
                return Some((Ok(ev), self));
            }
            let chunk = tokio::select! {
                biased;
                () = self.token.cancelled() => return self.end(Err(ModelError::Cancelled)),
                c = self.resp.chunk() => c,
            };
            match chunk {
                Ok(Some(b)) => {
                    if let Err(f) = self.buf.parse_bytes_at(&b, Instant::now()) {
                        return self.fail_e(f.error);
                    }
                }
                Ok(None) => match self.buf.finish_stream_and_pop_pending() {
                    Ok(Some(ev)) => return Some((Ok(ev), self)),
                    Ok(None) => {
                        let lk = self.outcome.lock().map_err(|_| e_proto("lock poisoned"));
                        return match lk.and_then(|mut o| o.take_response()) {
                            Ok(response) => self.end(Ok(ModelEvent::Completed { response })),
                            Err(e) => self.fail_e(e),
                        };
                    }
                    Err(e) => return self.fail_e(e),
                },
                Err(e) => {
                    let err = map_transport_error(&e, self.host.as_deref());
                    return self.end(Err(err));
                }
            }
        }
    }
}

pub(crate) fn gemini_url(
    base: &str,
    upload: bool,
    segs: &[&str],
) -> Result<reqwest::Url, GeminiProviderError> {
    let mut url = reqwest::Url::parse(base.trim_end_matches('/')).map_err(e_cfg)?;
    let ver = match url
        .path_segments()
        .and_then(|mut s| s.rfind(|x| !x.is_empty()))
    {
        Some("v1") => Some("v1"),
        Some("v1beta") => Some("v1beta"),
        _ => None,
    };
    let mut p = url
        .path_segments_mut()
        .map_err(|()| e_cfg("base_url has no path"))?;
    p.pop_if_empty();
    if upload {
        if ver.is_some() {
            p.pop();
        }
        p.extend(["upload", ver.unwrap_or("v1beta"), "files"]);
    } else if ver.is_none() {
        p.push("v1beta");
    }
    p.extend(segs);
    drop(p);
    Ok(url)
}

pub(crate) async fn send_gemini(
    cfg: &GeminiProviderConfig,
    mut b: reqwest::RequestBuilder,
    url: &reqwest::Url,
    accept: &'static str,
    sid: Option<&SessionId>,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ModelError> {
    if cancel.is_cancelled() {
        return Err(ModelError::Cancelled);
    }
    let mk = |n, v: &str, s| ResolvedHttpHeader {
        name: Cow::Borrowed(n),
        value: v.into(),
        sensitive: s,
    };
    let mut hdrs = vec![
        mk("x-goog-api-key", &cfg.api_key, true),
        mk("User-Agent", ps::PROVIDER_USER_AGENT, false),
        mk("Accept", accept, false),
    ];
    cfg.headers().apply_to(&mut hdrs, sid);
    for h in &hdrs {
        let n = HeaderName::from_bytes(h.name.as_bytes()).map_err(|_| e_cfg("bad header"))?;
        let mut v = HeaderValue::from_str(&h.value).map_err(|_| e_cfg("bad header value"))?;
        if h.sensitive {
            v.set_sensitive(true);
        }
        b = b.header(n, v);
    }
    let host = url_host(url);
    tokio::select! {
        () = cancel.cancelled() => Err(ModelError::Cancelled),
        r = b.send() => r.map_err(|e| map_transport_error(&e, host.as_deref())),
    }
}

pub(crate) async fn read_bounded_json(
    resp: reqwest::Response,
    max: usize,
    cancel: &CancellationToken,
) -> Result<Value, ModelError> {
    let (host, len) = (url_host(resp.url()), resp.content_length());
    let r = ps::read_bounded_exact(len, max, cancel, &mut ChunkSrc(resp)).await;
    let bytes = r.map_err(|e| match e {
        ps::BoundedReadError::Cancelled => ModelError::Cancelled,
        ps::BoundedReadError::TooLarge => ModelError::provider(Kind::Protocol, "JSON too large"),
        ps::BoundedReadError::Source(e) => map_transport_error(&e, host.as_deref()),
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|e| ModelError::provider(Kind::Protocol, format!("Gemini JSON: {e}")))
}

pub(crate) async fn map_status_error(
    resp: reqwest::Response,
    token: &CancellationToken,
    pname: &str,
    has_files: bool,
) -> ModelError {
    let (status, host) = (resp.status(), url_host(resp.url()));
    let hdrs: Vec<_> = resp
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect();
    let req_id = hdrs
        .iter()
        .find(|(k, _)| k == "x-request-id")
        .and_then(|(_, v)| ps::bounded_provider_metadata(v));
    let max = ps::MAX_PROVIDER_ERROR_BODY_BYTES;
    let Some(body) = ps::read_bounded_prefix(max, token, &mut ChunkSrc(resp)).await else {
        return ModelError::Cancelled;
    };
    let code = status.as_u16();
    let hrefs = hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    let retry = ps::extract_http_retry_after(code, hrefs, &body);
    let mut details = ps::extract_json_error_details(&body);
    if details.as_ref().is_none_or(|d| d.code.is_none())
        && let Ok(v) = serde_json::from_slice::<Value>(&body)
        && let Some(s) = v["error"]["status"].as_str()
    {
        details.get_or_insert_default().code = ps::bounded_provider_metadata(s);
    }
    let ml = details
        .as_ref()
        .and_then(|d| d.message.as_deref())
        .unwrap_or("")
        .to_ascii_lowercase();
    let key_err = ml.contains("api key") || ml.contains("api_key");
    let has_f = ["file ", "files/", "file_uri", "file not found"]
        .iter()
        .any(|s| ml.contains(s));
    let big_m = ml.contains("payload size exceeds") || ml.contains("payload too large");
    let invalid_arg = details
        .as_ref()
        .and_then(|d| d.code.as_deref())
        .is_none_or(|c| c.eq_ignore_ascii_case("INVALID_ARGUMENT"));
    let ctx_overflow = invalid_arg
        && (ml.contains("exceeds the maximum number of tokens")
            || ml.contains("input token count"));
    let kind = match code {
        413 => Kind::PayloadTooLarge,
        400 if ctx_overflow => Kind::ContextLengthExceeded,
        400 if big_m => Kind::PayloadTooLarge,
        404 if !key_err && (has_f || (has_files && !ml.contains("model"))) => Kind::FileNotFound,
        403 if !key_err && has_files && has_f => Kind::FileNotFound,
        _ => ps::classify_http_status_code(code),
    };
    tracing::warn!(provider = pname, http_status = code, "Gemini HTTP error");
    let (h, d, r) = (host.as_deref(), details.as_ref(), req_id.as_deref());
    let msg = ps::format_http_error_message(PROTOCOL, &status, h, d, r);
    e_api(kind, msg, retry).into()
}

fn map_transport_error(error: &reqwest::Error, host: Option<&str>) -> ModelError {
    let msg = ps::format_transport_error_message(PROTOCOL, host, error);
    e_api(Kind::Unavailable, msg, None).into()
}

struct ChunkSrc(reqwest::Response);
impl ps::AsyncByteChunkSource for ChunkSrc {
    type Chunk = Vec<u8>;
    type Error = reqwest::Error;
    async fn next_chunk(&mut self) -> Result<Option<Self::Chunk>, Self::Error> {
        Ok(self.0.chunk().await?.map(|c| c.to_vec()))
    }
}

fn url_host(url: &reqwest::Url) -> Option<String> {
    ps::bounded_endpoint_host(url.host_str()?, url.port())
}
