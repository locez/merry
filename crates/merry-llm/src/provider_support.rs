//! Protocol-agnostic HTTP, SSE, redaction, and error-formatting helpers shared
//! by concrete provider adapters without introducing HTTP client dependencies
//! into `merry-llm`.

mod retry_after;
pub use retry_after::{
    extract_http_retry_after, extract_retry_after_from_json_value, parse_retry_after_seconds,
};

use crate::{
    ModelCatalogErrorKind, ModelError, ModelEvent, ModelOutputProgress, ProviderErrorKind,
};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::VecDeque, fmt, str::Utf8Error, time::Instant};
use tokio_util::sync::CancellationToken;

/// Maximum number of bytes read from an HTTP error response body for safe
/// structured diagnostic extraction.
pub const MAX_PROVIDER_ERROR_BODY_BYTES: usize = 8 * 1024;

/// Maximum number of bytes accepted for a single model-catalog HTTP response
/// body.
pub const MAX_MODEL_CATALOG_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Lossy optional field deserializer: returns `Ok(None)` when the field is
/// missing, null, or fails to deserialize into `T`, so non-standard optional
/// metadata never breaks model discovery or registry parsing.
pub fn deserialize_lossy_opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| serde_json::from_value::<T>(value).ok()))
}

/// Maximum number of entries accepted from a provider model catalog.
pub const MAX_MODEL_CATALOG_ENTRIES: usize = 10_000;

/// Standard `User-Agent` header value sent by Merry provider adapters.
pub const PROVIDER_USER_AGENT: &str = concat!("merry/", env!("CARGO_PKG_VERSION"));

const MAX_ENDPOINT_HOST_CHARS: usize = 256;
const MAX_PROVIDER_METADATA_BYTES: usize = 128;
const MAX_PROVIDER_ERROR_MESSAGE_CHARS: usize = 1_024;
const MAX_TRANSPORT_ERROR_CAUSE_DEPTH: usize = 8;

const BOUNDARY_SECRET_MARKERS: [&str; 2] = ["sk-", "rk-"];
const SUBSTRING_SECRET_MARKERS: [&str; 6] = [
    "bearer ",
    "api_key",
    "apikey",
    "access_token",
    "password",
    "secret",
];

/// Classifies an HTTP status code from a model streaming/inference endpoint
/// into a provider-neutral [`ProviderErrorKind`].
#[must_use]
pub const fn classify_http_status_code(status_code: u16) -> ProviderErrorKind {
    match status_code {
        401 | 403 => ProviderErrorKind::Authentication,
        408 => ProviderErrorKind::Unavailable,
        413 => ProviderErrorKind::PayloadTooLarge,
        429 => ProviderErrorKind::RateLimited,
        400..=499 => ProviderErrorKind::InvalidRequest,
        500..=599 => ProviderErrorKind::Unavailable,
        _ => ProviderErrorKind::Other,
    }
}

/// Classifies an HTTP status code from a model-catalog endpoint into a
/// provider-neutral [`ModelCatalogErrorKind`].
#[must_use]
pub const fn classify_model_catalog_status_code(status_code: u16) -> ModelCatalogErrorKind {
    match status_code {
        404 | 405 | 501 => ModelCatalogErrorKind::Unsupported,
        401 | 403 => ModelCatalogErrorKind::Authentication,
        429 => ModelCatalogErrorKind::RateLimited,
        _ => ModelCatalogErrorKind::Transport,
    }
}

