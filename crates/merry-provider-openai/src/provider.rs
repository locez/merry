//! Provider implementation for the OpenAI Responses adapter.

use crate::{
    OpenAiAuth, OpenAiProtocol, OpenAiProviderConfig, OpenAiProviderError, OpenAiServiceTier,
    chat_completions::parse::ChatStreamParser,
    parse::ResponsesStreamParser,
    siwc_error::{
        extract_openai_error_details, is_terminal_siwc_auth_code, map_auth_token_error_to_model,
        refine_http_error,
    },
};
use futures_util::stream;
use merry_core::{HttpProxyPolicy, ProviderName};
use merry_llm::{
    AuthTokenError, BearerTokenRefresh, ModelCapabilities, ModelError, ModelEvent,
    ModelEventStream, ModelFileStore, ModelOutputProgress, ModelProvider, ModelProviderFuture,
    ModelRequest, ModelStreamContext, ProviderErrorKind, ProviderTierSpec, ResolvedHttpHeader,
    provider_support::{
        self, AsyncByteChunkSource, MAX_PROVIDER_ERROR_BODY_BYTES, ProviderErrorDetails,
        SseEventStreamBuffer, SseLineParser, bounded_provider_metadata, classify_http_status_code,
        extract_http_retry_after, format_http_error_message, format_transport_error_message,
        model_event_category, read_bounded_prefix, validate_required_config_text,
    },
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

mod request;
pub(crate) use request::openai_headers;
use request::{build_and_trace_openai_http_request, request_headers};

/// Config-backed OpenAI-compatible provider.
#[derive(Debug, Clone)]
pub struct OpenAiProvider {
    config: OpenAiProviderConfig,
    pub(crate) client: reqwest::Client,
}

impl OpenAiProvider {
    /// Creates a provider from validated config, constructing its HTTP client
    /// according to [`OpenAiProviderConfig::proxy_policy`].
    pub fn new(config: OpenAiProviderConfig) -> Result<Self, OpenAiProviderError> {
        if config.is_chatgpt_plan() {
            if config.protocol() != OpenAiProtocol::Responses {
                return Err(OpenAiProviderError::invalid_config(
                    "ChatGPT plan auth only supports the Responses protocol",
                ));
            }
            if config.organization().is_some() {
                return Err(OpenAiProviderError::invalid_config(
                    "organization is not supported for ChatGPT plan auth",
                ));
            }
            if config.project().is_some() {
                return Err(OpenAiProviderError::invalid_config(
                    "project is not supported for ChatGPT plan auth",
                ));
            }
            if !config.headers().is_empty() {
                return Err(OpenAiProviderError::invalid_config(
                    "custom headers are not supported for ChatGPT plan auth",
                ));
            }
            if !config.extra_body().is_empty() {
                return Err(OpenAiProviderError::invalid_config(
                    "extra_body is not supported for ChatGPT plan auth",
                ));
            }
        }
        let client = build_http_client(config.proxy_policy())?;
        Ok(Self { config, client })
    }

    /// Returns the provider configuration.
    #[must_use]
    pub fn config(&self) -> &OpenAiProviderConfig {
        &self.config
    }
}

pub(crate) async fn resolve_bearer_token(
    auth: &OpenAiAuth,
    refresh: BearerTokenRefresh,
    cancellation_token: &CancellationToken,
) -> Result<String, AuthTokenError> {
    match auth {
        OpenAiAuth::ApiKey(api_key) => Ok(api_key.clone()),
        OpenAiAuth::ChatGptPlan(provider) => {
            if cancellation_token.is_cancelled() {
                return Err(AuthTokenError::Cancelled);
            }
            let token = tokio::select! {
                biased;
                () = cancellation_token.cancelled() => return Err(AuthTokenError::Cancelled),
                result = provider.bearer_token(refresh) => result?,
            };
            validate_required_config_text("bearer_token", &token).map_err(|_| {
                AuthTokenError::reauth_required("bearer token provider returned an invalid token")
            })?;
            if !token.is_ascii()
                || reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).is_err()
            {
                return Err(AuthTokenError::reauth_required(
                    "bearer token provider returned a non-ASCII token",
                ));
            }
            Ok(token)
        }
    }
}

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const HTTP_STREAM_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) fn build_http_client_builder(
    policy: &HttpProxyPolicy,
) -> Result<reqwest::ClientBuilder, OpenAiProviderError> {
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
                OpenAiProviderError::invalid_config(format!(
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
    Ok(builder)
}

fn build_http_client(policy: &HttpProxyPolicy) -> Result<reqwest::Client, OpenAiProviderError> {
    build_http_client_builder(policy)?.build().map_err(|error| {
        OpenAiProviderError::invalid_config(format!(
            "failed to build HTTP client: {}",
            merry_core::redact_url_userinfo_in_text(&error.to_string())
        ))
    })
}

impl ModelProvider for OpenAiProvider {
    fn name(&self) -> &ProviderName {
        self.config.provider_name()
    }

    fn capabilities(&self) -> &ModelCapabilities {
        self.config.capabilities()
    }

    fn file_store(&self) -> Option<Arc<dyn ModelFileStore>> {
        self.config.files_api_enabled().then(|| {
            Arc::new(crate::files::OpenAiFileStore::new(
                self.config.clone(),
                self.client.clone(),
            )) as Arc<dyn ModelFileStore>
        })
    }

    fn tier_spec(&self) -> Option<ProviderTierSpec> {
        Some(self.config.tier_spec())
    }

    fn active_tier(&self) -> Option<&'static str> {
        self.config.service_tier().map(OpenAiServiceTier::as_str)
    }

    fn with_tier(&self, tier: Option<&str>) -> Result<Arc<dyn ModelProvider>, ModelError> {
        let parsed = tier
            .map(OpenAiServiceTier::new)
            .transpose()
            .map_err(|error| ModelError::invalid_request(error.to_string()))?;
        let config = self
            .config
            .clone()
            .with_service_tier(parsed)
            .map_err(|error| ModelError::invalid_request(error.to_string()))?;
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
        let stream_span = tracing::debug_span!(
            "runtime.provider.stream",
            event = "runtime.provider.stream",
            provider_name = self.config.provider_name().as_str(),
            model = request.model().as_str(),
            message_count = request.messages().len(),
            tool_count = request.tools().len(),
            continuation_count = request.continuations().len(),
            max_output_tokens = request.generation().max_output_tokens(),
            allow_parallel_tool_calls = request.generation().allow_parallel_tool_calls(),
            endpoint_path = tracing::field::Empty,
        );
        let event_stream_span = stream_span.clone();

        Box::pin(
            async move {
                if context.cancellation_token().is_cancelled() {
                    tracing::debug!("openai stream setup cancelled");
                    return Err(ModelError::Cancelled);
                }

                let token = context.cancellation_token().clone();
                let bearer_token =
                    resolve_bearer_token(self.config.auth(), BearerTokenRefresh::IfNeeded, &token)
                        .await
                        .map_err(map_auth_token_error_to_model)?;

                let http_request = build_and_trace_openai_http_request(
                    &self.config,
                    &bearer_token,
                    &request,
                    &context,
                    &event_stream_span,
                )?;
                tracing::trace!(event = "runtime.provider.request.rendered");
                let endpoint_host = bounded_url_host(&http_request.endpoint);
                let protocol = self.config.protocol();

                let response = send_openai_http_request(
                    &self.client,
                    &http_request.endpoint,
                    &http_request.body,
                    &http_request.headers,
                    &token,
                    protocol,
                    endpoint_host.as_deref(),
                )
                .await?;

                let response = if response.status() == reqwest::StatusCode::UNAUTHORIZED
                    && self.config.is_chatgpt_plan()
                {
                    let parsed = read_status_error_payload(response, &token).await?;
                    if is_terminal_siwc_auth_code(
                        parsed
                            .details
                            .as_ref()
                            .and_then(|details| details.code.as_deref()),
                    ) {
                        return Err(finalize_status_error(
                            parsed,
                            self.config.protocol(),
                            self.config.provider_name().as_str(),
                            true,
                        ));
                    }

                    let refreshed_token = resolve_bearer_token(
                        self.config.auth(),
                        BearerTokenRefresh::AfterRejection {
                            rejected_token: bearer_token,
                        },
                        &token,
                    )
                    .await
                    .map_err(map_auth_token_error_to_model)?;
                    let retry_headers =
                        request_headers(&self.config, &refreshed_token, context.session_id());
                    send_openai_http_request(
                        &self.client,
                        &http_request.endpoint,
                        &http_request.body,
                        &retry_headers,
                        &token,
                        protocol,
                        endpoint_host.as_deref(),
                    )
                    .await?
                } else {
                    response
                };

                let status = response.status();
                if status.is_success() {
                    tracing::debug!("openai http status received and classified");
                } else {
                    tracing::debug!("openai http status received and classified");
                    let parsed = read_status_error_payload(response, &token).await?;
                    return Err(finalize_status_error(
                        parsed,
                        self.config.protocol(),
                        self.config.provider_name().as_str(),
                        self.config.is_chatgpt_plan(),
                    ));
                }

                let event_stream = stream::unfold(
                    OpenAiEventStreamState::new(
                        response,
                        token,
                        event_stream_span,
                        self.config.protocol(),
                    ),
                    |state| async move { state.next_item().await },
                );
                let event_stream: ModelEventStream = Box::pin(event_stream);
                tracing::debug!("openai event stream created");
                Ok(merry_llm::receive_model_stream(
                    event_stream,
                    context.cancellation_token(),
                ))
            }
            .instrument(stream_span),
        )
    }
}

struct OpenAiEventStreamState {
    response: reqwest::Response,
    events: OpenAiEventStreamEvents,
    cancellation_token: tokio_util::sync::CancellationToken,
    span: tracing::Span,
    endpoint_host: Option<String>,
    protocol: OpenAiProtocol,
    done: bool,
}

impl OpenAiEventStreamState {
    fn new(
        response: reqwest::Response,
        cancellation_token: tokio_util::sync::CancellationToken,
        span: tracing::Span,
        protocol: OpenAiProtocol,
    ) -> Self {
        let endpoint_host = bounded_url_host(response.url());
        Self {
            response,
            events: OpenAiEventStreamEvents::new(protocol),
            cancellation_token,
            span,
            endpoint_host,
            protocol,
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

            if self.cancellation_token.is_cancelled() {
                tracing::debug!("openai stream cancelled");
                self.done = true;
                return Some((Err(ModelError::Cancelled), self));
            }

            if let Some(event) = self.events.pop_pending() {
                self.trace_pending_event(&event);
                return Some((Ok(event), self));
            }

            let chunk = tokio::select! {
                () = self.cancellation_token.cancelled() => {
                    tracing::debug!("openai stream cancelled");
                    self.done = true;
                    return Some((Err(ModelError::Cancelled), self));
                }
                chunk = self.response.chunk() => chunk,
            };

            match chunk {
                Ok(Some(chunk)) => {
                    let received_at = Instant::now();
                    tracing::trace!(
                        chunk_byte_length = chunk.len(),
                        "openai stream chunk received"
                    );
                    if let Err(error) = self.events.parse_bytes_at(chunk.as_ref(), received_at) {
                        tracing::debug!("openai stream protocol error");
                        self.done = true;
                        return Some((
                            Err(provider_support::add_stream_endpoint_context(
                                error.into(),
                                openai_provider_protocol(self.protocol),
                                self.endpoint_host.as_deref(),
                            )),
                            self,
                        ));
                    }
                }
                Ok(None) => match self.events.finish_stream_and_pop_pending() {
                    Ok(Some(event)) => {
                        self.trace_pending_event(&event);
                        return Some((Ok(event), self));
                    }
                    Ok(None) => {
                        self.done = true;
                        return None;
                    }
                    Err(error) => {
                        tracing::debug!("openai stream protocol error");
                        self.done = true;
                        return Some((
                            Err(provider_support::add_stream_endpoint_context(
                                error.into(),
                                openai_provider_protocol(self.protocol),
                                self.endpoint_host.as_deref(),
                            )),
                            self,
                        ));
                    }
                },
                Err(error) => {
                    tracing::debug!("openai stream transport error");
                    self.done = true;
                    return Some((
                        Err(map_transport_error(
                            &error,
                            self.protocol,
                            self.endpoint_host.as_deref(),
                        )),
                        self,
                    ));
                }
            }
        }
    }

    fn trace_pending_event(&mut self, event: &ModelEvent) {
        tracing::trace!(
            pending_event_category = model_event_category(event),
            "openai stream pending event"
        );
        if matches!(event, ModelEvent::Completed { .. }) {
            tracing::debug!("openai stream completed");
            self.done = true;
        }
    }
}

struct OpenAiEventStreamEvents {
    buffer: SseEventStreamBuffer<OpenAiStreamParser>,
}

impl OpenAiEventStreamEvents {
    fn new(protocol: OpenAiProtocol) -> Self {
        let parser = match protocol {
            OpenAiProtocol::Responses => {
                OpenAiStreamParser::Responses(ResponsesStreamParser::new())
            }
            OpenAiProtocol::ChatCompletions => {
                OpenAiStreamParser::ChatCompletions(ChatStreamParser::new())
            }
        };
        Self {
            buffer: SseEventStreamBuffer::new(parser),
        }
    }

    fn pop_pending(&mut self) -> Option<ModelEvent> {
        self.buffer.pop_pending()
    }

    #[cfg(test)]
    fn parse_bytes(&mut self, bytes: &[u8]) -> Result<(), OpenAiProviderError> {
        self.parse_bytes_at(bytes, Instant::now())
    }

    fn parse_bytes_at(
        &mut self,
        bytes: &[u8],
        received_at: Instant,
    ) -> Result<(), OpenAiProviderError> {
        self.buffer
            .parse_bytes_at(bytes, received_at)
            .map_err(|failure| {
                tracing::debug!(
                    chunk_byte_length = bytes.len(),
                    chunk_byte_offset = failure.chunk_byte_offset,
                    buffered_line_byte_length = failure.buffered_line_byte_length,
                    "openai stream SSE line rejected"
                );
                failure.error
            })
    }

    #[cfg(test)]
    fn finish_stream(&mut self) -> Result<(), OpenAiProviderError> {
        self.buffer.finish_stream()
    }

    fn finish_stream_and_pop_pending(&mut self) -> Result<Option<ModelEvent>, OpenAiProviderError> {
        self.buffer.finish_stream_and_pop_pending()
    }
}

enum OpenAiStreamParser {
    Responses(ResponsesStreamParser),
    ChatCompletions(ChatStreamParser),
}

impl SseLineParser for OpenAiStreamParser {
    type Error = OpenAiProviderError;

    fn parse_sse_line_at(
        &mut self,
        line: &str,
        received_at: Instant,
    ) -> Result<Vec<ModelEvent>, OpenAiProviderError> {
        match self {
            Self::Responses(parser) => parser.parse_sse_line_at(line, received_at),
            Self::ChatCompletions(parser) => parser.parse_sse_line_at(line, received_at),
        }
    }

    fn output_progress(&self) -> Option<ModelOutputProgress> {
        match self {
            Self::Responses(parser) => parser.output_progress(),
            Self::ChatCompletions(parser) => parser.output_progress(),
        }
    }

    fn finish(&self) -> Result<(), OpenAiProviderError> {
        match self {
            Self::Responses(parser) => parser.finish(),
            Self::ChatCompletions(parser) => parser.finish(),
        }
    }

    fn invalid_utf8_error(error: std::str::Utf8Error) -> OpenAiProviderError {
        OpenAiProviderError::protocol(format!("stream line is not valid UTF-8: {error}"))
    }

    fn truncated_trailing_line_error(&self, error: OpenAiProviderError) -> OpenAiProviderError {
        if matches!(error, OpenAiProviderError::Protocol { .. }) {
            match self.finish() {
                Err(finish_error) => finish_error,
                Ok(()) => error,
            }
        } else {
            error
        }
    }
}

pub(crate) fn attach_resolved_headers(
    mut request_builder: reqwest::RequestBuilder,
    headers: &[ResolvedHttpHeader],
) -> Result<reqwest::RequestBuilder, OpenAiProviderError> {
    for header in headers {
        let name =
            reqwest::header::HeaderName::from_bytes(header.name.as_bytes()).map_err(|_| {
                OpenAiProviderError::invalid_config(format!(
                    "invalid HTTP header name {:?}",
                    header.name
                ))
            })?;
        let mut value = reqwest::header::HeaderValue::from_str(&header.value).map_err(|_| {
            OpenAiProviderError::invalid_config(format!(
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

async fn send_openai_http_request(
    client: &reqwest::Client,
    endpoint: &reqwest::Url,
    body: &[u8],
    headers: &[ResolvedHttpHeader],
    token: &CancellationToken,
    protocol: OpenAiProtocol,
    endpoint_host: Option<&str>,
) -> Result<reqwest::Response, ModelError> {
    let request_builder = attach_resolved_headers(
        client
            .post(endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_vec()),
        headers,
    )?;
    tracing::debug!("openai http send start");
    tokio::select! {
        () = token.cancelled() => {
            tracing::debug!("openai stream setup cancelled");
            Err(ModelError::Cancelled)
        }
        response = request_builder.send() => response.map_err(|error| {
            map_transport_error(&error, protocol, endpoint_host)
        }),
    }
}

pub(crate) struct ParsedHttpErrorPayload {
    pub(crate) status: reqwest::StatusCode,
    request_host: Option<String>,
    retry_after: Option<Duration>,
    request_id: Option<String>,
    pub(crate) details: Option<ProviderErrorDetails>,
}

pub(crate) async fn read_status_error_payload(
    response: reqwest::Response,
    cancellation_token: &CancellationToken,
) -> Result<ParsedHttpErrorPayload, ModelError> {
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
    let request_id = ["x-request-id", "request-id", "openai-request-id"]
        .into_iter()
        .find_map(|name| response.headers().get(name))
        .and_then(|value| value.to_str().ok())
        .and_then(bounded_provider_metadata);
    let Some(body) = read_bounded_prefix(
        MAX_PROVIDER_ERROR_BODY_BYTES,
        cancellation_token,
        &mut ReqwestChunkSource(response),
    )
    .await
    else {
        tracing::debug!("openai stream setup cancelled");
        return Err(ModelError::Cancelled);
    };
    let retry_after = extract_http_retry_after(
        status.as_u16(),
        retry_headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
        &body,
    );
    let details = extract_openai_error_details(&body);
    Ok(ParsedHttpErrorPayload {
        status,
        request_host,
        retry_after,
        request_id,
        details,
    })
}

pub(crate) fn finalize_status_error(
    payload: ParsedHttpErrorPayload,
    protocol: OpenAiProtocol,
    provider_name: &str,
    is_chatgpt_plan: bool,
) -> ModelError {
    let default_kind = classify_http_status_code(payload.status.as_u16());
    let (kind, details) = refine_http_error(
        payload.status.as_u16(),
        default_kind,
        payload.details,
        is_chatgpt_plan,
    );
    let protocol_name = openai_protocol_name(protocol);
    tracing::warn!(
        event = "runtime.provider.http_error",
        provider_name,
        protocol = protocol_name,
        request_host = payload.request_host.as_deref().unwrap_or(""),
        http_status = payload.status.as_u16(),
        error_type = details
            .as_ref()
            .and_then(|details| details.error_type.as_deref())
            .unwrap_or(""),
        error_code = details
            .as_ref()
            .and_then(|details| details.code.as_deref())
            .unwrap_or(""),
        error_param = details
            .as_ref()
            .and_then(|details| details.param.as_deref())
            .unwrap_or(""),
        error_message = details
            .as_ref()
            .and_then(|details| details.message.as_deref())
            .unwrap_or(""),
        request_id = payload.request_id.as_deref().unwrap_or(""),
        "provider returned an HTTP error"
    );
    let message = format_http_error_message(
        openai_provider_protocol(protocol),
        &payload.status,
        payload.request_host.as_deref(),
        details.as_ref(),
        payload.request_id.as_deref(),
    );

    ModelError::from(OpenAiProviderError::provider_with_retry_after(
        kind,
        message,
        payload.retry_after,
    ))
}

pub(crate) fn map_transport_error(
    error: &reqwest::Error,
    protocol: OpenAiProtocol,
    request_host: Option<&str>,
) -> ModelError {
    let protocol_name = openai_provider_protocol(protocol);
    let message = format_transport_error_message(protocol_name, request_host, error);
    tracing::warn!(
        event = "runtime.provider.transport_error",
        protocol = protocol_name,
        request_host = request_host.unwrap_or(""),
        detail = %message,
        "provider transport request failed"
    );
    ModelError::from(OpenAiProviderError::provider(
        ProviderErrorKind::Unavailable,
        message,
    ))
}

const fn openai_protocol_name(protocol: OpenAiProtocol) -> &'static str {
    match protocol {
        OpenAiProtocol::Responses => "Responses",
        OpenAiProtocol::ChatCompletions => "Chat Completions",
    }
}

const fn openai_provider_protocol(protocol: OpenAiProtocol) -> &'static str {
    match protocol {
        OpenAiProtocol::Responses => "OpenAI Responses",
        OpenAiProtocol::ChatCompletions => "OpenAI Chat Completions",
    }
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
mod tests;
