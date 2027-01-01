use super::*;
use crate::parse::AnthropicStreamParser;
use merry_core::{MimeType, ToolInputSchema, ToolName, ToolSpec};
use merry_llm::{
    GenerationConfig, ModelContent, ModelEvent, ModelInputItem, ModelMedia, ModelMessage,
    ModelName, ModelReasoning, ModelToolCall, ModelToolCallId, ModelToolResult,
    ModelToolResultContent, ReasoningReplayBlock, ToolArguments, ToolChoice,
};
use schemars::Schema;
use serde_json::json;
use std::sync::Arc;

#[test]
fn renders_system_tool_batches_results_and_output_limit() {
    let call_1 = call("call-1", "a");
    let call_2 = call("call-2", "b");
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "Be concise"),
            message(ModelMessageRole::User, "Search twice"),
            ModelInputItem::ToolCall(call_1.clone()),
            ModelInputItem::ToolCall(call_2.clone()),
            ModelInputItem::ToolResult(result(&call_2, "two")),
            ModelInputItem::ToolResult(result(&call_1, "one")),
        ],
        vec![tool_spec()],
        GenerationConfig::new(Some(777), true).expect("valid generation"),
        1,
    )
    .expect("valid request");
    let rendered = render_request(&request);

    assert_eq!(
        rendered["system"],
        json!([{
            "type": "text",
            "text": "Be concise",
            "cache_control": { "type": "ephemeral" }
        }])
    );
    assert_eq!(
        rendered["tools"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );
    assert_eq!(rendered["max_tokens"], 777);
    assert_eq!(rendered["stream"], true);
    assert_eq!(rendered["messages"][1]["role"], "assistant");
    assert_eq!(rendered["messages"][1]["content"][0]["type"], "tool_use");
    assert_eq!(rendered["messages"][1]["content"][1]["id"], "call-2");
    assert_eq!(rendered["messages"][2]["role"], "user");
    assert_eq!(
        rendered["messages"][2]["content"][0]["tool_use_id"],
        "call-2"
    );
    assert!(rendered.get("tool_choice").is_none());
}

#[test]
fn renders_user_png_as_ordered_anthropic_image_content() {
    let img = ModelMedia::png(
        "[Image #1]",
        Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 42]),
        1,
        1,
    )
    .expect("valid image");
    let content = ModelContent::user_with_media("inspect [Image #1]", vec![img.clone()])
        .expect("valid image content");
    let assistant_parts = vec![ModelContentPart::Media { media: img }];
    let assistant = ModelMessage::new(
        ModelMessageRole::Assistant,
        ModelContent::from_parts(assistant_parts).expect("valid assistant media"),
    )
    .expect("valid assistant message");
    let request = ModelRequest::new(
        ModelName::new("claude-image-test").expect("valid model"),
        vec![
            ModelMessage::new(ModelMessageRole::User, content).expect("valid user message"),
            assistant,
        ],
        Vec::new(),
        GenerationConfig::default(),
    )
    .expect("valid request");

    let rendered = render_request(&request);

    assert_eq!(
        rendered["messages"][0]["content"],
        json!([
            {"type": "text", "text": "<image name=[Image #1]>"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgoq"}},
            {"type": "text", "text": "</image>"},
            {"type": "text", "text": "inspect [Image #1]"}
        ])
    );
    assert_eq!(rendered["messages"][1]["role"], "assistant");
    assert_eq!(
        rendered["messages"][1]["content"],
        json!([{"type": "text", "text": "[Assistant media: [Image #1] (image/png, 9 bytes)]", "cache_control": {"type": "ephemeral"}}])
    );
}

