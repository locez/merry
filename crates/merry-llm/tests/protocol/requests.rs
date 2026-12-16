use crate::{
    named_tool, system_message, test_request, test_tool_call, test_tool_continuation, user_message,
    weather_tool,
};
use merry_llm::{
    GenerationConfig, ModelInputItem, ModelName, ModelRequest, ModelResponseFormat,
    ModelStructuredOutputFormat, ModelToolResult, ModelToolResultContent, ToolChoice,
};
use schemars::Schema;
use serde_json::{Value, json};

#[test]
fn model_request_records_stable_tool_profile_hash() {
    let first = ModelRequest::new(
        ModelName::new("vendor/model-family:2025-04-14").expect("valid model name"),
        vec![user_message("Use tools.")],
        vec![named_tool("search_notes"), named_tool("read_file")],
        GenerationConfig::default(),
    )
    .expect("valid request");
    let reordered = ModelRequest::new(
        ModelName::new("vendor/model-family:2025-04-14").expect("valid model name"),
        vec![user_message("Use tools.")],
        vec![named_tool("read_file"), named_tool("search_notes")],
        GenerationConfig::default(),
    )
    .expect("valid request");
    let changed = ModelRequest::new(
        ModelName::new("vendor/model-family:2025-04-14").expect("valid model name"),
        vec![user_message("Use tools.")],
        vec![named_tool("read_file")],
        GenerationConfig::default(),
    )
    .expect("valid request");

    assert!(first.tool_profile_hash().as_str().starts_with("fnv1a64:"));
    assert_eq!(first.tool_profile_hash(), reordered.tool_profile_hash());
    assert_ne!(first.tool_profile_hash(), changed.tool_profile_hash());
}

#[test]
fn model_request_rejects_mismatched_tool_profile_hash() {
    let mut value = serde_json::to_value(test_request()).expect("request should serialize");
    value["tool_profile_hash"] = Value::String("fnv1a64:0000000000000000".to_owned());

    assert!(serde_json::from_value::<ModelRequest>(value).is_err());
}

#[test]
fn model_request_stable_prefix_hash_tracks_base_instructions_and_tools() {
    let model = ModelName::new("vendor/model-family:2025-04-14").expect("valid model name");
    let build = |system: &str, user: &str, tools| {
        ModelRequest::new_with_input_and_stable_prefix(
            model.clone(),
            vec![
                ModelInputItem::Message(system_message(system)),
                ModelInputItem::Message(user_message(user)),
            ],
            tools,
            GenerationConfig::default(),
            1,
        )
        .expect("valid request")
    };
    let first = build(
        "Base runtime instructions.",
        "Use tools for request one.",
        vec![named_tool("search_notes"), named_tool("read_file")],
    );
    let changed_dynamic = build(
        "Base runtime instructions.",
        "Use tools for request two.",
        vec![named_tool("search_notes"), named_tool("read_file")],
    );
    let reordered_tools = build(
        "Base runtime instructions.",
        "Use tools for request one.",
        vec![named_tool("read_file"), named_tool("search_notes")],
    );
    let changed_base = build(
        "Changed runtime instructions.",
        "Use tools for request one.",
        vec![named_tool("search_notes"), named_tool("read_file")],
    );
    let changed_tool_profile = build(
        "Base runtime instructions.",
        "Use tools for request one.",
        vec![named_tool("read_file")],
    );

    assert_eq!(first.stable_prefix_message_count(), 1);
    assert_eq!(first.stable_prefix_messages().len(), 1);
    assert_eq!(first.dynamic_messages().len(), 1);
    assert!(first.stable_prefix_hash().as_str().starts_with("fnv1a64:"));
    assert!(
        first
            .dynamic_context_hash()
            .as_str()
            .starts_with("fnv1a64:")
    );
    assert_eq!(
        first.stable_prefix_hash(),
        changed_dynamic.stable_prefix_hash()
    );
    assert_ne!(
        first.dynamic_context_hash(),
        changed_dynamic.dynamic_context_hash()
    );
    assert_ne!(
        first.stable_prefix_hash(),
        changed_base.stable_prefix_hash()
    );
    assert_ne!(
        first.stable_prefix_hash(),
        changed_tool_profile.stable_prefix_hash()
    );
    assert_eq!(
        first.tool_profile_hash(),
        reordered_tools.tool_profile_hash(),
        "tool_profile_hash tracks the unordered tool set identity"
    );
    assert_ne!(
        first.stable_prefix_hash(),
        reordered_tools.stable_prefix_hash(),
        "reordering provider-visible tools breaks KV cache and must change stable_prefix_hash"
    );
}

