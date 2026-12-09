use merry_llm::{GenerationConfig, ModelCapabilities, ParallelToolCalls};
use serde_json::json;

#[test]
fn generation_parallel_tool_calls_resolve_against_provider_capabilities() {
    let supported =
        ModelCapabilities::new(true, true, true, true, None, None).expect("valid capabilities");
    let unsupported =
        ModelCapabilities::new(true, true, false, true, None, None).expect("valid capabilities");

    let default = GenerationConfig::default();
    assert_eq!(default.parallel_tool_calls(), ParallelToolCalls::Auto);
    assert_eq!(
        default
            .clone()
            .resolve_parallel_tool_calls(&supported)
            .expect("auto should resolve")
            .parallel_tool_calls(),
        ParallelToolCalls::Enabled
    );
    assert_eq!(
        default
            .resolve_parallel_tool_calls(&unsupported)
            .expect("auto should resolve")
            .parallel_tool_calls(),
        ParallelToolCalls::Disabled
    );
    assert!(
        GenerationConfig::new(None, true)
            .expect("valid generation config")
            .resolve_parallel_tool_calls(&unsupported)
            .is_err()
    );
    assert_eq!(
        serde_json::to_value(GenerationConfig::default()).expect("generation should serialize"),
        json!({
            "max_output_tokens": null,
            "parallel_tool_calls": "auto"
        })
    );
}

#[test]
fn generation_config_rejects_unknown_service_tier_field() {
    let error = serde_json::from_value::<GenerationConfig>(json!({
        "max_output_tokens": null,
        "service_tier": "priority"
    }))
    .expect_err("service_tier must be rejected as an unknown field");
    assert!(
        error.to_string().contains("service_tier"),
        "unexpected error: {error}"
    );
}
