use crate::{
    AnthropicProviderConfig, AnthropicProviderError, AnthropicSpeed, parse::AnthropicStreamParser,
    render::render_anthropic_request_bytes,
};
use futures_util::stream;
use merry_core::{HttpProxyPolicy, ProviderName};
use merry_llm::{
    ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelFileStore,
    ModelOutputProgress, ModelProvider, ModelProviderFuture, ModelRequest, ModelStreamContext,
    ProviderErrorKind, ProviderTierSpec, ResolvedHttpHeader,
    provider_support::{
        self, AsyncByteChunkSource, MAX_PROVIDER_ERROR_BODY_BYTES, PROVIDER_USER_AGENT,
        SseEventStreamBuffer, SseLineParser, bounded_provider_metadata, classify_http_status_code,
        extract_http_retry_after, extract_json_error_details, format_http_error_message,
        format_transport_error_message, read_bounded_prefix,
    },
};
use std::{
    borrow::Cow,
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::Instrument;

const ANTHROPIC_PROVIDER_PROTOCOL: &str = "Anthropic Messages";
const FILES_API_BETA_HEADER: &str = "files-api-2025-04-14";
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const HTTP_STREAM_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(300);

#[cfg(test)]
mod output_progress_tests;

/// Config-backed Anthropic Messages provider.
#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    config: AnthropicProviderConfig,
    pub(crate) client: reqwest::Client,
}

impl AnthropicProvider {
    /// Creates a provider from validated config, constructing its HTTP client
    /// according to [`AnthropicProviderConfig::proxy_policy`].
    pub fn new(config: AnthropicProviderConfig) -> Result<Self, AnthropicProviderError> {
        let client = build_http_client(config.proxy_policy())?;
        Ok(Self { config, client })
    }

    #[must_use]
    pub fn config(&self) -> &AnthropicProviderConfig {
        &self.config
    }
}

fn build_http_client(policy: &HttpProxyPolicy) -> Result<reqwest::Client, AnthropicProviderError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .tcp_keepalive(HTTP_TCP_KEEPALIVE)
        .read_timeout(HTTP_STREAM_IDLE_READ_TIMEOUT);
    match policy {
        HttpProxyPolicy::SystemEnv => {}
        HttpProxyPolicy::Disabled => {
            builder = builder.no_proxy();
        }
        HttpProxyPolicy::Explicit(proxy_url) => {
            let proxy = reqwest::Proxy::all(proxy_url.as_str()).map_err(|error| {
                AnthropicProviderError::invalid_config(format!(
                    "failed to configure proxy {}: {}",
                    proxy_url.redacted(),
                    merry_core::redact_url_userinfo_in_text(&error.to_string())
                ))
            })?;
            // Disable env proxy lookup before adding the explicit proxy so
            // process-global proxy env vars cannot override or break it.
            builder = builder.no_proxy().proxy(proxy);
        }
    }
    builder.build().map_err(|error| {
        AnthropicProviderError::invalid_config(format!(
            "failed to build HTTP client: {}",
            merry_core::redact_url_userinfo_in_text(&error.to_string())
        ))
    })
}

impl ModelProvider for AnthropicProvider {
    fn name(&self) -> &ProviderName {
        self.config.provider_name()
    }

    fn capabilities(&self) -> &ModelCapabilities {
        self.config.capabilities()
    }

    fn file_store(&self) -> Option<Arc<dyn ModelFileStore>> {
        self.config.files_api_enabled().then(|| {
            Arc::new(crate::files::AnthropicFileStore::new(
                self.config.clone(),
                self.client.clone(),
            )) as Arc<dyn ModelFileStore>
        })
    }

    fn tier_spec(&self) -> Option<ProviderTierSpec> {
        Some(AnthropicProviderConfig::tier_spec())
    }