#[test]
fn model_request_preserves_ordered_input_items_and_hashes_dynamic_tail() {
    let call = test_tool_call();
    let result = ModelToolResult::succeeded(
        call.id().clone(),
        ModelToolResultContent::text("file contents").expect("valid result content"),
    );

    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("vendor/model-family:2025-04-14").expect("valid model name"),
        vec![
            ModelInputItem::Message(system_message("Base runtime instructions.")),
            ModelInputItem::Message(user_message("first user")),
            ModelInputItem::ToolCall(call),
            ModelInputItem::ToolResult(result),
            ModelInputItem::Message(user_message("second user")),
        ],
        vec![weather_tool()],
        GenerationConfig::default(),
        1,
    )
    .expect("valid ordered request");

    assert_eq!(request.stable_prefix_item_count(), 1);
    assert_eq!(request.input().len(), 5);
    assert!(matches!(request.input()[2], ModelInputItem::ToolCall(_)));
    assert!(matches!(request.input()[3], ModelInputItem::ToolResult(_)));
    assert_eq!(request.dynamic_input().len(), 4);
    assert!(
        request
            .dynamic_context_hash()
            .as_str()
            .starts_with("fnv1a64:")
    );
}

#[test]
fn model_request_rejects_non_system_stable_prefix_message() {
    let err = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("vendor/model-family:2025-04-14").expect("valid model name"),
        vec![ModelInputItem::Message(user_message(
            "User text must not be stable prefix.",
        ))],
        Vec::new(),
        GenerationConfig::default(),
        1,
    )
    .expect_err("stable prefix should be system/developer layer only");

    assert!(err.to_string().contains("stable prefix messages"));
}

#[test]
fn model_request_rejects_mismatched_context_hashes() {
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("vendor/model-family:2025-04-14").expect("valid model name"),
        vec![
            ModelInputItem::Message(system_message("Base runtime instructions.")),
            ModelInputItem::Message(user_message("Use tools.")),
        ],
        vec![named_tool("read_file")],
        GenerationConfig::default(),
        1,
    )
    .expect("valid request");

    let mut stable_value = serde_json::to_value(&request).expect("request should serialize");
    stable_value["stable_prefix_hash"] = Value::String("fnv1a64:0000000000000000".to_owned());
    assert!(serde_json::from_value::<ModelRequest>(stable_value).is_err());

    let mut dynamic_value = serde_json::to_value(request).expect("request should serialize");
    dynamic_value["dynamic_context_hash"] = Value::String("fnv1a64:0000000000000000".to_owned());
    assert!(serde_json::from_value::<ModelRequest>(dynamic_value).is_err());
}