#[test]
fn renders_tool_result_media_natively_and_preserves_cache_breakpoints() {
    let call_1 = call("call-1", "a");
    let call_2 = call("call-2", "b");
    let screenshot = ModelMedia::png(
        "browser-snapshot.png",
        Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 42]),
        1,
        1,
    )
    .expect("valid image");
    let result_1 = result(&call_1, "one");
    let result_2 = result(&call_2, "two").with_media(vec![screenshot]);
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-image-test").expect("valid model"),
        vec![
            ModelInputItem::ToolCall(call_1),
            ModelInputItem::ToolCall(call_2),
            ModelInputItem::ToolResult(result_1),
            ModelInputItem::ToolResult(result_2),
        ],
        Vec::new(),
        GenerationConfig::default(),
        0,
    )
    .expect("valid request");

    let rendered = render_request(&request);

    assert_eq!(rendered["messages"].as_array().expect("messages").len(), 3);
    assert_eq!(rendered["messages"][2]["role"], "user");
    assert_eq!(
        rendered["messages"][2]["content"],
        json!([
            {"type": "tool_result", "tool_use_id": "call-1", "content": "one", "is_error": false},
            {
                "type": "tool_result",
                "tool_use_id": "call-2",
                "content": [
                    {"type": "text", "text": "two"},
                    {"type": "text", "text": "<image name=browser-snapshot.png>"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgoq"}},
                    {"type": "text", "text": "</image>"}
                ],
                "is_error": false,
                "cache_control": {"type": "ephemeral"}
            }
        ])
    );
}

#[test]
fn renders_multimodal_images_documents_flags_files_beta_and_rejects_audio_video() {
    let mt = |s| MimeType::new(s).unwrap();
    let sha = "c".repeat(64);
    let ib = |m, b: &[u8]| ModelMedia::inline_bytes(mt(m), "b", b).unwrap();
    let ru = |m, u: &str| ModelMedia::remote_url(mt(m), "u", u.into()).unwrap();
    let pf = |m, id: &str| {
        ModelMedia::provider_file(mt(m), "f", sha.clone(), 4, id.into(), None, "a:1".into())
            .unwrap()
    };
    let req = |m| {
        let msg = ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::user_with_media("x", m).unwrap(),
        )
        .unwrap();
        ModelRequest::new(
            ModelName::new("claude-sonnet").unwrap(),
            vec![msg],
            vec![],
            GenerationConfig::default(),
        )
        .unwrap()
    };
    let media = vec![
        ib("image/jpeg", &[0xff, 0xd8, 0xff, 0xe0]),
        ru("image/webp", "https://example.com/a.webp"),
        pf("image/gif", "file_img"),
        ib("application/pdf", b"%PDF-1.7"),
        ru("application/pdf", "https://example.com/a.pdf"),
        pf("application/pdf", "file_pdf"),
        ib("text/plain", b"plain notes"),
    ];
    let cfg = AnthropicProviderConfig::new("sk-ant-test").unwrap();
    let (bytes, uses_files) = render_anthropic_request_bytes(&cfg, &req(media)).unwrap();
    assert!(uses_files);
    let blocks = serde_json::from_slice::<Value>(&bytes).unwrap()["messages"][0]["content"].clone();
    for (i, exp) in [
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "/9j/4A=="}}),
        json!({"type": "image", "source": {"type": "url", "url": "https://example.com/a.webp"}}),
        json!({"type": "image", "source": {"type": "file", "file_id": "file_img"}}),
        json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjc="}}),
        json!({"type": "document", "source": {"type": "url", "url": "https://example.com/a.pdf"}}),
        json!({"type": "document", "source": {"type": "file", "file_id": "file_pdf"}}),
        json!({"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "plain notes"}}),
    ].into_iter().enumerate() {
        assert_eq!(blocks[i * 3 + 1], exp);
    }
    for (m, b) in [
        ("audio/mpeg", b"ID3x".as_slice()),
        ("video/mp4", b"\0\0\0\x18ftyp".as_slice()),
    ] {
        assert!(matches!(
            render_anthropic_request(&cfg, &req(vec![ib(m, b)])),
            Err(AnthropicProviderError::InvalidRequest { .. })
        ));
    }
}

#[test]
fn prepends_user_bridge_and_merges_commentary_with_tool_use_after_compaction() {
    let call_1 = call("call-1", "alpha");
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-compact-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable-instructions"),
            message(
                ModelMessageRole::System,
                "<merry_checkpoint>summary</merry_checkpoint>",
            ),
            message(ModelMessageRole::Assistant, "Checking the implementation."),
            ModelInputItem::ToolCall(call_1.clone()),
            ModelInputItem::ToolResult(result(&call_1, "found it")),
        ],
        vec![tool_spec()],
        GenerationConfig::default(),
        1,
    )
    .expect("valid request");

    let rendered = render_request(&request);

    assert_eq!(
        rendered["system"],
        json!([
            {
                "type": "text",
                "text": "stable-instructions",
                "cache_control": { "type": "ephemeral" }
            },
            {
                "type": "text",
                "text": "<merry_checkpoint>summary</merry_checkpoint>"
            }
        ])
    );
    assert_eq!(
        rendered["messages"],
        json!([
            {
                "role": "user",
                "content": [{"type": "text", "text": LEADING_USER_BRIDGE_TEXT}]
            },
            {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Checking the implementation."},
                    {"type": "tool_use", "id": "call-1", "name": "search", "input": {"query": "alpha"}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "call-1", "content": "found it", "is_error": false, "cache_control": {"type": "ephemeral"}}
                ]
            }
        ])
    );
}

