use super::*;
use crate::{OutputProgressTracker, StreamOutputKind};
use std::time::Duration;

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
        classify_http_status_code(408),
        ProviderErrorKind::Unavailable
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

    let formatted =
        format_transport_error_message("Anthropic Messages", Some("api.anthropic.com"), &chained);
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

#[test]
fn parses_retry_after_formats_reset_headers_and_429_body_hints() {
    use super::retry_after::{
        extract_http_retry_after_at, extract_retry_after_from_json_value_at,
        parse_reset_duration_hint_at, parse_retry_after_ms, parse_retry_after_value_at,
    };
    use std::time::{Duration, UNIX_EPOCH};

    // 2026-12-14T14:00:00Z
    let now = UNIX_EPOCH + Duration::from_secs(1_797_256_800);

    assert_eq!(
        parse_retry_after_value_at("1.5", now),
        Some(Duration::from_millis(1500))
    );
    assert_eq!(
        parse_retry_after_value_at("Mon, 14 Dec 2026 14:15:00 GMT", now),
        Some(Duration::from_secs(901))
    );
    assert_eq!(
        parse_retry_after_ms("750"),
        Some(Duration::from_millis(750))
    );
    assert_eq!(
        parse_reset_duration_hint_at("6m30s", now),
        Some(Duration::from_secs(390))
    );
    assert_eq!(
        parse_reset_duration_hint_at("2026-12-14T14:10:00Z", now),
        Some(Duration::from_secs(601))
    );
    assert_eq!(
        parse_reset_duration_hint_at("2026-12-14T22:10:00+08:00", now),
        Some(Duration::from_secs(601))
    );

    // Exhausted bucket (`remaining == 0`) wins over non-exhausted bucket.
    let from_headers = extract_http_retry_after_at(
        429,
        [
            ("anthropic-ratelimit-requests-remaining", "50"),
            ("anthropic-ratelimit-requests-reset", "2026-12-14T14:01:00Z"),
            ("anthropic-ratelimit-tokens-remaining", "0"),
            ("anthropic-ratelimit-tokens-reset", "2026-12-14T14:20:00Z"),
        ],
        b"",
        now,
    );
    assert_eq!(from_headers, Some(Duration::from_secs(1201)));

    // Falls back to 429 JSON body when headers omit reset hints.
    let from_body_epoch = extract_http_retry_after_at(
        429,
        std::iter::empty(),
        br#"{"error":{"code":"usage_limit_reached","resets_at":1797257400}}"#,
        now,
    );
    assert_eq!(from_body_epoch, Some(Duration::from_secs(601)));

    let from_body_rel = extract_http_retry_after_at(
        429,
        std::iter::empty(),
        br#"{"detail":{"resets_in_seconds":420}}"#,
        now,
    );
    assert_eq!(from_body_rel, Some(Duration::from_secs(420)));

    // Unexhausted bucket (`remaining > 0`) must NOT shadow 429 JSON body `resets_at`.
    let body_beats_unexhausted = extract_http_retry_after_at(
        429,
        [
            ("x-ratelimit-remaining-requests", "100"),
            ("x-ratelimit-reset-requests", "1s"),
        ],
        br#"{"error":{"code":"usage_limit_reached","resets_at":1797267600}}"#,
        now,
    );
    assert_eq!(body_beats_unexhausted, Some(Duration::from_secs(10_801)));

    // Negative remaining (e.g. -1) is treated as exhausted.
    let negative_remaining = extract_http_retry_after_at(
        429,
        [
            ("x-ratelimit-remaining-tokens", "-1"),
            ("x-ratelimit-reset-tokens", "90s"),
        ],
        b"",
        now,
    );
    assert_eq!(negative_remaining, Some(Duration::from_secs(90)));

    // Non-429 responses ignore routine ratelimit reset headers but keep Retry-After.
    assert_eq!(
        extract_http_retry_after_at(
            503,
            [
                ("anthropic-ratelimit-tokens-remaining", "0"),
                ("anthropic-ratelimit-tokens-reset", "2026-12-14T14:20:00Z"),
            ],
            br#"{"error":{"resets_in_seconds":900}}"#,
            now,
        ),
        None
    );
    assert_eq!(
        extract_http_retry_after_at(503, [("Retry-After", "5")], b"", now),
        Some(Duration::from_secs(5))
    );

    // Sub-millisecond Go durations, strict RFC3339 validation, and consistent numeric/string resets_at.
    assert_eq!(
        parse_reset_duration_hint_at("500us", now),
        Some(Duration::from_millis(1))
    );
    assert_eq!(
        parse_reset_duration_hint_at("250µs", now),
        Some(Duration::from_millis(1))
    );
    assert_eq!(
        parse_reset_duration_hint_at("100ns", now),
        Some(Duration::from_millis(1))
    );
    assert_eq!(
        parse_reset_duration_hint_at("2026-12-14T14:10:00.abcZ", now),
        None
    );
    assert_eq!(
        parse_reset_duration_hint_at("2026-12-14T14:10:00++1:00", now),
        None
    );
    assert_eq!(
        extract_retry_after_from_json_value_at(&serde_json::json!({"resets_at": 120}), now),
        extract_retry_after_from_json_value_at(&serde_json::json!({"resets_at": "120"}), now)
    );
}

