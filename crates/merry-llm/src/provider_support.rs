//! Protocol-agnostic HTTP, SSE, redaction, and error-formatting helpers shared
//! by concrete provider adapters without introducing HTTP client dependencies
//! into `merry-llm`.

use crate::{
    ModelCatalogErrorKind, ModelError, ModelEvent, ModelOutputProgress, ProviderErrorKind,
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fmt,
    str::Utf8Error,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Maximum number of bytes read from an HTTP error response body for safe
/// structured diagnostic extraction.
pub const MAX_PROVIDER_ERROR_BODY_BYTES: usize = 8 * 1024;

/// Maximum number of bytes accepted for a single model-catalog HTTP response
/// body.
pub const MAX_MODEL_CATALOG_BODY_BYTES: usize = 2 * 1024 * 1024;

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

/// Parses an integer `Retry-After` header value in whole seconds.
#[must_use]
pub fn parse_retry_after_seconds(value: &str) -> Option<Duration> {
    let seconds = value.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds))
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
        ModelEvent::ReasoningTextDelta { .. } => "reasoning_text_delta",
        ModelEvent::OutputProgress { .. } => "output_progress",
        ModelEvent::ToolCallRequested { .. } => "tool_call_requested",
        ModelEvent::Completed { .. } => "completed",
    }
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
            self.parse_buffered_line(self.last_received_at.unwrap_or_else(Instant::now))?;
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
        let previous = self.parser.output_progress();
        let events = self.parser.parse_sse_line_at(line, received_at)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OutputProgressTracker, StreamOutputKind};

    #[test]
    fn classifies_http_status_codes_consistently() {
        assert_eq!(
            classify_http_status_code(400),
            ProviderErrorKind::InvalidRequest
        );
        assert_eq!(
            classify_http_status_code(401),
            ProviderErrorKind::Authentication
        );
        assert_eq!(
            classify_http_status_code(403),
            ProviderErrorKind::Authentication
        );
        assert_eq!(
            classify_http_status_code(404),
            ProviderErrorKind::InvalidRequest
        );
        assert_eq!(
            classify_http_status_code(422),
            ProviderErrorKind::InvalidRequest
        );
        assert_eq!(
            classify_http_status_code(429),
            ProviderErrorKind::RateLimited
        );
        assert_eq!(
            classify_http_status_code(500),
            ProviderErrorKind::Unavailable
        );
        assert_eq!(
            classify_http_status_code(503),
            ProviderErrorKind::Unavailable
        );
        assert_eq!(classify_http_status_code(302), ProviderErrorKind::Other);
    }

    #[test]
    fn classifies_model_catalog_status_codes() {
        assert_eq!(
            classify_model_catalog_status_code(401),
            ModelCatalogErrorKind::Authentication
        );
        assert_eq!(
            classify_model_catalog_status_code(403),
            ModelCatalogErrorKind::Authentication
        );
        assert_eq!(
            classify_model_catalog_status_code(404),
            ModelCatalogErrorKind::Unsupported
        );
        assert_eq!(
            classify_model_catalog_status_code(405),
            ModelCatalogErrorKind::Unsupported
        );
        assert_eq!(
            classify_model_catalog_status_code(501),
            ModelCatalogErrorKind::Unsupported
        );
        assert_eq!(
            classify_model_catalog_status_code(429),
            ModelCatalogErrorKind::RateLimited
        );
        assert_eq!(
            classify_model_catalog_status_code(500),
            ModelCatalogErrorKind::Transport
        );
    }

    #[test]
    fn redacts_secrets_without_character_overlap() {
        assert_eq!(redact_secret(""), "<redacted>");
        assert_eq!(redact_secret("1234"), "<redacted>");
        assert_eq!(redact_secret("12345"), "123...45");
        assert_eq!(redact_secret("sk-ant-test"), "sk-...test");
    }

    #[test]
    fn validates_required_config_text_and_retry_after() {
        assert!(validate_required_config_text("api_key", "sk-valid").is_ok());
        assert!(validate_required_config_text("api_key", "   ").is_err());
        assert!(validate_required_config_text("api_key", " sk-valid").is_err());
        assert!(validate_required_config_text("api_key", "sk\nvalid").is_err());

        assert_eq!(
            parse_retry_after_seconds(" 15 "),
            Some(Duration::from_secs(15))
        );
        assert_eq!(parse_retry_after_seconds("not-a-number"), None);
    }

    #[test]
    fn bounds_hosts_metadata_and_redacts_secret_error_messages() {
        assert_eq!(
            bounded_endpoint_host("api.example.test", Some(8443)).as_deref(),
            Some("api.example.test:8443")
        );
        assert_eq!(
            bounded_endpoint_host("::1", Some(8080)).as_deref(),
            Some("[::1]:8080")
        );
        assert!(bounded_endpoint_host(&"a".repeat(257), None).is_none());

        assert_eq!(
            bounded_provider_metadata("req_abc-123/v1:ok").as_deref(),
            Some("req_abc-123/v1:ok")
        );
        assert!(bounded_provider_metadata("has space").is_none());
        assert!(bounded_provider_metadata(&"x".repeat(129)).is_none());

        for secret_text in [
            "leaked SK-1234",
            "leaked rk-1234",
            "Authorization: Bearer abc",
            "invalid api_key value",
            "invalid apikey value",
            "bad access_token",
            "wrong password",
            "contains secret data",
        ] {
            assert!(
                bounded_provider_error_message(secret_text).is_none(),
                "should drop {secret_text:?}"
            );
        }
        assert_eq!(
            bounded_provider_error_message("line1\nline2\t").as_deref(),
            Some("line1 line2")
        );
        let long = "a".repeat(2_000);
        assert_eq!(
            bounded_provider_error_message(&long)
                .expect("long safe message")
                .len(),
            MAX_PROVIDER_ERROR_MESSAGE_CHARS
        );
    }

    #[test]
    fn extracts_and_formats_provider_error_messages_and_stream_context() {
        let body = br#"{
            "error": {
                "type": "invalid_request_error",
                "code": "bad_param",
                "param": "input.0",
                "message": "missing required text"
            }
        }"#;
        let details = extract_json_error_details(body).expect("details should parse");
        let message = format_http_error_message(
            "OpenAI Responses",
            &"400 Bad Request",
            Some("api.example.test:443"),
            Some(&details),
            Some("req-1"),
        );
        assert_eq!(
            message,
            "OpenAI Responses request to host api.example.test:443 returned HTTP 400 Bad Request (type: invalid_request_error) (code: bad_param) (param: input.0) (server error: missing required text) (request_id: req-1)"
        );

        let wrapped = add_stream_endpoint_context(
            ModelError::provider(ProviderErrorKind::Unavailable, "eof"),
            "Anthropic Messages",
            Some("api.anthropic.test"),
        );
        assert!(matches!(
            wrapped,
            ModelError::Provider {
                kind: ProviderErrorKind::Unavailable,
                ref message,
                retry_after: None,
            } if message == "Anthropic Messages stream from host api.anthropic.test failed: eof"
        ));
        assert!(matches!(
            add_stream_endpoint_context(ModelError::Cancelled, "Anthropic Messages", Some("h")),
            ModelError::Cancelled
        ));
    }

    #[derive(Default)]
    struct TestSseParser {
        tracker: OutputProgressTracker,
        finished_ok: bool,
    }

    impl SseLineParser for TestSseParser {
        type Error = String;

        fn parse_sse_line_at(
            &mut self,
            line: &str,
            received_at: Instant,
        ) -> Result<Vec<ModelEvent>, Self::Error> {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Some(delta) = trimmed.strip_prefix("data: ") {
                self.tracker
                    .observe(StreamOutputKind::Content, delta, received_at);
                Ok(vec![ModelEvent::OutputTextDelta {
                    delta: delta.to_owned(),
                }])
            } else {
                Ok(Vec::new())
            }
        }

        fn output_progress(&self) -> Option<ModelOutputProgress> {
            self.tracker.snapshot()
        }

        fn finish(&self) -> Result<(), Self::Error> {
            self.finished_ok
                .then_some(())
                .ok_or_else(|| "unfinished".to_owned())
        }

        fn invalid_utf8_error(error: Utf8Error) -> Self::Error {
            format!("invalid utf-8: {error}")
        }
    }

    #[test]
    fn sse_event_stream_buffer_frames_lines_tracks_progress_and_flushes_eof() {
        let now = Instant::now();
        let mut buffer = SseEventStreamBuffer::new(TestSseParser {
            tracker: OutputProgressTracker::default(),
            finished_ok: true,
        });
        assert_eq!(buffer.pop_pending(), Some(ModelEvent::Started));

        buffer
            .parse_bytes_at(b"data: hel", now)
            .expect("partial line should buffer");
        assert!(buffer.pop_pending().is_none());

        buffer
            .parse_bytes_at(b"lo\ndata: world", now + Duration::from_secs(2))
            .expect("completed line should parse");
        assert!(matches!(
            buffer.pop_pending(),
            Some(ModelEvent::OutputProgress { progress: Some(_) })
        ));
        assert_eq!(
            buffer.pop_pending(),
            Some(ModelEvent::OutputTextDelta {
                delta: "hello".to_owned()
            })
        );
        assert!(buffer.pop_pending().is_none());

        // Trailing unterminated line flushed at EOF.
        assert!(matches!(
            buffer
                .finish_stream_and_pop_pending()
                .expect("eof flush should succeed"),
            Some(ModelEvent::OutputProgress { progress: Some(_) })
        ));
        assert_eq!(
            buffer.pop_pending(),
            Some(ModelEvent::OutputTextDelta {
                delta: "world".to_owned()
            })
        );
    }

    #[test]
    fn sse_event_stream_buffer_rejects_invalid_utf8_with_offset() {
        let mut buffer = SseEventStreamBuffer::new(TestSseParser::default());
        let failure = buffer
            .parse_bytes_at(&[0xFF, b'\n'], Instant::now())
            .expect_err("invalid utf-8 should fail");
        assert_eq!(failure.chunk_byte_offset, 1);
        assert_eq!(failure.buffered_line_byte_length, 2);
        assert!(failure.error.contains("invalid utf-8"));
    }

    struct VecChunkSource(VecDeque<Result<Option<&'static [u8]>, &'static str>>);

    impl AsyncByteChunkSource for VecChunkSource {
        type Chunk = &'static [u8];
        type Error = &'static str;

        async fn next_chunk(&mut self) -> Result<Option<Self::Chunk>, Self::Error> {
            self.0.pop_front().unwrap_or(Ok(None))
        }
    }

    #[tokio::test]
    async fn bounded_readers_enforce_limits_and_cancellation() {
        let token = CancellationToken::new();
        let mut chunks = VecChunkSource(VecDeque::from([
            Ok(Some(b"abcdef".as_slice())),
            Ok(Some(b"ghij".as_slice())),
            Ok(None),
        ]));
        let prefix = read_bounded_prefix(8, &token, &mut chunks)
            .await
            .expect("should read prefix");
        assert_eq!(prefix, b"abcdefgh");

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let mut cancel_source = VecChunkSource(VecDeque::from([Ok(Some(b"abc".as_slice()))]));
        let none = read_bounded_prefix(8, &cancelled, &mut cancel_source).await;
        assert!(none.is_none());
        let exact_cancelled = read_bounded_exact(None, 8, &cancelled, &mut cancel_source).await;
        assert_eq!(exact_cancelled, Err(BoundedReadError::Cancelled));

        let mut empty_source = VecChunkSource(VecDeque::new());
        let too_large_declared = read_bounded_exact(Some(10), 8, &token, &mut empty_source).await;
        assert_eq!(too_large_declared, Err(BoundedReadError::TooLarge));

        let mut stream_chunks = VecChunkSource(VecDeque::from([
            Ok(Some(b"12345".as_slice())),
            Ok(Some(b"6789".as_slice())),
        ]));
        let too_large_streamed = read_bounded_exact(None, 8, &token, &mut stream_chunks).await;
        assert_eq!(too_large_streamed, Err(BoundedReadError::TooLarge));
    }

    #[derive(Debug)]
    struct ChainedError {
        message: &'static str,
        source: Option<Box<ChainedError>>,
    }

    impl fmt::Display for ChainedError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.message)
        }
    }

    impl std::error::Error for ChainedError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.source
                .as_deref()
                .map(|err| err as &(dyn std::error::Error + 'static))
        }
    }

    #[test]
    fn format_transport_error_message_includes_deduped_and_redacted_source_chain() {
        let chained = ChainedError {
            message: "error sending request for url (https://api.anthropic.com/v1/messages)",
            source: Some(Box::new(ChainedError {
                message: "network-unreachable on disk-backed socket",
                source: Some(Box::new(ChainedError {
                    message: "network-unreachable on disk-backed socket",
                    source: Some(Box::new(ChainedError {
                        message: "proxy rejected key=sk-ant-secret-token",
                        source: Some(Box::new(ChainedError {
                            message: "rk-live-token rejected",
                            source: Some(Box::new(ChainedError {
                                message: "invalid peer certificate: UnknownIssuer",
                                source: None,
                            })),
                        })),
                    })),
                })),
            })),
        };

        let formatted = format_transport_error_message(
            "Anthropic Messages",
            Some("api.anthropic.com"),
            &chained,
        );
        assert!(formatted.contains("host api.anthropic.com failed during transport:"));
        assert!(formatted.contains("network-unreachable on disk-backed socket"));
        assert_eq!(
            formatted
                .matches("network-unreachable on disk-backed socket")
                .count(),
            1
        );
        assert!(formatted.contains("<redacted>"));
        assert!(!formatted.contains("sk-ant-secret-token"));
        assert!(!formatted.contains("rk-live-token"));
        assert!(formatted.contains("invalid peer certificate: UnknownIssuer"));
    }

    #[test]
    fn format_transport_error_message_redacts_proxy_url_userinfo_preserving_host() {
        let chained = ChainedError {
            message: "error sending request for url (https://api.openai.com/v1/responses)",
            source: Some(Box::new(ChainedError {
                message: "proxy connect failed via (socks5h://alice:p)s,s;x'y@127.0.0.1:1080): refused",
                source: None,
            })),
        };

        let formatted =
            format_transport_error_message("OpenAI Responses", Some("api.openai.com"), &chained);
        assert!(
            !formatted.contains("alice") && !formatted.contains("p)s,s;x'y"),
            "proxy userinfo leaked in: {formatted}"
        );
        assert!(
            formatted.contains("socks5h://<redacted>@127.0.0.1:1080"),
            "expected redacted proxy URL in: {formatted}"
        );
    }
}