#[test]
fn prepends_user_bridge_skips_reasoning_and_merges_consecutive_assistant_text() {
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-compact-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable-instructions"),
            message(
                ModelMessageRole::System,
                "<merry_checkpoint>summary</merry_checkpoint>",
            ),
            ModelInputItem::Reasoning(
                ModelReasoning::new("Internal thought before reply.").expect("valid reasoning"),
            ),
            message(ModelMessageRole::Assistant, "Step one complete."),
            message(ModelMessageRole::Assistant, "Step two complete."),
            message(ModelMessageRole::User, "Now run the test suite."),
        ],
        Vec::new(),
        GenerationConfig::default(),
        1,
    )
    .expect("valid request");

    let rendered = render_request(&request);

    assert_eq!(
        rendered["messages"],
        json!([
            {
                "role": "user",
                "content": [{"type": "text", "text": LEADING_USER_BRIDGE_TEXT}]
            },
            {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Step one complete."},
                    {"type": "text", "text": "Step two complete."}
                ]
            },
            {
                "role": "user",
                "content": [{"type": "text", "text": "Now run the test suite.", "cache_control": {"type": "ephemeral"}}]
            }
        ])
    );
}

#[test]
fn merges_tool_result_and_following_user_messages_preserving_tool_result_first() {
    let call_1 = call("call-1", "alpha");
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-append-compact-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable-instructions"),
            message(ModelMessageRole::User, "Fix the bug"),
            ModelInputItem::ToolCall(call_1.clone()),
            ModelInputItem::ToolResult(result(&call_1, "cargo test failed")),
            message(ModelMessageRole::User, "Summarize the conversation above."),
            message(ModelMessageRole::User, "Keep the failing test names."),
        ],
        vec![tool_spec()],
        GenerationConfig::default(),
        1,
    )
    .expect("valid request");

    let rendered = render_request(&request);

    assert_eq!(
        rendered["messages"],
        json!([
            {
                "role": "user",
                "content": [{"type": "text", "text": "Fix the bug"}]
            },
            {
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "call-1", "name": "search", "input": {"query": "alpha"}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "call-1", "content": "cargo test failed", "is_error": false},
                    {"type": "text", "text": "Summarize the conversation above."},
                    {"type": "text", "text": "Keep the failing test names.", "cache_control": {"type": "ephemeral"}}
                ]
            }
        ])
    );
}

#[test]
fn rejects_system_only_requests_without_inserting_synthetic_user_turn() {
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-system-only-test").expect("valid model"),
        vec![message(ModelMessageRole::System, "Only system")],
        Vec::new(),
        GenerationConfig::default(),
        1,
    )
    .expect("valid request");

    let error = render_anthropic_request(
        &AnthropicProviderConfig::new("key").expect("valid config"),
        &request,
    )
    .expect_err("system-only request should still be rejected");

    assert!(
        error
            .to_string()
            .contains("at least one user or assistant message"),
        "unexpected error: {error}"
    );
}

#[test]
fn splits_stable_and_dynamic_system_blocks_and_marks_last_tool_for_prompt_caching() {
    let second_tool = ToolSpec::new(
        ToolName::new("read_file").expect("valid name"),
        "Read text",
        ToolInputSchema::new(
            Schema::try_from(json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }))
            .expect("valid schema"),
        )
        .expect("valid schema"),
    )
    .expect("valid tool");
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-cache-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable-1"),
            message(ModelMessageRole::System, "stable-2"),
            message(ModelMessageRole::System, "dynamic-handoff"),
            message(ModelMessageRole::User, "Go"),
        ],
        vec![tool_spec(), second_tool],
        GenerationConfig::default(),
        2,
    )
    .expect("valid request");

    let rendered = render_request(&request);

    assert_eq!(
        rendered["system"],
        json!([
            {
                "type": "text",
                "text": "stable-1\n\nstable-2",
                "cache_control": { "type": "ephemeral" }
            },
            {
                "type": "text",
                "text": "dynamic-handoff"
            }
        ])
    );
    assert!(rendered["tools"][0].get("cache_control").is_none());
    assert_eq!(
        rendered["tools"][1]["cache_control"],
        json!({ "type": "ephemeral" })
    );
}

