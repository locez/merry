use merry_llm::{
    ProviderErrorKind,
    provider_support::{
        bounded_provider_metadata, classify_http_status_code, extract_json_error_details,
        format_http_error_message,
    },
};

#[test]
fn classifies_http_status_without_network() {
    assert_eq!(
        classify_http_status_code(reqwest::StatusCode::UNAUTHORIZED.as_u16()),
        ProviderErrorKind::Authentication
    );
    assert_eq!(
        classify_http_status_code(reqwest::StatusCode::FORBIDDEN.as_u16()),
        ProviderErrorKind::Authentication
    );
    assert_eq!(
        classify_http_status_code(reqwest::StatusCode::TOO_MANY_REQUESTS.as_u16()),
        ProviderErrorKind::RateLimited
    );
    assert_eq!(
        classify_http_status_code(reqwest::StatusCode::BAD_GATEWAY.as_u16()),
        ProviderErrorKind::Unavailable
    );
    assert_eq!(
        classify_http_status_code(reqwest::StatusCode::BAD_REQUEST.as_u16()),
        ProviderErrorKind::InvalidRequest
    );
}

#[test]
fn provider_error_metadata_does_not_expose_error_body_content() {
    let body = br#"{
            "error": {
                "code": "invalid_request_error",
                "message": "prompt secret sk-test-sensitive user request"
            }
        }"#;

    let details = extract_json_error_details(body).expect("error metadata should parse");
    assert_eq!(details.code.as_deref(), Some("invalid_request_error"));
    let message = format_http_error_message(
        "OpenAI Responses",
        &reqwest::StatusCode::BAD_REQUEST,
        None,
        Some(&details),
        None,
    );
    assert!(!message.contains("prompt secret"));
    assert!(!message.contains("sk-test"));
    assert!(bounded_provider_metadata("req_abc-123").is_some());
    assert!(bounded_provider_metadata("secret value with spaces").is_none());
}

#[test]
fn provider_error_message_preserves_safe_server_details() {
    let body = br#"{
            "error": {
                "type": "invalid_request_error",
                "code": "invalid_json_schema",
                "param": "text.format.schema",
                "message": "Invalid schema for response_format 'compacted_checkpoint_candidate': Missing 'rationale'."
            }
        }"#;
    let details = extract_json_error_details(body).expect("error details should parse");
    let message = format_http_error_message(
        "OpenAI Responses",
        &reqwest::StatusCode::BAD_REQUEST,
        Some("api.example.test:443"),
        Some(&details),
        Some("req_abc-123"),
    );

    assert!(message.contains("HTTP 400"));
    assert!(message.contains("host api.example.test:443"));
    assert!(message.contains("type: invalid_request_error"));
    assert!(message.contains("code: invalid_json_schema"));
    assert!(message.contains("param: text.format.schema"));
    assert!(message.contains("server error: Invalid schema for response_format"));
    assert!(message.contains("Missing 'rationale'."));
    assert!(message.contains("request_id: req_abc-123"));
}

#[test]
fn maps_413_request_too_large_and_missing_file_id_errors() {
    use crate::siwc_error::refine_http_error;
    assert_eq!(
        classify_http_status_code(413),
        ProviderErrorKind::PayloadTooLarge
    );
    for (status, body, expected) in [
        (400, br#"{"error":{"code":"request_too_large","message":"too big"}}"#.as_slice(), ProviderErrorKind::PayloadTooLarge),
        (404, br#"{"error":{"type":"invalid_request_error","message":"No such file: file-1"}}"#, ProviderErrorKind::FileNotFound),
        (400, br#"{"error":{"param":"input.0.content.0.file_id","message":"Invalid file_id"}}"#, ProviderErrorKind::FileNotFound),
        (404, br#"{"error":{"type":"invalid_request_error","message":"The model 'x' does not exist"}}"#, ProviderErrorKind::InvalidRequest),
    ] {
        let details = extract_json_error_details(body);
        let (kind, _) = refine_http_error(status, classify_http_status_code(status), details, false);
        assert_eq!(kind, expected, "status={status}");
    }
}
