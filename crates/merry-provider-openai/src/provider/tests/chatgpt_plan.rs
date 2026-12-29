use crate::{
    OpenAiProtocol, OpenAiProvider, OpenAiProviderConfig, OpenAiServiceTier,
    parse::ResponsesStreamParser,
    provider::request::build_openai_http_request,
    siwc_error::{extract_openai_error_details, refine_http_error},
};
use merry_llm::{
    AuthTokenError, BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh, GenerationConfig,
    ModelContent, ModelMessage, ModelMessageRole, ModelName, ModelProvider, ModelRequest,
    ModelStreamContext, ProviderErrorKind, provider_support::format_http_error_message,
};
use serde_json::json;
use std::sync::Arc;

struct StaticTokenProvider(&'static str);

impl BearerTokenProvider for StaticTokenProvider {
    fn bearer_token<'a>(&'a self, _refresh: BearerTokenRefresh) -> BearerTokenFuture<'a> {
        let token = self.0.to_owned();
        Box::pin(async move { Ok::<_, AuthTokenError>(token) })
    }
}

fn chatgpt_config() -> OpenAiProviderConfig {
    OpenAiProviderConfig::chatgpt_plan(Arc::new(StaticTokenProvider("tok-secret-never-logged")))
        .expect("valid ChatGPT plan config")
}

#[test]
fn chatgpt_plan_config_defaults_redaction_and_fail_closed_constraints() {
    let config = chatgpt_config();
    assert!(config.is_chatgpt_plan());
    assert!(!config.files_api_enabled());
    assert!(!config.capabilities().supports_structured_output());
    assert!(!config.capabilities().supports_json_object());
    assert_eq!(config.api_key_redacted(), None);

    let official_api = OpenAiProviderConfig::new("sk-test").expect("valid api config");
    assert!(official_api.capabilities().supports_structured_output());
    assert!(official_api.capabilities().supports_json_object());
    let custom_url = official_api
        .with_context_window_tokens(std::num::NonZeroU64::new(128_000).unwrap())
        .with_base_url("http://127.0.0.1:8000/v1")
        .expect("valid custom base_url");
    assert!(!custom_url.capabilities().supports_structured_output());
    assert!(!custom_url.capabilities().supports_json_object());
    assert_eq!(custom_url.capabilities().max_input_tokens(), Some(128_000));
    assert_eq!(config.base_url(), "https://api.openai.com/v1");
    assert_eq!(config.protocol(), OpenAiProtocol::Responses);
    assert_eq!(config.provider_name().as_str(), "chatgpt");

    let debug = format!("{config:?}");
    assert!(debug.contains("<chatgpt-plan-auth>"));
    assert!(!debug.contains("tok-secret-never-logged"));

    assert!(
        config
            .clone()
            .with_protocol(OpenAiProtocol::ChatCompletions)
            .is_err()
    );
    assert!(
        config
            .clone()
            .with_protocol(OpenAiProtocol::Responses)
            .is_ok()
    );
    assert!(config.clone().with_organization("org-123").is_err());
    assert!(config.clone().with_project("proj-123").is_err());
    let custom_headers =
        merry_llm::ProviderHeaders::new([("X-Test", "val")]).expect("valid headers");
    assert!(config.clone().with_headers(custom_headers).is_err());
    assert!(
        config
            .clone()
            .with_headers(merry_llm::ProviderHeaders::default())
            .is_ok()
    );
    let custom_extra = merry_llm::ProviderExtraBody::new(std::collections::BTreeMap::from([(
        "store".to_owned(),
        json!(true),
    )]))
    .expect("valid extra body");
    assert!(config.clone().with_extra_body(custom_extra).is_err());
    assert!(
        config
            .clone()
            .with_extra_body(merry_llm::ProviderExtraBody::default())
            .is_ok()
    );
    let spec = OpenAiProviderConfig::chatgpt_plan_tier_spec();
    for &raw in spec.options {
        let tier = OpenAiServiceTier::new(raw).unwrap();
        assert!(config.clone().with_service_tier(Some(tier)).is_ok());
    }
    for bad in [
        OpenAiServiceTier::Fast,
        OpenAiServiceTier::Auto,
        OpenAiServiceTier::Flex,
        OpenAiServiceTier::Scale,
    ] {
        assert!(config.clone().with_service_tier(Some(bad)).is_err());
    }
    let provider = OpenAiProvider::new(config).expect("valid provider");
    assert_eq!(provider.tier_spec(), Some(spec));
    for bad in ["fast", "auto", "flex", "scale"] {
        assert!(provider.with_tier(Some(bad)).is_err());
    }
}