#[test]
fn model_request_can_carry_structured_output_contract() {
    let schema = Schema::try_from(json!({
        "type": "object",
        "properties": {
            "answer": { "type": "string" }
        },
        "required": ["answer"],
        "additionalProperties": false
    }))
    .expect("test schema should parse");
    let format = ModelResponseFormat::StructuredOutput(
        ModelStructuredOutputFormat::new("answer_payload", schema.clone())
            .expect("valid structured output format"),
    );
    let request = ModelRequest::new_with_input_and_stable_prefix_and_response_format(
        ModelName::new("vendor/model-family:2025-04-14").expect("valid model name"),
        vec![ModelInputItem::Message(user_message("Answer as JSON."))],
        Vec::new(),
        GenerationConfig::default(),
        0,
        Some(format.clone()),
    )
    .expect("valid structured request");

    assert_eq!(request.response_format(), Some(&format));

    let value = serde_json::to_value(&request).expect("request should serialize");
    assert_eq!(value["response_format"]["type"], json!("structured_output"));
    assert_eq!(value["response_format"]["name"], json!("answer_payload"));
    assert_eq!(value["response_format"]["strict"], json!(true));
    assert_eq!(
        value["response_format"]["schema"],
        serde_json::to_value(schema).expect("schema serializes")
    );

    let decoded = serde_json::from_value::<ModelRequest>(value).expect("request should decode");
    assert_eq!(decoded.response_format(), Some(&format));
}

#[test]
fn model_request_json_has_no_provider_conversation_or_openai_tool_wrappers() {
    let continuation = test_tool_continuation();
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("vendor/model-family:2025-04-14").expect("valid model name"),
        vec![
            ModelInputItem::Message(user_message("Continue after checking the weather.")),
            ModelInputItem::ToolCall(continuation.call().clone()),
            ModelInputItem::ToolResult(continuation.result().clone()),
        ],
        vec![weather_tool()],
        GenerationConfig::new(Some(128), false).expect("valid generation config"),
        0,
    )
    .expect("valid request");
    let value = serde_json::to_value(request).expect("request should serialize");

    assert!(value.get("previous_response_id").is_none());
    assert!(value.get("thread_id").is_none());
    assert!(value.get("store").is_none());
    assert!(value.get("session_id").is_none());
    assert!(value.get("ledger_id").is_none());
    assert!(value.get("tool_call_id").is_none());
    assert!(value.get("tool_calls").is_none());

    let tool = &value["tools"][0];
    assert_eq!(tool["name"], json!("lookup_weather"));
    assert!(tool.get("function").is_none());
    assert_ne!(tool.get("type"), Some(&json!("function")));

    let continuation = &value["continuations"][0];
    assert!(continuation["call"].get("tool_call_id").is_none());
    assert!(continuation["result"].get("tool_call_id").is_none());
    assert_eq!(
        continuation["result"]["call_id"],
        json!("call.provider/abc-123")
    );
}

#[test]
fn model_request_wire_infers_missing_boundaries_and_rejects_invalid_ones() {
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("vendor/model-family:2025-04-14").expect("valid model name"),
        vec![
            ModelInputItem::Message(system_message("Base instructions.")),
            ModelInputItem::Message(system_message("Checkpoint summary.")),
            ModelInputItem::Message(user_message("Inspect the bug.")),
            ModelInputItem::Message(user_message("<ui_state>\nopen\n</ui_state>")),
        ],
        Vec::new(),
        GenerationConfig::default(),
        1,
    )
    .expect("valid request")
    .with_segment_boundaries(2, 3)
    .expect("valid explicit boundaries");

    // Legacy JSON lacking `leading_system_item_count` and `turn_volatile_start`
    // must deserialize with inferred leading-system count and `turn_volatile_start = input.len()`.
    let mut legacy = serde_json::to_value(&request).expect("serialize");
    let obj = legacy.as_object_mut().expect("object");
    obj.remove("leading_system_item_count");
    obj.remove("turn_volatile_start");
    let decoded = serde_json::from_value::<ModelRequest>(legacy).expect("legacy json decodes");
    assert_eq!(decoded.leading_system_item_count(), 2);
    assert_eq!(decoded.turn_volatile_start(), 4);
    assert!(decoded.turn_volatile_input().is_empty());

    // Invalid boundary order or out-of-bounds indices must fail.
    assert!(request.clone().with_segment_boundaries(3, 3).is_err());
    assert!(request.clone().with_segment_boundaries(2, 1).is_err());
    assert!(request.clone().with_segment_boundaries(2, 5).is_err());

    // Legacy `messages`-only payloads (without `input`) and `stable_prefix_item_count` alias must reject.
    let mut missing_input = serde_json::to_value(&request).expect("serialize");
    missing_input
        .as_object_mut()
        .expect("object")
        .remove("input");
    assert!(serde_json::from_value::<ModelRequest>(missing_input).is_err());

    let mut legacy_alias = serde_json::to_value(&request).expect("serialize");
    legacy_alias
        .as_object_mut()
        .expect("object")
        .insert("stable_prefix_item_count".to_owned(), json!(1));
    assert!(serde_json::from_value::<ModelRequest>(legacy_alias).is_err());

    // Derived `messages` / `continuations` must match `input` when present.
    let mut mismatched_messages = serde_json::to_value(&request).expect("serialize");
    mismatched_messages["messages"] = json!([]);
    assert!(serde_json::from_value::<ModelRequest>(mismatched_messages).is_err());

    let mut mismatched_continuations = serde_json::to_value(&request).expect("serialize");
    mismatched_continuations["continuations"] = json!([test_tool_continuation()]);
    assert!(serde_json::from_value::<ModelRequest>(mismatched_continuations).is_err());
}