#[test]
fn explicit_turn_volatile_boundary_pins_history_breakpoint_before_volatile_blocks() {
    let request_turn_two = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-cache-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable-instructions"),
            message(
                ModelMessageRole::System,
                "<merry_checkpoint>frozen-summary</merry_checkpoint>",
            ),
            message(ModelMessageRole::User, "First request"),
            message(ModelMessageRole::Assistant, "First reply"),
            message(ModelMessageRole::User, "Second request"),
            message(ModelMessageRole::User, "<todo_list>\ntodo v1\n</todo_list>"),
        ],
        vec![tool_spec()],
        GenerationConfig::default(),
        1,
    )
    .expect("valid request")
    .with_segment_boundaries(2, 5)
    .expect("valid boundaries");

    let request_turn_three = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-cache-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable-instructions"),
            message(
                ModelMessageRole::System,
                "<merry_checkpoint>frozen-summary</merry_checkpoint>",
            ),
            message(ModelMessageRole::User, "First request"),
            message(ModelMessageRole::Assistant, "First reply"),
            message(ModelMessageRole::User, "Second request"),
            message(ModelMessageRole::Assistant, "Second reply"),
            message(ModelMessageRole::User, "Third request"),
            message(ModelMessageRole::User, "<todo_list>\ntodo v2\n</todo_list>"),
        ],
        vec![tool_spec()],
        GenerationConfig::default(),
        1,
    )
    .expect("valid request")
    .with_segment_boundaries(2, 7)
    .expect("valid boundaries");

    let rendered_two = render_request(&request_turn_two);
    let rendered_three = render_request(&request_turn_three);

    assert_eq!(rendered_two["system"], rendered_three["system"]);
    assert_eq!(
        rendered_two["messages"],
        json!([
            {
                "role": "user",
                "content": [{"type": "text", "text": "First request"}]
            },
            {
                "role": "assistant",
                "content": [{"type": "text", "text": "First reply"}]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "Second request",
                        "cache_control": { "type": "ephemeral" }
                    },
                    {
                        "type": "text",
                        "text": "<todo_list>\ntodo v1\n</todo_list>"
                    }
                ]
            }
        ])
    );
    assert_eq!(
        rendered_three["messages"][2]["content"][0]["text"], "Second request",
        "turn 3 reuses cached User_2 prefix before volatile todo v1"
    );
    assert_eq!(
        rendered_three["messages"][4]["content"][0]["cache_control"],
        json!({ "type": "ephemeral" }),
        "turn 3 pins breakpoint on Third request before todo v2"
    );
}

#[test]
fn history_breakpoint_gate_skips_one_shot_no_tool_requests_and_pins_turn1_volatile() {
    // One-shot no-tool request without volatile tail (e.g., session_topic) must not emit a breakpoint.
    let one_shot = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-cache-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable"),
            message(ModelMessageRole::User, "Generate a title"),
        ],
        Vec::new(),
        GenerationConfig::default(),
        1,
    )
    .expect("valid request");
    let rendered_one_shot = render_request(&one_shot);
    assert!(
        rendered_one_shot["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );

    // Payload compaction (all messages volatile, turn_volatile_start == leading_system_item_count):
    // must not emit a breakpoint on the one-shot payload.
    let payload_compact = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-cache-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable"),
            message(ModelMessageRole::User, "Summarize covered history"),
        ],
        vec![tool_spec()],
        GenerationConfig::default(),
        1,
    )
    .expect("valid request")
    .with_segment_boundaries(1, 1)
    .expect("valid boundaries");
    let rendered_payload = render_request(&payload_compact);
    assert!(
        rendered_payload["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );

    // Turn 1 with empty transcript + volatile block pins breakpoint on User_1 (before volatile).
    let turn1_volatile = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-cache-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable"),
            message(ModelMessageRole::User, "User_1"),
            message(ModelMessageRole::User, "<ctx>\nephemeral\n</ctx>"),
        ],
        Vec::new(),
        GenerationConfig::default(),
        1,
    )
    .expect("valid request")
    .with_segment_boundaries(1, 2)
    .expect("valid boundaries");
    let rendered_turn1 = render_request(&turn1_volatile);
    assert_eq!(
        rendered_turn1["messages"][0]["content"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );
    assert!(
        rendered_turn1["messages"][0]["content"][1]
            .get("cache_control")
            .is_none()
    );

    // Non-persisted loop_control_text placed in turn_volatile pins breakpoint before it.
    let loop_control = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-cache-test").expect("valid model"),
        vec![
            message(ModelMessageRole::System, "stable"),
            message(ModelMessageRole::User, "User_1"),
            message(ModelMessageRole::Assistant, "Draft"),
            message(
                ModelMessageRole::User,
                "<merry_loop_control>\nRefine\n</merry_loop_control>",
            ),
        ],
        vec![tool_spec()],
        GenerationConfig::default(),
        1,
    )
    .expect("valid request")
    .with_segment_boundaries(1, 3)
    .expect("valid boundaries");
    let rendered_loop = render_request(&loop_control);
    assert_eq!(
        rendered_loop["messages"][1]["content"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );
    assert!(
        rendered_loop["messages"][2]["content"][0]
            .get("cache_control")
            .is_none()
    );
}