    fn active_tier(&self) -> Option<&'static str> {
        self.config.speed().map(AnthropicSpeed::as_str)
    }

    fn with_tier(&self, tier: Option<&str>) -> Result<Arc<dyn ModelProvider>, ModelError> {
        let parsed = tier
            .map(AnthropicSpeed::new)
            .transpose()
            .map_err(|error| ModelError::invalid_request(error.to_string()))?;
        let config = self.config.clone().with_speed(parsed);
        Ok(Arc::new(Self {
            config,
            client: self.client.clone(),
        }))
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        let span = tracing::debug_span!(
            "runtime.provider.stream",
            event = "runtime.provider.stream",
            provider_name = self.config.provider_name().as_str(),
            model = request.model().as_str(),
            message_count = request.messages().len(),
            tool_count = request.tools().len(),
            continuation_count = request.continuations().len(),
            max_output_tokens = request.generation().max_output_tokens(),
            allow_parallel_tool_calls = request.generation().allow_parallel_tool_calls(),
            endpoint_path = "/v1/messages",
        );
        let stream_span = span.clone();
        Box::pin(
            async move {
                if context.cancellation_token().is_cancelled() {
                    return Err(ModelError::Cancelled);
                }
                let endpoint = messages_endpoint(self.config.base_url())?;
                let endpoint_host = bounded_url_host(&endpoint);
                let (body, uses_files_api) =
                    render_anthropic_request_bytes(&self.config, &request)?;
                tracing::debug!(
                    event = "runtime.provider.request",
                    provider_name = self.config.provider_name().as_str(),
                    model = request.model().as_str(),
                    message_count = request.messages().len(),
                    tool_count = request.tools().len(),
                    continuation_count = request.continuations().len(),
                    endpoint_path = endpoint.path(),
                    "runtime provider request metadata"
                );
                let mut headers = anthropic_request_headers(
                    &self.config,
                    "text/event-stream",
                    context.session_id(),
                );
                if uses_files_api {
                    merge_anthropic_beta(&mut headers, FILES_API_BETA_HEADER);
                }
                let request_builder = attach_resolved_headers(
                    self.client
                        .post(endpoint)
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .body(body),
                    &headers,
                )?;
                let token = context.cancellation_token().clone();
                let response = tokio::select! {
                    () = token.cancelled() => return Err(ModelError::Cancelled),
                    response = request_builder.send() => response.map_err(|error| {
                        map_transport_error(&error, endpoint_host.as_deref())
                    })?,
                };
                let status = response.status();
                if !status.is_success() {
                    let kind = classify_http_status_code(status.as_u16());
                    return Err(map_status_error(
                        response,
                        &token,
                        kind,
                        self.config.provider_name().as_str(),
                    )
                    .await);
                }
                let event_stream = stream::unfold(
                    AnthropicEventStreamState::new(response, token, stream_span),
                    |state| async move { state.next_item().await },
                );
                Ok(merry_llm::receive_model_stream(
                    Box::pin(event_stream),
                    context.cancellation_token(),
                ))
            }
            .instrument(span),
        )
    }
}

struct AnthropicEventStreamState {
    response: reqwest::Response,
    events: AnthropicEventStreamEvents,
    token: tokio_util::sync::CancellationToken,
    span: tracing::Span,
    endpoint_host: Option<String>,
    done: bool,
}

impl AnthropicEventStreamState {
    fn new(
        response: reqwest::Response,
        token: tokio_util::sync::CancellationToken,
        span: tracing::Span,
    ) -> Self {
        let endpoint_host = bounded_url_host(response.url());
        Self {
            response,
            events: AnthropicEventStreamEvents::new(),
            token,
            span,
            endpoint_host,
            done: false,
        }
    }

    async fn next_item(self) -> Option<(Result<ModelEvent, ModelError>, Self)> {
        let span = self.span.clone();
        async move { self.next_item_inner().await }
            .instrument(span)
            .await
    }

    async fn next_item_inner(mut self) -> Option<(Result<ModelEvent, ModelError>, Self)> {
        loop {
            if self.done {
                return None;
            }
            if self.token.is_cancelled() {
                self.done = true;
                return Some((Err(ModelError::Cancelled), self));
            }
            if let Some(event) = self.events.pop_pending() {
                if matches!(event, ModelEvent::Completed { .. }) {
                    self.done = true;
                }
                return Some((Ok(event), self));
            }
            let chunk = tokio::select! {
                () = self.token.cancelled() => {
                    self.done = true;
                    return Some((Err(ModelError::Cancelled), self));
                }
                chunk = self.response.chunk() => chunk,
            };
            match chunk {
                Ok(Some(chunk)) => {
                    if let Err(error) = self.events.parse_bytes_at(&chunk, Instant::now()) {
                        self.done = true;
                        return Some((
                            Err(provider_support::add_stream_endpoint_context(
                                error.into(),
                                ANTHROPIC_PROVIDER_PROTOCOL,
                                self.endpoint_host.as_deref(),
                            )),
                            self,
                        ));
                    }
                }
                Ok(None) => match self.events.finish_stream_and_pop_pending() {
                    Ok(Some(event)) => {
                        if matches!(event, ModelEvent::Completed { .. }) {
                            self.done = true;
                        }
                        return Some((Ok(event), self));
                    }
                    Ok(None) => {
                        self.done = true;
                        return None;
                    }
                    Err(error) => {
                        self.done = true;
                        return Some((
                            Err(provider_support::add_stream_endpoint_context(
                                error.into(),
                                ANTHROPIC_PROVIDER_PROTOCOL,
                                self.endpoint_host.as_deref(),
                            )),
                            self,
                        ));
                    }
                },
                Err(error) => {
                    self.done = true;
                    return Some((
                        Err(map_transport_error(&error, self.endpoint_host.as_deref())),
                        self,
                    ));
                }
            }
        }
    }
}

