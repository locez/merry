use crate::{
    assert_json_round_trip, assert_schema_compiles, test_diagnostic, test_request, test_response,
    test_tool_call, test_tool_continuation, test_tool_result, user_message,
};
use merry_core::ToolCallResultStatus;
use merry_llm::{
    FinishReason, GenerationConfig, ModelCapabilities, ModelContent, ModelEvent, ModelMessage,
    ModelMessageRole, ModelName, ModelOutput, ModelReasoning, ModelRequest, ModelResponse,
    ModelResponseFormat, ModelStructuredOutputFormat, ModelToolCall, ModelToolCallId,
    ModelToolContinuation, ModelToolResult, ModelToolResultContent, ParallelToolCalls,
    ReasoningEffort, ReasoningInputReplay, ReasoningReplayBlock, ToolArguments, Usage,
};
use serde_json::json;

#[test]
fn protocol_types_round_trip_through_json() {
    assert_json_round_trip(&ModelName::new("vendor/model:latest").expect("valid model name"));
    assert_json_round_trip(&ModelToolCallId::new("call.vendor/123").expect("valid call id"));
    assert_json_round_trip(&ModelContent::text("hello").expect("valid text content"));
    assert_json_round_trip(&user_message("hello"));
    assert_json_round_trip(&ModelReasoning::new("think first").expect("valid reasoning"));
    assert_json_round_trip(
        &GenerationConfig::new(Some(256), false).expect("valid generation config"),
    );
    assert_json_round_trip(&test_request());
    assert_json_round_trip(
        &ModelToolResultContent::text("Sunny").expect("valid text result content"),
    );
    assert_json_round_trip(
        &ModelToolResultContent::json(r#"{"temperature_c":22}"#)
            .expect("valid JSON result content"),
    );
    assert_json_round_trip(&test_tool_result());
    assert_json_round_trip(&ModelToolResult::failed(
        test_tool_call().id().clone(),
        ModelToolResultContent::text("Tool execution failed")
            .expect("valid failure result content"),
        test_diagnostic(),
    ));
    assert_json_round_trip(&test_tool_continuation());
    assert_json_round_trip(&Usage::new(5, 8));
    assert_json_round_trip(
        &ModelCapabilities::new(true, true, false, true, Some(8192), Some(2048))
            .expect("valid capabilities"),
    );
    assert_json_round_trip(
        &ModelCapabilities::new(true, true, false, true, Some(8192), Some(2048))
            .expect("valid capabilities")
            .with_reasoning_input_replay(ReasoningInputReplay::PlainText),
    );
    assert_json_round_trip(
        &ModelCapabilities::new(true, true, false, true, Some(8192), Some(2048))
            .expect("valid capabilities")
            .with_reasoning_input_replay(ReasoningInputReplay::ReplayBlocksOnly),
    );
    assert_json_round_trip(&test_tool_call());
    assert_json_round_trip(&ModelOutput::text("hello"));
    assert_json_round_trip(&test_response());
    assert_json_round_trip(&ModelEvent::Started);
    assert_json_round_trip(&ModelEvent::OutputTextDelta {
        delta: "partial".to_owned(),
    });
    assert_json_round_trip(&ModelEvent::ReasoningTextDelta {
        delta: "thinking".to_owned(),
    });
    assert_json_round_trip(&ModelEvent::ToolCallRequested {
        call: test_tool_call(),
    });
    assert_json_round_trip(&ModelEvent::Completed {
        response: test_response(),
    });
}

#[test]
fn schema_generation_compiles_for_public_protocol_types() {
    assert_schema_compiles::<ModelName>();
    assert_schema_compiles::<ModelToolCallId>();
    assert_schema_compiles::<ToolArguments>();
    assert_schema_compiles::<ModelToolCall>();
    assert_schema_compiles::<ModelToolResultContent>();
    assert_schema_compiles::<ModelToolResult>();
    assert_schema_compiles::<ModelToolContinuation>();
    assert_schema_compiles::<ModelContent>();
    assert_schema_compiles::<ModelMessageRole>();
    assert_schema_compiles::<ModelMessage>();
    assert_schema_compiles::<ModelReasoning>();
    assert_schema_compiles::<ReasoningReplayBlock>();
    assert_schema_compiles::<GenerationConfig>();
    assert_schema_compiles::<ParallelToolCalls>();
    assert_schema_compiles::<ModelStructuredOutputFormat>();
    assert_schema_compiles::<ModelResponseFormat>();
    assert_schema_compiles::<ModelRequest>();
    assert_schema_compiles::<ModelOutput>();
    assert_schema_compiles::<FinishReason>();
    assert_schema_compiles::<Usage>();
    assert_schema_compiles::<ModelResponse>();
    assert_schema_compiles::<ModelEvent>();
    assert_schema_compiles::<ModelCapabilities>();
    assert_schema_compiles::<ReasoningInputReplay>();
}

#[test]
fn model_capabilities_reasoning_replay_wire_compat_and_round_trip() {
    let base = ModelCapabilities::new(true, true, false, true, Some(8192), Some(2048))
        .expect("valid capabilities");
    let default_json = serde_json::to_value(&base).expect("serialize default");
    assert!(default_json.get("replays_reasoning_input").is_none());
    assert!(default_json.get("reasoning_input_replay").is_none());

    let blocks_only = base
        .clone()
        .with_reasoning_input_replay(ReasoningInputReplay::ReplayBlocksOnly);
    let blocks_json = serde_json::to_value(&blocks_only).expect("serialize replay_blocks_only");
    assert_eq!(blocks_json["replays_reasoning_input"], json!(true));
    assert_eq!(
        blocks_json["reasoning_input_replay"],
        json!("replay_blocks_only")
    );
    let decoded_blocks: ModelCapabilities =
        serde_json::from_value(blocks_json).expect("deserialize replay_blocks_only");
    assert_eq!(
        decoded_blocks.reasoning_input_replay(),
        ReasoningInputReplay::ReplayBlocksOnly
    );
    assert!(decoded_blocks.replays_reasoning_input());

    let legacy_true: ModelCapabilities = serde_json::from_value(json!({
        "streaming": true,
        "tool_calls": true,
        "parallel_tool_calls": false,
        "usage_reporting": true,
        "max_input_tokens": 8192,
        "max_output_tokens": 2048,
        "replays_reasoning_input": true
    }))
    .expect("legacy replays_reasoning_input=true should deserialize");
    assert_eq!(
        legacy_true.reasoning_input_replay(),
        ReasoningInputReplay::PlainText
    );
    assert!(legacy_true.replays_reasoning_input());

    let legacy_false: ModelCapabilities = serde_json::from_value(json!({
        "streaming": true,
        "tool_calls": true,
        "parallel_tool_calls": false,
        "usage_reporting": true,
        "max_input_tokens": 8192,
        "max_output_tokens": 2048,
        "replays_reasoning_input": false
    }))
    .expect("legacy replays_reasoning_input=false should deserialize");
    assert_eq!(
        legacy_false.reasoning_input_replay(),
        ReasoningInputReplay::None
    );
    assert!(!legacy_false.replays_reasoning_input());
}

#[test]
fn validation_rejects_invalid_protocol_values() {
    assert!(
        ModelRequest::new(
            ModelName::new("model").expect("valid model name"),
            Vec::new(),
            Vec::new(),
            GenerationConfig::default(),
        )
        .is_err()
    );

    assert!(ModelContent::text("").is_err());
    assert!(ModelContent::text("   ").is_err());
    assert!(ModelReasoning::new("").is_err());
    assert!(ModelReasoning::new("   ").is_err());
    assert!(serde_json::from_value::<ModelReasoning>(json!({ "text": "   " })).is_err());
    assert!(serde_json::from_value::<ModelContent>(json!({ "type": "text", "text": "" })).is_err());
    assert!(
        serde_json::from_value::<ModelContent>(json!({ "type": "text", "text": "   " })).is_err()
    );
    assert!(
        ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::text("valid").expect("valid content"),
        )
        .is_ok()
    );

    for invalid in ["", "   ", " leading", "trailing ", "has\nnewline"] {
        assert!(
            ModelName::new(invalid).is_err(),
            "{invalid:?} should reject"
        );
        assert!(
            ModelToolCallId::new(invalid).is_err(),
            "{invalid:?} should reject"
        );
    }

    let overlong = "m".repeat(257);
    assert!(ModelName::new(&overlong).is_err());
    assert!(ModelToolCallId::new(&overlong).is_err());
    assert!(GenerationConfig::new(Some(0), false).is_err());
    assert!(ReasoningEffort::new("").is_err());
    assert!(ReasoningEffort::new(" leading").is_err());
    assert!(ReasoningEffort::new("has\nnewline").is_err());
    assert!(ModelCapabilities::new(true, false, false, false, Some(0), None).is_err());

    assert!(ToolArguments::try_from(json!("not an object")).is_err());
    assert!(ToolArguments::try_from(json!([["city", "Shanghai"]])).is_err());
    assert!(serde_json::from_value::<ToolArguments>(json!(null)).is_err());
    assert!(ModelToolResultContent::text("").is_err());
    assert!(ModelToolResultContent::text("   ").is_err());
    assert!(ModelToolResultContent::json("").is_err());
    assert!(ModelToolResultContent::json("   ").is_err());
    assert!(
        serde_json::from_value::<ModelToolResultContent>(json!({ "type": "text", "text": "" }))
            .is_err()
    );
    assert!(
        serde_json::from_value::<ModelToolResultContent>(json!({ "type": "json", "json": "   " }))
            .is_err()
    );
    assert!(
        serde_json::from_value::<ModelMessage>(json!({
            "role": "user",
            "content": { "type": "text", "text": "" }
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelRequest>(json!({
            "model": "model",
            "input": [],
            "tools": [],
            "generation": { "max_output_tokens": null, "parallel_tool_calls": "disabled" }
        }))
        .is_err()
    );
    assert!(
        ModelToolResult::new(
            test_tool_call().id().clone(),
            ToolCallResultStatus::Succeeded,
            ModelToolResultContent::text("ok").expect("valid content"),
            Some(test_diagnostic()),
        )
        .is_err()
    );
    assert!(
        ModelToolResult::new(
            test_tool_call().id().clone(),
            ToolCallResultStatus::Failed,
            ModelToolResultContent::text("failed").expect("valid content"),
            None,
        )
        .is_err()
    );
}

#[test]
fn tagged_protocol_json_rejects_unknown_fields() {
    assert!(
        serde_json::from_value::<ModelContent>(
            json!({ "type": "text", "text": "hello", "unexpected": true })
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelEvent>(json!({
            "type": "started",
            "unexpected": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelEvent>(json!({
            "type": "output_text_delta",
            "delta": "partial",
            "unexpected": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelOutput>(json!({
            "type": "text",
            "text": "hello",
            "unexpected": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelOutput>(json!({
            "type": "tool_call",
            "call": test_tool_call(),
            "unexpected": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelToolCall>(json!({
            "id": "call.provider/abc-123",
            "name": "lookup_weather",
            "arguments": { "city": "Shanghai" },
            "unexpected": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelToolResultContent>(
            json!({ "type": "text", "text": "hello", "unexpected": true })
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelToolResult>(json!({
            "call_id": "call.provider/abc-123",
            "status": "succeeded",
            "content": { "type": "text", "text": "hello" },
            "diagnostic": null,
            "unexpected": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelToolContinuation>(json!({
            "call": test_tool_call(),
            "result": test_tool_result(),
            "unexpected": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ModelRequest>(json!({
            "model": "model",
            "input": [{ "kind": "message", "item": { "role": "user", "content": { "type": "text", "text": "hello" } } }],
            "tools": [],
            "generation": { "max_output_tokens": null, "parallel_tool_calls": "disabled" },
            "unexpected": true
        }))
        .is_err()
    );
}

#[test]
fn broad_provider_identifiers_are_allowed_without_tool_name_rules() {
    let model = ModelName::new("vendor/model.family:2026-05-17").expect("valid model name");
    let call_id = ModelToolCallId::new("call.provider/opaque.id:42").expect("valid call id");

    assert_eq!(model.as_str(), "vendor/model.family:2026-05-17");
    assert_eq!(call_id.as_str(), "call.provider/opaque.id:42");
}

#[test]
fn usage_total_and_optional_subcounts_are_provider_neutral() {
    let basic = Usage::new(7, 9);
    assert_eq!(basic.input_tokens(), 7);
    assert_eq!(basic.cached_input_tokens(), None);
    assert_eq!(basic.output_tokens(), 9);
    assert_eq!(basic.reasoning_output_tokens(), None);
    assert_eq!(basic.total_tokens(), 16);

    let detailed = Usage::with_details(11, Some(8), 5, Some(2), 16);
    assert_eq!(detailed.cached_input_tokens(), Some(8));
    assert_eq!(detailed.reasoning_output_tokens(), Some(2));
    assert_eq!(detailed.total_tokens(), 16);
}

#[test]
fn model_reasoning_replay_blocks_round_trip_and_validate() {
    let blocks = vec![
        ReasoningReplayBlock::SignedThinking {
            text: "check plan".to_owned(),
            signature: "sig-anthropic-1".to_owned(),
        },
        ReasoningReplayBlock::RedactedThinking {
            data: "opaque-redacted-payload".to_owned(),
        },
        ReasoningReplayBlock::EncryptedReasoning {
            id: Some("rs_123".to_owned()),
            summary: vec!["summary line".to_owned()],
            encrypted_content: "enc-openai-payload".to_owned(),
        },
        ReasoningReplayBlock::ToolCallSignature {
            call_id: ModelToolCallId::new("call-gemini-1").expect("valid call id"),
            signature: "sig-gemini-1".to_owned(),
        },
    ];

    let replay_only =
        ModelReasoning::with_replay_blocks("", blocks.clone()).expect("replay-only reasoning");
    assert_eq!(replay_only.text(), "");
    assert_eq!(replay_only.replay_blocks(), blocks.as_slice());
    assert_json_round_trip(&replay_only);

    let response = ModelResponse::new(vec![ModelOutput::text("ok")], FinishReason::Stop, None)
        .with_reasoning_replay(blocks.clone());
    assert_eq!(response.reasoning_replay(), blocks.as_slice());
    assert_json_round_trip(&response);

    assert!(ModelReasoning::with_replay_blocks("", Vec::new()).is_err());
    assert!(ModelReasoning::with_replay_blocks("   ", Vec::new()).is_err());

    for invalid in [
        ReasoningReplayBlock::SignedThinking {
            text: "t".to_owned(),
            signature: "  ".to_owned(),
        },
        ReasoningReplayBlock::RedactedThinking {
            data: String::new(),
        },
        ReasoningReplayBlock::EncryptedReasoning {
            id: Some(" ".to_owned()),
            summary: Vec::new(),
            encrypted_content: "enc".to_owned(),
        },
        ReasoningReplayBlock::EncryptedReasoning {
            id: None,
            summary: Vec::new(),
            encrypted_content: "  ".to_owned(),
        },
        ReasoningReplayBlock::ToolCallSignature {
            call_id: ModelToolCallId::new("call-1").expect("valid call id"),
            signature: String::new(),
        },
    ] {
        assert!(invalid.validate().is_err());
        assert!(ModelReasoning::with_replay_blocks("ok", vec![invalid.clone()]).is_err());
        let raw = serde_json::to_value(&invalid).expect("serializes");
        assert!(serde_json::from_value::<ReasoningReplayBlock>(raw).is_err());
    }
    assert!(
        serde_json::from_value::<ReasoningReplayBlock>(json!({
            "type": "redacted_thinking",
            "data": "ok",
            "extra": true
        }))
        .is_err()
    );

    let filtered = ModelResponse::new(vec![ModelOutput::text("ok")], FinishReason::Stop, None)
        .with_reasoning_replay(vec![
            ReasoningReplayBlock::RedactedThinking {
                data: "  ".to_owned(),
            },
            blocks[1].clone(),
        ]);
    assert_eq!(filtered.reasoning_replay(), &[blocks[1].clone()]);
}