#[test]
fn renders_anthropic_tool_choice_variants_without_invalid_fields() {
    let base_input = vec![
        message(ModelMessageRole::System, "stable"),
        message(ModelMessageRole::User, "hi"),
    ];

    let none_choice = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-test").expect("valid model"),
        base_input.clone(),
        vec![tool_spec()],
        GenerationConfig::new(Some(256), false)
            .expect("valid gen")
            .with_tool_choice(ToolChoice::None),
        1,
    )
    .expect("valid request");
    let rendered_none = render_request(&none_choice);
    assert_eq!(rendered_none["tool_choice"], json!({ "type": "none" }));

    let serial_auto = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-test").expect("valid model"),
        base_input.clone(),
        vec![tool_spec()],
        GenerationConfig::new(Some(256), false).expect("valid gen"),
        1,
    )
    .expect("valid request");
    let rendered_serial = render_request(&serial_auto);
    assert_eq!(
        rendered_serial["tool_choice"],
        json!({ "type": "auto", "disable_parallel_tool_use": true })
    );

    let parallel_auto = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-test").expect("valid model"),
        base_input,
        vec![tool_spec()],
        GenerationConfig::new(Some(256), true).expect("valid gen"),
        1,
    )
    .expect("valid request");
    assert!(render_request(&parallel_auto).get("tool_choice").is_none());
}

#[test]
fn renders_optional_anthropic_speed_from_provider_config() {
    let model = ModelName::new("claude-opus-4-6").unwrap();
    let msg = vec![message(ModelMessageRole::User, "Hello")];
    let req = ModelRequest::new_with_input_and_stable_prefix(
        model,
        msg,
        Vec::new(),
        GenerationConfig::default(),
        0,
    )
    .unwrap();
    let base = AnthropicProviderConfig::new("key").unwrap();
    assert!(
        render_anthropic_request(&base, &req)
            .unwrap()
            .get("speed")
            .is_none()
    );
    for (sp, exp) in [
        (AnthropicSpeed::Fast, "fast"),
        (AnthropicSpeed::Standard, "standard"),
    ] {
        let cfg = base.clone().with_speed(Some(sp));
        assert_eq!(
            render_anthropic_request(&cfg, &req).unwrap()["speed"],
            json!(exp)
        );
    }
}

fn render_request(request: &ModelRequest) -> Value {
    let rendered = render_anthropic_request(
        &AnthropicProviderConfig::new("key").expect("valid config"),
        request,
    )
    .expect("request should render");
    assert_valid_anthropic_role_sequence(&rendered);
    rendered
}

fn assert_valid_anthropic_role_sequence(rendered: &Value) {
    let messages = rendered["messages"]
        .as_array()
        .expect("rendered Anthropic request must contain a messages array");
    assert!(!messages.is_empty(), "messages must not be empty");
    assert_eq!(
        messages[0]["role"], "user",
        "Anthropic requires messages[0] to have role \"user\""
    );
    for pair in messages.windows(2) {
        let previous = pair[0]["role"].as_str().expect("role string");
        let next = pair[1]["role"].as_str().expect("role string");
        assert!(
            matches!(previous, "user" | "assistant") && matches!(next, "user" | "assistant"),
            "unexpected Anthropic role pair: {previous} -> {next}"
        );
        assert_ne!(
            previous, next,
            "Anthropic messages must alternate roles, got consecutive {previous:?}"
        );
    }
}