struct AnthropicEventStreamEvents {
    buffer: SseEventStreamBuffer<AnthropicStreamParser>,
}

impl AnthropicEventStreamEvents {
    fn new() -> Self {
        Self {
            buffer: SseEventStreamBuffer::new(AnthropicStreamParser::new()),
        }
    }

    fn pop_pending(&mut self) -> Option<ModelEvent> {
        self.buffer.pop_pending()
    }

    fn parse_bytes_at(
        &mut self,
        bytes: &[u8],
        received_at: Instant,
    ) -> Result<(), AnthropicProviderError> {
        self.buffer
            .parse_bytes_at(bytes, received_at)
            .map_err(|failure| failure.error)
    }

    fn finish_stream_and_pop_pending(
        &mut self,
    ) -> Result<Option<ModelEvent>, AnthropicProviderError> {
        self.buffer.finish_stream_and_pop_pending()
    }
}

impl SseLineParser for AnthropicStreamParser {
    type Error = AnthropicProviderError;

    fn parse_sse_line_at(
        &mut self,
        line: &str,
        received_at: Instant,
    ) -> Result<Vec<ModelEvent>, AnthropicProviderError> {
        Self::parse_sse_line_at(self, line, received_at)
    }

    fn output_progress(&self) -> Option<ModelOutputProgress> {
        Self::output_progress(self)
    }

    fn finish(&self) -> Result<(), AnthropicProviderError> {
        Self::finish(self)
    }

    fn invalid_utf8_error(error: std::str::Utf8Error) -> AnthropicProviderError {
        AnthropicProviderError::protocol(format!("stream line is not UTF-8: {error}"))
    }

    fn truncated_trailing_line_error(
        &self,
        error: AnthropicProviderError,
    ) -> AnthropicProviderError {
        if matches!(error, AnthropicProviderError::Protocol { .. }) {
            match self.finish() {
                Err(finish_error) => finish_error,
                Ok(()) => error,
            }
        } else {
            error
        }
    }
}

pub(crate) fn merge_anthropic_beta(headers: &mut Vec<ResolvedHttpHeader>, beta: &str) {
    if let Some(h) = headers
        .iter_mut()
        .find(|h| h.name.eq_ignore_ascii_case("anthropic-beta"))
    {
        if !h.value.split(',').any(|t| t.trim() == beta) {
            if !h.value.trim().is_empty() {
                h.value.push(',');
            }
            h.value.push_str(beta);
        }
    } else {
        headers.push(ResolvedHttpHeader {
            name: Cow::Borrowed("anthropic-beta"),
            value: beta.to_owned(),
            sensitive: false,
        });
    }
}

pub(crate) fn anthropic_request_headers(
    config: &AnthropicProviderConfig,
    accept: &'static str,
    session_id: Option<&merry_core::SessionId>,
) -> Vec<ResolvedHttpHeader> {
    let mut headers = vec![
        ResolvedHttpHeader {
            name: Cow::Borrowed("x-api-key"),
            value: config.api_key().to_owned(),
            sensitive: true,
        },
        ResolvedHttpHeader {
            name: Cow::Borrowed("anthropic-version"),
            value: config.api_version().to_owned(),
            sensitive: false,
        },
        ResolvedHttpHeader {
            name: Cow::Borrowed("Accept"),
            value: accept.to_owned(),
            sensitive: false,
        },
        ResolvedHttpHeader {
            name: Cow::Borrowed("User-Agent"),
            value: PROVIDER_USER_AGENT.to_owned(),
            sensitive: false,
        },
    ];
    config.headers().apply_to(&mut headers, session_id);
    headers
}