/// Validates a single URL path segment for a provider file identifier.
pub fn validate_file_id_segment(id: &str) -> Result<(), ModelError> {
    let ok = !id.is_empty()
        && id.len() <= 256
        && !matches!(id, "." | "..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b));
    ok.then_some(())
        .ok_or_else(|| ModelError::invalid_request("invalid provider file_id segment"))
}

/// Computes a deterministic, non-secret provider file-cache scope fingerprint.
#[must_use]
pub fn build_provider_scope(
    prefix: &str,
    base_url: &str,
    extra: Option<&str>,
    secret: Option<&str>,
) -> String {
    let url = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
    let raw = format!(
        "{prefix}\0{url}\0{}\0{}",
        extra.unwrap_or(""),
        secret.unwrap_or("")
    );
    format!("{prefix}:{}", &crate::sha256_hex(raw.as_bytes())[..16])
}

/// Returns a redacted representation of a secret suitable for diagnostics.
///
/// Secrets of 4 characters or fewer are replaced entirely with `<redacted>`.
/// Longer secrets reveal at most the first 3 and last 4 non-overlapping
/// characters.
#[must_use]
pub fn redact_secret(secret: &str) -> String {
    let char_count = secret.chars().count();
    if char_count <= 4 {
        return "<redacted>".to_owned();
    }

    let prefix: String = secret.chars().take(3).collect();
    let suffix_len = 4.min(char_count.saturating_sub(3));
    let suffix: String = secret
        .chars()
        .skip(char_count - suffix_len)
        .take(suffix_len)
        .collect();

    format!("{prefix}...{suffix}")
}

/// Validates that a required provider configuration text field is non-blank,
/// trimmed, and free of control characters.
pub fn validate_required_config_text(field: &'static str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must not be blank"));
    }
    if value.trim() != value {
        return Err(format!(
            "{field} must not have leading or trailing whitespace"
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters"));
    }
    Ok(())
}

/// Formats and bounds an endpoint host and optional port for diagnostics.
#[must_use]
pub fn bounded_endpoint_host(host: &str, port: Option<u16>) -> Option<String> {
    let value = match port {
        Some(port) if host.contains(':') => format!("[{host}]:{port}"),
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    (!value.is_empty() && value.chars().count() <= MAX_ENDPOINT_HOST_CHARS).then_some(value)
}

/// Returns a sanitized, bounded error message or `None` if it appears to
/// contain credential or secret material.
#[must_use]
pub fn bounded_provider_error_message(value: &str) -> Option<String> {
    let scrubbed = merry_core::redact_url_userinfo_in_text(value);
    let lower = scrubbed.to_ascii_lowercase();
    if contains_secret_marker(&lower) {
        return None;
    }

    let sanitized: String = scrubbed
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let message = sanitized.trim();
    (!message.is_empty()).then(|| {
        message
            .chars()
            .take(MAX_PROVIDER_ERROR_MESSAGE_CHARS)
            .collect()
    })
}

fn contains_secret_marker(lower: &str) -> bool {
    SUBSTRING_SECRET_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
        || BOUNDARY_SECRET_MARKERS
            .iter()
            .any(|marker| contains_at_token_boundary(lower, marker))
}

fn contains_at_token_boundary(haystack: &str, needle: &str) -> bool {
    haystack.match_indices(needle).any(|(idx, _)| {
        haystack[..idx]
            .chars()
            .next_back()
            .is_none_or(|prev| !prev.is_ascii_alphanumeric())
    })
}

/// Returns a bounded ASCII metadata token (`type`, `code`, `param`,
/// `request_id`) when it contains only safe identifier characters.
#[must_use]
pub fn bounded_provider_metadata(value: &str) -> Option<String> {
    (!value.is_empty()
        && value.len() <= MAX_PROVIDER_METADATA_BYTES
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._-:/".contains(character)))
    .then(|| value.to_owned())
}

/// Safe, sanitized structured fields extracted from a provider JSON error body.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProviderErrorDetails {
    /// Bounded provider error `type` identifier.
    pub error_type: Option<String>,
    /// Bounded provider error `code` identifier.
    pub code: Option<String>,
    /// Bounded provider error `param` identifier.
    pub param: Option<String>,
    /// Sanitized provider error `message`.
    pub message: Option<String>,
}

/// Extracts bounded error metadata from a standard `{"error": {...}}` JSON
/// response body.
#[must_use]
pub fn extract_json_error_details(body: &[u8]) -> Option<ProviderErrorDetails> {
    let value = serde_json::from_slice::<Value>(body).ok()?;
    let error = value.get("error")?;
    let details = ProviderErrorDetails {
        error_type: error
            .get("type")
            .and_then(Value::as_str)
            .and_then(bounded_provider_metadata),
        code: error
            .get("code")
            .and_then(Value::as_str)
            .and_then(bounded_provider_metadata),
        param: error
            .get("param")
            .and_then(Value::as_str)
            .and_then(bounded_provider_metadata),
        message: error
            .get("message")
            .and_then(Value::as_str)
            .and_then(bounded_provider_error_message),
    };
    (details.error_type.is_some()
        || details.code.is_some()
        || details.param.is_some()
        || details.message.is_some())
    .then_some(details)
}

/// Formats an HTTP error diagnostic string for a provider protocol.
#[must_use]
pub fn format_http_error_message(
    provider_protocol: &str,
    status_display: &dyn fmt::Display,
    request_host: Option<&str>,
    details: Option<&ProviderErrorDetails>,
    request_id: Option<&str>,
) -> String {
    let mut message = request_host.map_or_else(
        || format!("{provider_protocol} request returned HTTP {status_display}"),
        |host| format!("{provider_protocol} request to host {host} returned HTTP {status_display}"),
    );
    if let Some(details) = details {
        if let Some(error_type) = details.error_type.as_deref() {
            message.push_str(&format!(" (type: {error_type})"));
        }
        if let Some(code) = details.code.as_deref() {
            message.push_str(&format!(" (code: {code})"));
        }
        if let Some(param) = details.param.as_deref() {
            message.push_str(&format!(" (param: {param})"));
        }
        if let Some(provider_message) = details.message.as_deref() {
            message.push_str(&format!(" (server error: {provider_message})"));
        }
    }
    if let Some(request_id) = request_id {
        message.push_str(&format!(" (request_id: {request_id})"));
    }
    message
}

/// Formats a transport error diagnostic string for a provider protocol,
/// including a bounded, sanitized `std::error::Error::source()` chain so
/// underlying DNS, socket, TLS, or proxy failures remain visible.
#[must_use]
pub fn format_transport_error_message(
    provider_protocol: &str,
    request_host: Option<&str>,
    error: &dyn std::error::Error,
) -> String {
    let detail = format_error_source_chain(error);
    request_host.map_or_else(
        || format!("{provider_protocol} transport failed: {detail}"),
        |host| {
            format!("{provider_protocol} request to host {host} failed during transport: {detail}")
        },
    )
}

fn format_error_source_chain(error: &dyn std::error::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current: Option<&dyn std::error::Error> = Some(error);
    let mut depth = 0usize;
    while let Some(err) = current {
        if depth > MAX_TRANSPORT_ERROR_CAUSE_DEPTH {
            break;
        }
        let raw = err.to_string();
        let segment = if raw.trim().is_empty() {
            None
        } else {
            Some(bounded_provider_error_message(&raw).unwrap_or_else(|| "<redacted>".to_owned()))
        };
        if let Some(segment) = segment
            && parts.last().map(String::as_str) != Some(segment.as_str())
        {
            parts.push(segment);
        }
        current = err.source();
        depth += 1;
    }

    if parts.is_empty() {
        return "unknown transport error".to_owned();
    }

    let joined = parts.join(": ");
    if joined.chars().count() <= MAX_PROVIDER_ERROR_MESSAGE_CHARS {
        joined
    } else {
        let mut truncated: String = joined
            .chars()
            .take(MAX_PROVIDER_ERROR_MESSAGE_CHARS.saturating_sub(3))
            .collect();
        truncated.push_str("...");
        truncated
    }
}

/// Prefixes a stream-time [`ModelError`] with provider protocol and endpoint
/// host context when a host is available.
#[must_use]
pub fn add_stream_endpoint_context(
    error: ModelError,
    provider_protocol: &str,
    request_host: Option<&str>,
) -> ModelError {
    let Some(host) = request_host else {
        return error;
    };
    let prefix = format!("{provider_protocol} stream from host {host}");
    match error {
        ModelError::InvalidRequest { reason } => {
            ModelError::invalid_request(format!("{prefix} failed: {reason}"))
        }
        ModelError::Provider {
            kind,
            message,
            retry_after,
        } => ModelError::provider_with_retry_after(
            kind,
            format!("{prefix} failed: {message}"),
            retry_after,
        ),
        ModelError::Cancelled => ModelError::Cancelled,
    }
}

/// Returns a stable diagnostic category label for a [`ModelEvent`].
#[must_use]
pub const fn model_event_category(event: &ModelEvent) -> &'static str {
    match event {
        ModelEvent::Started => "started",
        ModelEvent::OutputTextDelta { .. } => "output_text_delta",
        ModelEvent::OutputMedia { .. } => "output_media",
        ModelEvent::ReasoningTextDelta { .. } => "reasoning_text_delta",
        ModelEvent::OutputProgress { .. } => "output_progress",
        ModelEvent::ToolCallRequested { .. } => "tool_call_requested",
        ModelEvent::Completed { .. } => "completed",
    }
}

/// Flattens assistant media parts into compact text references for providers
/// whose wire protocol forbids media blocks on assistant messages.
#[must_use]
pub fn render_assistant_media_fallback_text(content: &crate::ModelContent) -> String {
    content
        .parts()
        .iter()
        .map(|part| match part {
            crate::ModelContentPart::Text { text } => text.clone(),
            crate::ModelContentPart::Media { media } => format!(
                "[Assistant media: {} ({}, {} bytes)]",
                media.label, media.mime_type, media.byte_len
            ),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Failure modes for [`read_bounded_exact`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundedReadError<E> {
    /// Reading stopped because the cancellation token was triggered.
    Cancelled,
    /// The declared or streamed body exceeded the byte limit.
    TooLarge,
    /// The underlying async chunk source returned an error.
    Source(E),
}

/// Async source of byte chunks consumed by [`read_bounded_prefix`] and
/// [`read_bounded_exact`].
pub trait AsyncByteChunkSource: Send {
    /// Byte buffer type yielded per chunk.
    type Chunk: AsRef<[u8]>;
    /// Transport or source error type.
    type Error;

    /// Fetches the next chunk, or `Ok(None)` at EOF.
    fn next_chunk(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Option<Self::Chunk>, Self::Error>> + Send;
}

/// Reads up to `max_bytes` from an [`AsyncByteChunkSource`], truncating cleanly
/// at `max_bytes` and ignoring trailing read errors.
///
/// Returns `None` when cancelled before reading completes.
pub async fn read_bounded_prefix<S: AsyncByteChunkSource>(
    max_bytes: usize,
    cancellation_token: &CancellationToken,
    source: &mut S,
) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while body.len() < max_bytes {
        let chunk = tokio::select! {
            biased;
            () = cancellation_token.cancelled() => return None,
            chunk = source.next_chunk() => chunk,
        };
        match chunk {
            Ok(Some(chunk)) => {
                let bytes = chunk.as_ref();
                let remaining = max_bytes - body.len();
                body.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    Some(body)
}

/// Reads a full body from an [`AsyncByteChunkSource`] while enforcing an exact
/// upper byte bound and cooperative cancellation.
pub async fn read_bounded_exact<S: AsyncByteChunkSource>(
    content_length: Option<u64>,
    max_bytes: usize,
    cancellation_token: &CancellationToken,
    source: &mut S,
) -> Result<Vec<u8>, BoundedReadError<S::Error>> {
    if content_length.is_some_and(|length| length > max_bytes as u64) {
        return Err(BoundedReadError::TooLarge);
    }
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = cancellation_token.cancelled() => {
                return Err(BoundedReadError::Cancelled);
            }
            chunk = source.next_chunk() => chunk.map_err(BoundedReadError::Source)?,
        };
        let Some(chunk) = chunk else {
            return Ok(body);
        };
        let bytes = chunk.as_ref();
        if body.len().saturating_add(bytes.len()) > max_bytes {
            return Err(BoundedReadError::TooLarge);
        }
        body.extend_from_slice(bytes);
    }
}

/// Line-level SSE parser contract consumed by [`SseEventStreamBuffer`].
pub trait SseLineParser {
    /// Provider-specific protocol error type.
    type Error;

    /// Parses a single UTF-8 SSE line received at `received_at`.
    fn parse_sse_line_at(
        &mut self,
        line: &str,
        received_at: Instant,
    ) -> Result<Vec<ModelEvent>, Self::Error>;

    /// Returns the parser's current output-progress snapshot, if any.
    fn output_progress(&self) -> Option<ModelOutputProgress>;

    /// Validates end-of-stream invariants after the final line has been fed.
    fn finish(&self) -> Result<(), Self::Error>;

    /// Constructs a protocol error when a framed SSE line is not valid UTF-8.
    fn invalid_utf8_error(error: Utf8Error) -> Self::Error;

    /// Converts a trailing-line parse error observed at EOF when the stream
    /// was truncated mid-frame. Defaults to delegating to [`Self::finish`] so
    /// incomplete streams surface their premature-EOF error rather than a
    /// protocol parse error.
    fn truncated_trailing_line_error(&self, error: Self::Error) -> Self::Error {
        match self.finish() {
            Err(finish_error) => finish_error,
            Ok(()) => error,
        }
    }
}

/// Error context emitted when [`SseEventStreamBuffer::parse_bytes_at`] rejects
/// a framed line.
#[derive(Debug)]
pub struct SseLineParseFailure<E> {
    /// Underlying parser or UTF-8 decoding error.
    pub error: E,
    /// Byte offset of the terminating `\n` inside the input chunk.
    pub chunk_byte_offset: usize,
    /// Length in bytes of the rejected line buffer.
    pub buffered_line_byte_length: usize,
}

/// Shared byte-to-line SSE framer, output-progress differ, and pending
/// [`ModelEvent`] queue used by streaming provider adapters.
#[derive(Debug)]
pub struct SseEventStreamBuffer<P> {
    parser: P,
    line_buffer: Vec<u8>,
    pending: VecDeque<ModelEvent>,
    last_received_at: Option<Instant>,
    saw_sse_frame: bool,
}

impl<P: SseLineParser> SseEventStreamBuffer<P> {
    /// Creates a new stream buffer seeded with [`ModelEvent::Started`].
    #[must_use]
    pub fn new(parser: P) -> Self {
        Self {
            parser,
            line_buffer: Vec::new(),
            pending: VecDeque::from([ModelEvent::Started]),
            last_received_at: None,
            saw_sse_frame: false,
        }
    }

    /// Pops the next queued [`ModelEvent`], if available.
    pub fn pop_pending(&mut self) -> Option<ModelEvent> {
        self.pending.pop_front()
    }

    /// Feeds raw bytes received at `received_at`, framing on `\n` and queuing
    /// progress deltas and parsed [`ModelEvent`]s.
    pub fn parse_bytes_at(
        &mut self,
        bytes: &[u8],
        received_at: Instant,
    ) -> Result<(), SseLineParseFailure<P::Error>> {
        self.last_received_at = Some(received_at);
        for (byte_offset, byte) in bytes.iter().enumerate() {
            self.line_buffer.push(*byte);
            if *byte == b'\n'
                && let Err(error) = self.parse_buffered_line(received_at)
            {
                return Err(SseLineParseFailure {
                    error,
                    chunk_byte_offset: byte_offset,
                    buffered_line_byte_length: self.line_buffer.len(),
                });
            }
        }
        Ok(())
    }

    /// Flushes any trailing partial line at EOF and validates parser finish.
    pub fn finish_stream(&mut self) -> Result<(), P::Error> {
        if !self.line_buffer.is_empty() {
            let truncated_candidate =
                self.saw_sse_frame || is_likely_truncated_sse_line(&self.line_buffer);
            if let Err(error) =
                self.parse_buffered_line(self.last_received_at.unwrap_or_else(Instant::now))
            {
                if truncated_candidate {
                    return Err(self.parser.truncated_trailing_line_error(error));
                }
                return Err(error);
            }
        }
        self.parser.finish()
    }

    /// Flushes EOF and pops the next queued event, if any.
    pub fn finish_stream_and_pop_pending(&mut self) -> Result<Option<ModelEvent>, P::Error> {
        self.finish_stream()?;
        Ok(self.pop_pending())
    }

    fn parse_buffered_line(&mut self, received_at: Instant) -> Result<(), P::Error> {
        let line = std::str::from_utf8(&self.line_buffer).map_err(P::invalid_utf8_error)?;
        let non_empty = !line.trim_end_matches(['\r', '\n']).is_empty();
        let previous = self.parser.output_progress();
        let events = self.parser.parse_sse_line_at(line, received_at)?;
        if non_empty {
            self.saw_sse_frame = true;
        }
        if let Some(progress) = self.parser.output_progress()
            && Some(progress) != previous
        {
            self.pending.push_back(ModelEvent::OutputProgress {
                progress: Some(progress),
            });
        }
        self.pending.extend(events);
        self.line_buffer.clear();
        Ok(())
    }
}

fn matches_sse_line_prefix(text: &str) -> bool {
    let trimmed = text.trim_end_matches('\r');
    !trimmed.is_empty()
        && (trimmed.starts_with("data:")
            || trimmed.starts_with(':')
            || trimmed.starts_with("event:")
            || trimmed.starts_with("id:")
            || trimmed.starts_with("retry:")
            || "data:".starts_with(trimmed))
}

fn is_likely_truncated_sse_line(raw: &[u8]) -> bool {
    match std::str::from_utf8(raw) {
        Err(error) => {
            error.error_len().is_none()
                && std::str::from_utf8(&raw[..error.valid_up_to()])
                    .is_ok_and(matches_sse_line_prefix)
        }
        Ok(text) => matches_sse_line_prefix(text),
    }
}

#[cfg(test)]
mod tests;