fn message(role: ModelMessageRole, text: &str) -> ModelInputItem {
    ModelInputItem::Message(
        ModelMessage::new(role, ModelContent::text(text).expect("valid content"))
            .expect("valid message"),
    )
}

fn tool_spec() -> ToolSpec {
    ToolSpec::new(
        ToolName::new("search").expect("valid name"),
        "Search notes",
        ToolInputSchema::new(
            Schema::try_from(json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }))
            .expect("valid schema"),
        )
        .expect("valid schema"),
    )
    .expect("valid tool")
}

fn call(id: &str, query: &str) -> ModelToolCall {
    ModelToolCall::new(
        ModelToolCallId::new(id).expect("valid id"),
        ToolName::new("search").expect("valid name"),
        ToolArguments::try_from(json!({"query": query})).expect("valid arguments"),
    )
}

fn result(call: &ModelToolCall, text: &str) -> ModelToolResult {
    ModelToolResult::succeeded(
        call.id().clone(),
        ModelToolResultContent::text(text).expect("valid result"),
    )
}

#[test]
fn rejects_json_object_response_format_fail_closed_and_defaults_capabilities_conservatively() {
    let config = AnthropicProviderConfig::new("sk-ant-test").expect("valid config");
    assert!(!config.capabilities().supports_structured_output());
    assert!(!config.capabilities().supports_json_object());

    let request = ModelRequest::new_with_input_and_stable_prefix_and_response_format(
        ModelName::new("claude-sonnet-4-6").expect("valid model"),
        vec![message(ModelMessageRole::User, "Return JSON.")],
        Vec::new(),
        GenerationConfig::default(),
        0,
        Some(merry_llm::ModelResponseFormat::JsonObject),
    )
    .expect("valid request");
    let err = render_anthropic_request(&config, &request)
        .expect_err("Anthropic must reject JsonObject fail-closed");
    assert!(err.to_string().contains("json_object"));
}

fn request_with_tools(input: Vec<ModelInputItem>, stable_prefix: usize) -> ModelRequest {
    ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("claude-sonnet-4-6").unwrap(),
        input,
        vec![tool_spec()],
        GenerationConfig::default(),
        stable_prefix,
    )
    .unwrap()
}