pub(crate) fn attach_resolved_headers(
    mut request_builder: reqwest::RequestBuilder,
    headers: &[ResolvedHttpHeader],
) -> Result<reqwest::RequestBuilder, AnthropicProviderError> {
    for header in headers {
        let name =
            reqwest::header::HeaderName::from_bytes(header.name.as_bytes()).map_err(|_| {
                AnthropicProviderError::invalid_config(format!(
                    "invalid HTTP header name {:?}",
                    header.name
                ))
            })?;
        let mut value = reqwest::header::HeaderValue::from_str(&header.value).map_err(|_| {
            AnthropicProviderError::invalid_config(format!(
                "invalid HTTP header value for {:?}",
                header.name
            ))
        })?;
        if header.sensitive {
            value.set_sensitive(true);
        }
        request_builder = request_builder.header(name, value);
    }
    Ok(request_builder)
}

pub(crate) fn anthropic_endpoint_url(base_url: &str, leaf: &str) -> Result<reqwest::Url, String> {
    let trimmed = base_url.trim_end_matches('/');
    let mut endpoint = reqwest::Url::parse(trimmed).map_err(|error| error.to_string())?;
    let ends_with_v1 = endpoint
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        == Some("v1");
    {
        let mut segments = endpoint
            .path_segments_mut()
            .map_err(|()| "base URL cannot contain path segments".to_owned())?;
        segments.pop_if_empty();
        if !ends_with_v1 {
            segments.push("v1");
        }
        segments.push(leaf);
    }
    Ok(endpoint)
}

fn messages_endpoint(base_url: &str) -> Result<reqwest::Url, ModelError> {
    anthropic_endpoint_url(base_url, "messages").map_err(|error| {
        AnthropicProviderError::invalid_config(format!(
            "base_url does not form a valid Messages endpoint: {error}"
        ))
        .into()
    })
}

pub(crate) async fn map_status_error(
    response: reqwest::Response,
    token: &tokio_util::sync::CancellationToken,
    default_kind: ProviderErrorKind,
    provider_name: &str,
) -> ModelError {
    let status = response.status();
    let request_host = bounded_url_host(response.url());
    let retry_headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            let value = value.to_str().ok()?;
            Some((name.as_str().to_owned(), value.to_owned()))
        })
        .collect();
    let request_id = response
        .headers()
        .get("request-id")
        .or_else(|| response.headers().get("x-request-id"))
        .and_then(|value| value.to_str().ok())
        .and_then(bounded_provider_metadata);
    let Some(body) = read_bounded_prefix(
        MAX_PROVIDER_ERROR_BODY_BYTES,
        token,
        &mut ReqwestChunkSource(response),
    )
    .await
    else {
        return ModelError::Cancelled;
    };
    let retry_after = extract_http_retry_after(
        status.as_u16(),
        retry_headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
        &body,
    );
    let details = extract_json_error_details(&body);
    let kind = refine_anthropic_http_error_kind(status.as_u16(), default_kind, details.as_ref());
    tracing::warn!(
        event = "runtime.provider.http_error",
        provider_name,
        protocol = "Messages",
        request_host = request_host.as_deref().unwrap_or(""),
        http_status = status.as_u16(),
        error_type = details
            .as_ref()
            .and_then(|details| details.error_type.as_deref())
            .unwrap_or(""),
        error_code = details
            .as_ref()
            .and_then(|details| details.code.as_deref())
            .unwrap_or(""),
        error_message = details
            .as_ref()
            .and_then(|details| details.message.as_deref())
            .unwrap_or(""),
        request_id = request_id.as_deref().unwrap_or(""),
        "provider returned an HTTP error"
    );
    let message = format_http_error_message(
        ANTHROPIC_PROVIDER_PROTOCOL,
        &status,
        request_host.as_deref(),
        details.as_ref(),
        request_id.as_deref(),
    );
    AnthropicProviderError::provider_with_retry_after(kind, message, retry_after).into()
}