#[test]
fn chatgpt_plan_wire_rendering_extracts_instructions_maps_developer_and_forwards_service_tier() {
    let config = chatgpt_config()
        .with_service_tier(Some(OpenAiServiceTier::Ultrafast))
        .expect("ultrafast allowed on chatgpt plan");
    let request = ModelRequest::new(
        ModelName::new("gpt-5.4").expect("valid model"),
        vec![
            ModelMessage::new(
                ModelMessageRole::System,
                ModelContent::text("System part one.").expect("valid"),
            )
            .expect("valid"),
            ModelMessage::new(
                ModelMessageRole::System,
                ModelContent::text("System part two.").expect("valid"),
            )
            .expect("valid"),
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("Hello").expect("valid"),
            )
            .expect("valid"),
            ModelMessage::new(
                ModelMessageRole::System,
                ModelContent::text("Late instruction.").expect("valid"),
            )
            .expect("valid"),
        ],
        Vec::new(),
        GenerationConfig::new(Some(2048), true).expect("valid generation"),
    )
    .expect("valid request");

    let rendered = build_openai_http_request(
        &config,
        "tok-live",
        &request,
        &ModelStreamContext::default(),
    )
    .expect("request renders");

    assert_eq!(rendered.header("Authorization"), Some("Bearer tok-live"));
    assert_eq!(rendered.header("OpenAI-Organization"), None);
    assert_eq!(rendered.header("OpenAI-Project"), None);
    assert_eq!(rendered.header("OpenAI-Service-Tier"), Some("ultrafast"));
    let body = rendered.body_json();
    assert_eq!(
        body["instructions"],
        json!("System part one.\n\nSystem part two.")
    );
    assert!(body.get("max_output_tokens").is_none());
    assert_eq!(body["service_tier"], json!("ultrafast"));
    assert_eq!(
        body["input"],
        json!([
            {
                "role": "user",
                "content": [{ "type": "input_text", "text": "Hello" }]
            },
            {
                "role": "developer",
                "content": [{ "type": "input_text", "text": "Late instruction." }]
            }
        ])
    );
}

#[test]
fn chatgpt_plan_wire_rendering_omits_instructions_when_no_leading_system_messages() {
    let config = chatgpt_config();
    let request = ModelRequest::new(
        ModelName::new("gpt-5.4").expect("valid model"),
        vec![
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("Hello").expect("valid"),
            )
            .expect("valid"),
        ],
        Vec::new(),
        GenerationConfig::default(),
    )
    .expect("valid request");

    let rendered = build_openai_http_request(
        &config,
        "tok-live",
        &request,
        &ModelStreamContext::default(),
    )
    .expect("request renders");

    let body = rendered.body_json();
    assert!(body.get("instructions").is_none());
    assert!(body.get("service_tier").is_none());
    assert_eq!(rendered.header("OpenAI-Service-Tier"), None);
}

#[test]
fn siwc_response_failed_stream_errors_map_kinds_and_preserve_safe_copy() {
    let cases = [
        (
            r#"data: {"type":"response.failed","response":{"status":"failed","error":{"code":"subscription_sharing_usage_limit_exceeded","message":"You reached your plan limit"}}}"#,
            ProviderErrorKind::QuotaExceeded,
            "https://chatgpt.com/settings/usage",
        ),
        (
            r#"data: {"type":"response.failed","response":{"status":"failed","error":{"code":"chatpass_v2_scope_not_authorized","message":"Invalid access_token scope"}}}"#,
            ProviderErrorKind::Authentication,
            "ChatGPT plan usage scope is not authorized",
        ),
        (
            r#"data: {"type":"response.failed","response":{"status":"failed","error":{"code":"subscription_sharing_usage_unavailable","message":"Upstream bearer check failed"}}}"#,
            ProviderErrorKind::Unavailable,
            "temporarily unavailable",
        ),
        (
            r#"data: {"type":"response.failed","response":{"status":"failed","error":{"code":"subscription_sharing_unsupported_capability","message":"Unsupported field"}}}"#,
            ProviderErrorKind::InvalidRequest,
            "Unsupported field",
        ),
    ];

    for (line, expected_kind, expected_fragment) in cases {
        let mut parser = ResponsesStreamParser::new();
        let error: merry_llm::ModelError = parser
            .parse_sse_line(line)
            .expect_err("SIWC response.failed must error")
            .into();
        assert_eq!(error.kind(), expected_kind, "for line: {line}");
        assert!(
            error.message().contains(expected_fragment),
            "expected {expected_fragment:?} in {:?}",
            error.message()
        );
    }
}

#[test]
fn siwc_detail_payload_and_secret_marker_redaction_keep_actionable_fallback() {
    let body = br#"{"detail":"Invalid access_token presented"}"#;
    let details = extract_openai_error_details(body);
    let (kind, refined) = refine_http_error(401, ProviderErrorKind::Authentication, details, true);
    assert_eq!(kind, ProviderErrorKind::Authentication);
    let formatted = format_http_error_message(
        "OpenAI Responses",
        &reqwest::StatusCode::UNAUTHORIZED,
        Some("api.openai.com"),
        refined.as_ref(),
        None,
    );
    assert!(formatted.contains("ChatGPT authentication failed; sign in again"));
    assert!(!formatted.contains("access_token"));

    let detail_safe = br#"{"detail":"ChatGPT workspace policy denies access"}"#;
    let details = extract_openai_error_details(detail_safe);
    let (kind, refined) = refine_http_error(401, ProviderErrorKind::Authentication, details, true);
    assert_eq!(kind, ProviderErrorKind::Authentication);
    assert_eq!(
        refined.as_ref().and_then(|d| d.message.as_deref()),
        Some("ChatGPT workspace policy denies access")
    );
}

#[test]
fn openai_429_insufficient_quota_refines_to_quota_exceeded_and_extracts_reset_hint() {
    let body = br#"{"error":{"type":"insufficient_quota","code":"insufficient_quota","message":"You exceeded your current quota","resets_in_seconds":900}}"#;
    let details = extract_openai_error_details(body);
    let (kind, _) = refine_http_error(429, ProviderErrorKind::RateLimited, details, false);
    assert_eq!(kind, ProviderErrorKind::QuotaExceeded);
    let retry_after =
        merry_llm::provider_support::extract_http_retry_after(429, std::iter::empty(), body);
    assert_eq!(retry_after, Some(std::time::Duration::from_secs(900)));
}