#[test]
fn sse_buffer_maps_truncated_trailing_line_to_finish_error_but_keeps_non_sse_first_line() {
    #[derive(Default)]
    struct StrictSseParser;
    impl SseLineParser for StrictSseParser {
        type Error = &'static str;
        fn parse_sse_line_at(
            &mut self,
            line: &str,
            _received_at: Instant,
        ) -> Result<Vec<ModelEvent>, Self::Error> {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.starts_with("data: {") && trimmed.ends_with('}') {
                Ok(Vec::new())
            } else {
                Err("protocol")
            }
        }
        fn output_progress(&self) -> Option<ModelOutputProgress> {
            None
        }
        fn finish(&self) -> Result<(), Self::Error> {
            Err("eof_unavailable")
        }
        fn invalid_utf8_error(_error: Utf8Error) -> Self::Error {
            "protocol_utf8"
        }
    }

    // Truncated JSON inside a `data:` line at EOF -> finish error (`eof_unavailable`).
    let mut truncated_data = SseEventStreamBuffer::new(StrictSseParser);
    truncated_data
        .parse_bytes_at(b"data: {\"ok\":1}\ndata: {\"partial", Instant::now())
        .expect("buffered partial line");
    assert_eq!(
        truncated_data.finish_stream().unwrap_err(),
        "eof_unavailable"
    );

    // Truncated multi-byte UTF-8 inside an SSE `data:` line at EOF -> `eof_unavailable`.
    let mut truncated_utf8 = SseEventStreamBuffer::new(StrictSseParser);
    truncated_utf8
        .parse_bytes_at(&[b'd', b'a', b't', b'a', b':', 0xE2, 0x82], Instant::now())
        .expect("buffered partial utf8");
    assert_eq!(
        truncated_utf8.finish_stream().unwrap_err(),
        "eof_unavailable"
    );

    // Truncated multi-byte UTF-8 inside a non-SSE HTML body -> stays `protocol_utf8`.
    let mut truncated_html = SseEventStreamBuffer::new(StrictSseParser);
    truncated_html
        .parse_bytes_at(&[b'<', b'h', b't', b'm', b'l', b'>', 0xE2], Instant::now())
        .expect("buffered partial html");
    assert_eq!(truncated_html.finish_stream().unwrap_err(), "protocol_utf8");

    // Non-SSE JSON body with no prior SSE frames -> preserves protocol error.
    let mut non_sse = SseEventStreamBuffer::new(StrictSseParser);
    non_sse
        .parse_bytes_at(br#"{"error":"not sse"}"#, Instant::now())
        .expect("buffered without newline");
    assert_eq!(non_sse.finish_stream().unwrap_err(), "protocol");
}