fn refine_anthropic_http_error_kind(
    status: u16,
    default_kind: ProviderErrorKind,
    details: Option<&merry_llm::provider_support::ProviderErrorDetails>,
) -> ProviderErrorKind {
    let Some(d) = details else {
        return default_kind;
    };
    let toks = [d.error_type.as_deref(), d.code.as_deref()];
    if toks.contains(&Some("request_too_large")) {
        return ProviderErrorKind::PayloadTooLarge;
    }
    if matches!(status, 400 | 404) {
        let msg = d
            .message
            .as_deref()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if status == 400
            && toks.contains(&Some("invalid_request_error"))
            && crate::parse::is_anthropic_context_length_message(&msg)
        {
            return ProviderErrorKind::ContextLengthExceeded;
        }
        if toks.contains(&Some("file_not_found"))
            || ((status == 404 || msg.contains("not found") || msg.contains("could not find"))
                && msg.contains("file"))
        {
            return ProviderErrorKind::FileNotFound;
        }
    }
    if default_kind == ProviderErrorKind::RateLimited
        && toks.into_iter().flatten().any(|t| {
            matches!(
                t,
                "quota_exceeded"
                    | "usage_limit_reached"
                    | "usage_limit_exceeded"
                    | "insufficient_quota"
            )
        })
    {
        return ProviderErrorKind::QuotaExceeded;
    }
    default_kind
}

pub(crate) fn map_transport_error(
    error: &reqwest::Error,
    request_host: Option<&str>,
) -> ModelError {
    let message = format_transport_error_message(ANTHROPIC_PROVIDER_PROTOCOL, request_host, error);
    tracing::warn!(
        event = "runtime.provider.transport_error",
        protocol = ANTHROPIC_PROVIDER_PROTOCOL,
        request_host = request_host.unwrap_or(""),
        detail = %message,
        "provider transport request failed"
    );
    AnthropicProviderError::provider_with_retry_after(ProviderErrorKind::Unavailable, message, None)
        .into()
}

pub(crate) struct ReqwestChunkSource(pub(crate) reqwest::Response);

impl AsyncByteChunkSource for ReqwestChunkSource {
    type Chunk = Vec<u8>;
    type Error = reqwest::Error;

    async fn next_chunk(&mut self) -> Result<Option<Self::Chunk>, Self::Error> {
        Ok(self.0.chunk().await?.map(|chunk| chunk.to_vec()))
    }
}

pub(crate) fn bounded_url_host(url: &reqwest::Url) -> Option<String> {
    provider_support::bounded_endpoint_host(url.host_str()?, url.port())
}

#[cfg(test)]
mod tests {
    use super::*;
    use merry_llm::{GenerationConfig, ModelContent, ModelMessage, ModelMessageRole, ModelName};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn endpoint_and_error_metadata_are_bounded() {
        assert_eq!(
            messages_endpoint("https://api.example.test")
                .expect("valid endpoint")
                .as_str(),
            "https://api.example.test/v1/messages"
        );
        assert_eq!(
            messages_endpoint("https://opencode.ai/zen/v1///")
                .expect("valid v1-suffixed endpoint")
                .as_str(),
            "https://opencode.ai/zen/v1/messages"
        );
        assert_eq!(
            messages_endpoint("https://api.example.test///")
                .expect("valid multi-slash root endpoint")
                .as_str(),
            "https://api.example.test/v1/messages"
        );
        assert_eq!(
            messages_endpoint("https://api.deepseek.com/anthropic")
                .expect("valid prefixed endpoint")
                .as_str(),
            "https://api.deepseek.com/anthropic/v1/messages"
        );
        let details = extract_json_error_details(
            br#"{"error":{"type":"invalid_request_error","message":"safe server explanation"}}"#,
        )
        .expect("error details should parse");
        assert_eq!(details.error_type.as_deref(), Some("invalid_request_error"));
        assert_eq!(details.message.as_deref(), Some("safe server explanation"));
    }

    #[test]
    fn provider_error_message_includes_host_and_safe_server_details() {
        let body = br#"{
            "error": {
                "type": "invalid_request_error",
                "message": "messages.0.content: text content is required"
            }
        }"#;
        let details = extract_json_error_details(body).expect("error details should parse");
        let message = format_http_error_message(
            ANTHROPIC_PROVIDER_PROTOCOL,
            &reqwest::StatusCode::BAD_REQUEST,
            Some("api.anthropic.example:8443"),
            Some(&details),
            Some("req_abc-123"),
        );

