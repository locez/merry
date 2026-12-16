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
fn generation_config_rejects_unknown_fields_and_zero_max_output_tokens() {
    for invalid_field in ["service_tier", "allow_parallel_tool_calls"] {
        let error = serde_json::from_value::<GenerationConfig>(json!({
            "max_output_tokens": null,
            invalid_field: false
        }))
        .expect_err("unknown or legacy field must be rejected");
        assert!(
            error.to_string().contains(invalid_field),
            "unexpected error for {invalid_field}: {error}"
        );
    }

    let zero_error = serde_json::from_value::<GenerationConfig>(json!({
        "max_output_tokens": 0,
        "parallel_tool_calls": "auto"
    }))
    .expect_err("max_output_tokens == 0 must be rejected on deserialization");
    assert!(
        zero_error.to_string().contains("greater than zero"),
        "unexpected error: {zero_error}"
    );
}