#[test]
fn anthropic_streams_and_replays_signed_and_redacted_thinking_without_cache_control_on_thinking() {
    use ReasoningReplayBlock as R;
    let mut parser = AnthropicStreamParser::new();
    let lines = [
        r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":0}}}"#,
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Plan: "}}"#,
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"search notes"}}"#,
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_"}}"#,
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"abc"}}"#,
        r#"data: {"type":"content_block_stop","index":0}"#,
        r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"opaque_blob"}}"#,
        r#"data: {"type":"content_block_stop","index":1}"#,
        r#"data: {"type":"content_block_start","index":2,"content_block":{"type":"thinking","thinking":"unsigned"}}"#,
        r#"data: {"type":"content_block_stop","index":2}"#,
        r#"data: {"type":"content_block_start","index":3,"content_block":{"type":"text","text":"Checking."}}"#,
        r#"data: {"type":"content_block_stop","index":3}"#,
        r#"data: {"type":"content_block_start","index":4,"content_block":{"type":"tool_use","id":"call-1","name":"search","input":{}}}"#,
        r#"data: {"type":"content_block_delta","index":4,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"notes\"}"}}"#,
        r#"data: {"type":"content_block_stop","index":4}"#,
        r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}"#,
        r#"data: {"type":"message_stop"}"#,
    ];
    let events: Vec<_> = lines
        .iter()
        .flat_map(|l| parser.parse_sse_line(l).unwrap())
        .collect();
    parser.finish().unwrap();
    let deltas: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ModelEvent::ReasoningTextDelta { delta } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["Plan: ", "search notes", "unsigned"]);
    let resp = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Completed { response } => Some(response),
            _ => None,
        })
        .unwrap();
    assert_eq!(resp.reasoning(), Some("Plan: search notesunsigned"));
    let expected = [
        R::SignedThinking {
            text: "Plan: search notes".into(),
            signature: "sig_abc".into(),
        },
        R::RedactedThinking {
            data: "opaque_blob".into(),
        },
    ];
    assert_eq!(resp.reasoning_replay(), expected);

    let c1 = call("call-1", "notes");
    let reasoning =
        ModelReasoning::with_replay_blocks(resp.reasoning().unwrap(), expected.to_vec()).unwrap();
    let rendered = render_request(&request_with_tools(
        vec![
            message(ModelMessageRole::System, "stable"),
            message(ModelMessageRole::User, "Find notes"),
            ModelInputItem::Reasoning(reasoning.clone()),
            message(ModelMessageRole::Assistant, "Checking."),
            ModelInputItem::ToolCall(c1.clone()),
            ModelInputItem::ToolResult(result(&c1, "found")),
        ],
        1,
    ));
    assert!(rendered.get("thinking").is_none());
    assert_eq!(
        rendered["messages"][1]["content"],
        json!([
            {"type": "thinking", "thinking": "Plan: search notes", "signature": "sig_abc"},
            {"type": "redacted_thinking", "data": "opaque_blob"},
            {"type": "text", "text": "Checking."},
            {"type": "tool_use", "id": "call-1", "name": "search", "input": {"query": "notes"}}
        ])
    );

    let boundary = render_request(
        &request_with_tools(
            vec![
                message(ModelMessageRole::User, "Find notes"),
                ModelInputItem::Reasoning(reasoning),
                message(ModelMessageRole::User, "<volatile/>"),
            ],
            0,
        )
        .with_segment_boundaries(0, 2)
        .unwrap(),
    );
    assert_eq!(
        boundary["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    for b in boundary["messages"][1]["content"].as_array().unwrap() {
        assert!(b.get("cache_control").is_none());
    }
    let mut blocks = [
        B::Thinking {
            thinking: "t",
            signature: "s",
        },
        B::RedactedThinking { data: "d" },
    ];
    for b in &mut blocks {
        b.set_cache_control(AnthropicCacheControl::ephemeral());
        assert!(
            serde_json::to_value(b)
                .unwrap()
                .get("cache_control")
                .is_none()
        );
    }
}

#[test]
fn cross_provider_replay_ignores_foreign_reasoning_blocks() {
    use ReasoningReplayBlock as R;
    let enc = |id: Option<&str>, content: &str| R::EncryptedReasoning {
        id: id.map(str::to_owned),
        summary: vec![],
        encrypted_content: content.into(),
    };
    let sig = |id, s: &str| R::ToolCallSignature {
        call_id: ModelToolCallId::new(id).unwrap(),
        signature: s.into(),
    };
    let foreign_only =
        ModelReasoning::with_replay_blocks("oai", vec![enc(Some("rs_1"), "e1"), sig("c1", "g1")])
            .unwrap();
    let mixed = ModelReasoning::with_replay_blocks(
        "",
        vec![
            enc(None, "e2"),
            R::SignedThinking {
                text: String::new(),
                signature: "sig_only".into(),
            },
            sig("call-2", "g2"),
            R::RedactedThinking {
                data: "red_2".into(),
            },
        ],
    )
    .unwrap();
    let c2 = call("call-2", "q");
    let rendered = render_request(&request_with_tools(
        vec![
            message(ModelMessageRole::User, "Turn 1"),
            ModelInputItem::Reasoning(foreign_only),
            message(ModelMessageRole::Assistant, "Reply 1"),
            message(ModelMessageRole::User, "Turn 2"),
            message(ModelMessageRole::Assistant, "Preface"),
            ModelInputItem::Reasoning(mixed),
            ModelInputItem::ToolCall(c2.clone()),
            ModelInputItem::ToolResult(result(&c2, "ok")),
        ],
        0,
    ));
    assert_eq!(
        rendered["messages"][1]["content"],
        json!([{"type": "text", "text": "Reply 1"}])
    );
    assert_eq!(
        rendered["messages"][3]["content"],
        json!([
            {"type": "thinking", "thinking": "", "signature": "sig_only"},
            {"type": "redacted_thinking", "data": "red_2"},
            {"type": "text", "text": "Preface"},
            {"type": "tool_use", "id": "call-2", "name": "search", "input": {"query": "q"}}
        ])
    );
}