        assert!(message.contains("host api.anthropic.example:8443"));
        assert!(message.contains("HTTP 400"));
        assert!(message.contains("type: invalid_request_error"));
        assert!(message.contains("server error: messages.0.content: text content is required"));
        assert!(message.contains("request_id: req_abc-123"));
    }

    #[test]
    fn provider_error_message_does_not_expose_secret_body_content() {
        let body = br#"{
            "error": {
                "message": "request failed with api_key secret"
            }
        }"#;
        let details = extract_json_error_details(body);
        let message = format_http_error_message(
            ANTHROPIC_PROVIDER_PROTOCOL,
            &reqwest::StatusCode::BAD_REQUEST,
            Some("api.anthropic.example"),
            details.as_ref(),
            None,
        );

        assert!(details.is_none());
        assert!(!message.contains("api_key secret"));
    }

    #[test]
    fn anthropic_model_provider_exposes_speed_spec_active_tier_and_with_tier() {
        let cfg = AnthropicProviderConfig::new("sk-ant-test").unwrap();
        let p = AnthropicProvider::new(cfg).unwrap();
        assert_eq!(p.tier_spec(), Some(AnthropicProviderConfig::tier_spec()));
        assert_eq!(p.active_tier(), None);
        let fast = p.with_tier(Some("fast")).unwrap();
        let std = fast.with_tier(Some("standard")).unwrap();
        assert_eq!(
            (fast.active_tier(), std.active_tier()),
            (Some("fast"), Some("standard"))
        );
        assert_eq!(std.with_tier(None).unwrap().active_tier(), None);
        let err = p.with_tier(Some("ultrafast")).err().unwrap();
        assert_eq!(err.kind(), ProviderErrorKind::InvalidRequest);
    }

    async fn send_anthropic_http_error_fixture(
        status: &'static str,
        extra_headers: &'static str,
        body: &'static [u8],
    ) -> ModelError {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture listener");
        let address = listener.local_addr().expect("fixture address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("fixture accept");
            let mut request = Vec::new();
            let mut buf = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buf).await.expect("fixture read");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..read]);
            }
            let headers = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket
                .write_all(headers.as_bytes())
                .await
                .expect("fixture headers");
            socket.write_all(body).await.expect("fixture body");
        });

        let provider = AnthropicProvider::new(
            AnthropicProviderConfig::new("sk-ant-test")
                .expect("valid config")
                .with_base_url(&format!("http://{address}"))
                .expect("valid base url"),
        )
        .expect("valid provider");
        let request = ModelRequest::new(
            ModelName::new("claude-test").expect("valid model"),
            vec![
                ModelMessage::new(
                    ModelMessageRole::User,
                    ModelContent::text("hello").expect("valid text"),
                )
                .expect("valid user message"),
            ],
            vec![],
            GenerationConfig::default(),
        )
        .expect("valid request");
        let error = provider
            .stream_model(request, ModelStreamContext::default())
            .await
            .err()
            .expect("non-2xx response should fail");
        server.await.expect("fixture task should finish");
        error
    }

    #[tokio::test]
    async fn anthropic_404_and_422_classify_as_invalid_request() {
        for (status, body) in [
            (
                "404 Not Found",
                br#"{"error":{"type":"not_found_error","message":"model not found"}}"#.as_slice(),
            ),
            (
                "422 Unprocessable Entity",
                br#"{"error":{"type":"invalid_request_error","message":"unprocessable payload"}}"#
                    .as_slice(),
            ),
        ] {
            let error = send_anthropic_http_error_fixture(status, "", body).await;
            assert!(
                matches!(
                    error,
                    ModelError::Provider {
                        kind: ProviderErrorKind::InvalidRequest,
                        ..
                    }
                ),
                "expected InvalidRequest for {status}, got {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn anthropic_429_extracts_reset_headers_and_refines_quota_exceeded() {
        for (extra_headers, body, expected_kind, expected_retry_after) in [
            (
                "anthropic-ratelimit-tokens-remaining: 0\r\nanthropic-ratelimit-tokens-reset: 180\r\n",
                br#"{"error":{"type":"rate_limit_error","message":"rate limited"}}"#.as_slice(),
                ProviderErrorKind::RateLimited,
                Some(Duration::from_secs(180)),
            ),
            (
                "Retry-After: 600\r\n",
                br#"{"error":{"type":"quota_exceeded","message":"plan quota exhausted"}}"#
                    .as_slice(),
                ProviderErrorKind::QuotaExceeded,
                Some(Duration::from_secs(600)),
            ),
        ] {
            let error =
                send_anthropic_http_error_fixture("429 Too Many Requests", extra_headers, body)
                    .await;
            assert_eq!(error.kind(), expected_kind);
            assert_eq!(error.retry_after(), expected_retry_after);
        }

        // Non-429 (e.g. 503) must ignore routine ratelimit reset headers, while honoring Retry-After.
        let err_503_ratelimit = send_anthropic_http_error_fixture(
            "503 Service Unavailable",
            "anthropic-ratelimit-tokens-remaining: 0\r\nanthropic-ratelimit-tokens-reset: 55\r\n",
            br#"{"error":{"type":"overloaded_error","message":"overloaded"}}"#,
        )
        .await;
        assert_eq!(err_503_ratelimit.kind(), ProviderErrorKind::Unavailable);
        assert_eq!(err_503_ratelimit.retry_after(), None);

        let err_503_retry_after = send_anthropic_http_error_fixture(
            "503 Service Unavailable",
            "Retry-After: 5\r\n",
            br#"{"error":{"type":"overloaded_error","message":"overloaded"}}"#,
        )
        .await;
        assert_eq!(err_503_retry_after.kind(), ProviderErrorKind::Unavailable);
        assert_eq!(
            err_503_retry_after.retry_after(),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn anthropic_trailing_sse_error_without_newline_preserves_error_classification() {
        let mut events = AnthropicEventStreamEvents::new();
        events
            .parse_bytes_at(
                br#"data: {"type":"error","error":{"type":"invalid_request_error","message":"bad field"}}"#,
                Instant::now(),
            )
            .expect("buffered trailing line");
        let err: ModelError = events
            .finish_stream_and_pop_pending()
            .expect_err("error frame must fail")
            .into();
        assert_eq!(err.kind(), ProviderErrorKind::InvalidRequest);
    }

    #[test]
    fn anthropic_headers_and_extra_body_merge_replace_and_redact() {
        use merry_core::SessionId;
        use merry_llm::{ProviderExtraBody, ProviderHeaders, ReasoningEffort};
        use serde_json::json;
        use std::collections::BTreeMap;

        let cfg = AnthropicProviderConfig::new("sk-ant-orig")
            .unwrap()
            .with_headers(
                ProviderHeaders::new([
                    ("anthropic-beta", "context-1m-2025-08-07"),
                    ("User-Agent", "custom-anthropic/1.0"),
                    ("x-api-key", "sk-override-key"),
                    ("x-session", "${session_id}"),
                ])
                .unwrap(),
            )
            .with_extra_body(
                ProviderExtraBody::new(BTreeMap::from([
                    ("output_config".into(), json!({ "custom_flag": true })),
                    ("metadata".into(), json!({ "tenant": "acme" })),
                ]))
                .unwrap(),
            );
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("sk-override-key") && !debug.contains("acme"));

        let sid = SessionId::new("ant-sess-99").unwrap();
        let headers = anthropic_request_headers(&cfg, "text/event-stream", Some(&sid));
        let find = |k: &str| {
            headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(k))
                .map(|h| h.value.as_str())
        };
        assert_eq!(find("anthropic-beta"), Some("context-1m-2025-08-07"));
        assert_eq!(find("User-Agent"), Some("custom-anthropic/1.0"));
        assert_eq!(find("x-api-key"), Some("sk-override-key"));
        assert_eq!(find("x-session"), Some("ant-sess-99"));
        assert_eq!(
            headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case("user-agent"))
                .count(),
            1
        );

        let request = ModelRequest::new(
            ModelName::new("claude-test").unwrap(),
            vec![
                ModelMessage::new(ModelMessageRole::User, ModelContent::text("hi").unwrap())
                    .unwrap(),
            ],
            vec![],
            GenerationConfig::default()
                .with_reasoning_effort(Some(ReasoningEffort::new("high").unwrap())),
        )
        .unwrap();
        let body = crate::render::render_anthropic_request(&cfg, &request).unwrap();
        assert_eq!(body["output_config"]["effort"], json!("high"));
        assert_eq!(body["output_config"]["custom_flag"], json!(true));
        assert_eq!(body["metadata"]["tenant"], json!("acme"));
    }
}
