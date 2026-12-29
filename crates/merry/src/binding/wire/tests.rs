use super::*;

#[cfg(feature = "openai-compatible")]
#[test]
fn interactive_settings_wire_deserializes_valid_proxy_policies_and_rejects_invalid_ones() {
    for proxy_json in [
        r#"{"mode":"system_env"}"#,
        r#"{"mode":"disabled"}"#,
        r#"{"mode":"explicit","url":"socks5h://127.0.0.1:1080"}"#,
    ] {
        let payload = format!(
            r#"{{"compaction_provider":{{"kind":"openai_compatible","api_key":"sk-test","model":"gpt-4.1-mini","proxy_policy":{proxy_json}}}}}"#
        );
        parse_interactive_settings_update(&payload)
            .expect("valid proxy_policy wire payload should parse");
    }

    let invalid_url = r#"{"compaction_provider":{"kind":"openai_compatible","api_key":"sk-test","model":"gpt-4.1-mini","proxy_policy":{"mode":"explicit","url":"ftp://127.0.0.1:21"}}}"#;
    assert!(matches!(
        parse_interactive_settings_update(invalid_url),
        Err(BindingProviderBuildError::Config(_))
    ));

    let extra_field = r#"{"compaction_provider":{"kind":"openai_compatible","api_key":"sk-test","model":"gpt-4.1-mini","proxy_policy":{"mode":"disabled","url":"http://127.0.0.1:8080"}}}"#;
    assert!(matches!(
        parse_interactive_settings_update(extra_field),
        Err(BindingProviderBuildError::Config(_))
    ));
}

#[test]
fn provider_extension_json_parsers_enforce_json_shape_and_domain_errors() {
    let headers = parse_provider_headers_json(r#"{"X-Session-Id":"${session_id}"}"#)
        .expect("valid headers JSON");
    assert!(!headers.is_empty());

    assert!(matches!(
        parse_provider_headers_json(r#"["not-an-object"]"#),
        Err(BindingProviderBuildError::Config(_))
    ));
    assert!(matches!(
        parse_provider_headers_json(r#"{"Host":"evil.example"}"#),
        Err(BindingProviderBuildError::Config(_))
    ));

    let extra = parse_provider_extra_body_json(r#"{"metadata":{"tenant":"acme"}}"#)
        .expect("valid extra_body JSON");
    assert!(!extra.is_empty());

    assert!(matches!(
        parse_provider_extra_body_json(r#""not-an-object""#),
        Err(BindingProviderBuildError::Config(_))
    ));
    assert!(matches!(
        parse_provider_extra_body_json(r#"{"stream":false}"#),
        Err(BindingProviderBuildError::Config(_))
    ));
}

#[cfg(feature = "openai-compatible")]
#[test]
fn interactive_settings_wire_forwards_and_validates_provider_extensions() {
    let valid_openai = r#"{"compaction_provider":{"kind":"openai_compatible","api_key":"sk-test","model":"gpt-4.1-mini","headers":{"X-Session-Id":"${session_id}"},"extra_body":{"store":true}}}"#;
    parse_interactive_settings_update(valid_openai)
        .expect("openai_compatible compaction provider with valid extensions should parse");

    let bad_header = r#"{"compaction_provider":{"kind":"openai_compatible","api_key":"sk-test","model":"gpt-4.1-mini","headers":{"Content-Type":"text/plain"}}}"#;
    assert!(matches!(
        parse_interactive_settings_update(bad_header),
        Err(BindingProviderBuildError::Config(_))
    ));

    let bad_extra_body = r#"{"compaction_provider":{"kind":"openai_compatible","api_key":"sk-test","model":"gpt-4.1-mini","extra_body":{"stream":true}}}"#;
    assert!(matches!(
        parse_interactive_settings_update(bad_extra_body),
        Err(BindingProviderBuildError::Config(_))
    ));
}

#[cfg(feature = "anthropic")]
#[test]
fn interactive_settings_wire_accepts_anthropic_provider_extensions() {
    let valid_anthropic = r#"{"compaction_provider":{"kind":"anthropic","api_key":"sk-ant-test","model":"claude-sonnet-4-5","headers":{"X-Trace":"${session_id}"},"extra_body":{"metadata":{"team":"core"}}}}"#;
    parse_interactive_settings_update(valid_anthropic)
        .expect("anthropic compaction provider with valid extensions should parse");
}

#[test]
fn blocked_reason_wire_serializes_unified_agent_timeout_budget_and_interrupt_variants() {
    let cases = [
        (
            AgentLoopBlockedReason::ActiveTimeout {
                timeout_secs: 5,
                elapsed_wall_secs: 25,
            },
            serde_json::json!({
                "kind": "active_timeout",
                "timeout_secs": 5,
                "elapsed_wall_secs": 25
            }),
        ),
        (
            AgentLoopBlockedReason::WaitTimeout {
                wall_timeout_secs: 15,
            },
            serde_json::json!({
                "kind": "wait_timeout",
                "wall_timeout_secs": 15
            }),
        ),
        (
            AgentLoopBlockedReason::TokenBudgetExceeded {
                used_tokens: 1200,
                max_total_tokens: 1000,
            },
            serde_json::json!({
                "kind": "token_budget_exceeded",
                "used_tokens": 1200,
                "max_total_tokens": 1000
            }),
        ),
        (
            AgentLoopBlockedReason::Interrupted {
                reason: merry_runtime::agent::InterruptReason::ParentRedirect,
            },
            serde_json::json!({
                "kind": "interrupted",
                "reason": "parent_redirect"
            }),
        ),
    ];

    for (reason, expected) in cases {
        let wire = blocked_reason_to_wire(&reason).expect("blocked reason maps to wire");
        let serialized = serde_json::to_value(&wire).expect("wire serializes");
        assert_eq!(serialized, expected);
    }
}

#[test]
fn gemini_wire_builder_and_media_summary_json_respect_feature_gate() {
    let payload = r#"{"compaction_provider":{"kind":"gemini","api_key":"gm-test","model":"gemini-2.5-pro","thinking_budget":1024,"files_api_enabled":false}}"#;
    let res = parse_interactive_settings_update(payload);
    #[cfg(feature = "gemini")]
    assert!(res.is_ok(), "gemini compaction provider should parse");
    #[cfg(not(feature = "gemini"))]
    assert!(matches!(
        res,
        Err(BindingProviderBuildError::FeatureDisabled {
            feature: "gemini",
            ..
        })
    ));

    let summary = crate::media::MediaSummary {
        artifact_id: Some(crate::media::ArtifactId::new("art-1").unwrap()),
        kind: crate::media::MediaKind::Image,
        mime_type: crate::media::MimeType::new("image/png").unwrap(),
        label: "[Image #1]".to_owned(),
        byte_len: 12,
        sha256: "0".repeat(64),
        filename: Some("demo.png".to_owned()),
        width: Some(2),
        height: Some(3),
        duration_ms: None,
        page_count: None,
    };
    let one = media_summary_to_json(&summary).expect("summary json");
    let many = media_summaries_to_json(std::slice::from_ref(&summary)).expect("summaries json");
    assert!(one.contains("\"image/png\"") && many.starts_with('['));
}