#[test]
fn generation_config_omits_default_auto_tool_choice_and_round_trips_none() {
    let default_json = serde_json::to_value(GenerationConfig::default()).expect("serialize");
    assert!(default_json.get("tool_choice").is_none());

    let none_cfg = GenerationConfig::default().with_tool_choice(ToolChoice::None);
    let none_json = serde_json::to_value(&none_cfg).expect("serialize");
    assert_eq!(none_json["tool_choice"], json!("none"));
    let decoded: GenerationConfig = serde_json::from_value(none_json).expect("decode");
    assert_eq!(decoded.tool_choice(), ToolChoice::None);
}

#[test]
fn response_format_supports_non_strict_schema_and_json_object_round_trip() {
    let schema = Schema::try_from(json!({
        "type": "object",
        "properties": { "answer": { "type": "string" } }
    }))
    .expect("valid schema");
    let non_strict = ModelResponseFormat::StructuredOutput(
        ModelStructuredOutputFormat::new("answer_payload", schema)
            .expect("valid format")
            .with_strict(false),
    );
    let encoded = serde_json::to_value(&non_strict).expect("serialize non-strict");
    assert_eq!(encoded["strict"], json!(false));
    let decoded: ModelResponseFormat = serde_json::from_value(encoded).expect("decode non-strict");
    assert_eq!(decoded, non_strict);

    let json_obj = ModelResponseFormat::JsonObject;
    let encoded_obj = serde_json::to_value(&json_obj).expect("serialize json_object");
    assert_eq!(encoded_obj, json!({ "type": "json_object" }));
    let decoded_obj: ModelResponseFormat =
        serde_json::from_value(encoded_obj).expect("decode json_object");
    assert_eq!(decoded_obj, ModelResponseFormat::JsonObject);

    let default_caps = merry_llm::ModelCapabilities::default();
    assert!(!default_caps.supports_structured_output());
    assert!(!default_caps.supports_json_object());
    let caps_json = serde_json::to_value(&default_caps).expect("serialize default caps");
    assert!(caps_json.get("structured_output").is_none());
    assert!(caps_json.get("json_object").is_none());

    let enabled_caps = default_caps
        .with_structured_output(true)
        .with_json_object(true);
    let enabled_json = serde_json::to_value(&enabled_caps).expect("serialize enabled caps");
    let decoded_caps: merry_llm::ModelCapabilities =
        serde_json::from_value(enabled_json).expect("decode enabled caps");
    assert!(decoded_caps.supports_structured_output());
    assert!(decoded_caps.supports_json_object());
}
