use super::render_tool_continuation;
use merry_core::{ErrorInfo, MimeType, ToolCallResultStatus, ToolName};
use merry_llm::{
    GenerationConfig, ModelContent, ModelInputItem, ModelMedia, ModelMessage, ModelMessageRole,
    ModelName, ModelRequest, ModelToolCall, ModelToolCallId, ModelToolContinuation,
    ModelToolResult, ModelToolResultContent, ToolArguments,
};
use serde_json::json;
use std::sync::Arc;

fn continuation_with_result_content(content: ModelToolResultContent) -> ModelToolContinuation {
    let call = ModelToolCall::new(
        ModelToolCallId::new("call_abc123").expect("valid call id"),
        ToolName::new("lookup_weather").expect("valid tool name"),
        ToolArguments::try_from(json!({
            "city": "Shanghai",
            "units": "metric"
        }))
        .expect("valid arguments"),
    );
    let result = ModelToolResult::new(
        call.id().clone(),
        ToolCallResultStatus::Succeeded,
        content,
        None,
    )
    .expect("valid result");

    ModelToolContinuation::new(call, result).expect("valid continuation")
}

fn failed_continuation() -> ModelToolContinuation {
    let call = ModelToolCall::new(
        ModelToolCallId::new("call_failed").expect("valid call id"),
        ToolName::new("lookup_weather").expect("valid tool name"),
        ToolArguments::try_from(json!({
            "city": "Shanghai"
        }))
        .expect("valid arguments"),
    );
    let result = ModelToolResult::new(
        call.id().clone(),
        ToolCallResultStatus::Failed,
        ModelToolResultContent::json(r#"{"stderr":"permission denied"}"#)
            .expect("valid JSON result content"),
        Some(ErrorInfo::new("tool_failed", "Tool exited with status 2").expect("valid diagnostic")),
    )
    .expect("valid failed result");

    ModelToolContinuation::new(call, result).expect("valid continuation")
}

#[test]
fn renders_tool_continuation_arguments_as_json_string_and_text_result() {
    let continuation = continuation_with_result_content(
        ModelToolResultContent::text("22 C and clear").expect("valid text result content"),
    );
    let continuation = render_tool_continuation(&continuation).expect("continuation should render");

    assert_eq!(continuation.id, "call_abc123");
    assert_eq!(continuation.name, "lookup_weather");
    assert_eq!(
        continuation.arguments,
        r#"{"city":"Shanghai","units":"metric"}"#
    );
    assert_eq!(continuation.result_content, "22 C and clear");
}

#[test]
fn renders_tool_continuation_json_result_as_content_string() {
    let continuation = continuation_with_result_content(
        ModelToolResultContent::json(r#"{"ok":true,"temperature_c":22}"#)
            .expect("valid JSON result content"),
    );
    let continuation = render_tool_continuation(&continuation).expect("continuation should render");

    assert_eq!(
        continuation.arguments,
        r#"{"city":"Shanghai","units":"metric"}"#
    );
    assert_eq!(
        continuation.result_content,
        r#"{"ok":true,"temperature_c":22}"#
    );
}

#[test]
fn appends_tool_continuations_as_responses_input_items_in_order() {
    let continuation = continuation_with_result_content(
        ModelToolResultContent::json(r#"{"temperature_c":22}"#).expect("valid JSON result content"),
    );
    let request = merry_llm::ModelRequest::new_with_input_and_stable_prefix(
        merry_llm::ModelName::new("debug-model").expect("valid model name"),
        vec![
            merry_llm::ModelInputItem::Message(
                merry_llm::ModelMessage::new(
                    merry_llm::ModelMessageRole::User,
                    merry_llm::ModelContent::text("Weather in Shanghai?").expect("valid content"),
                )
                .expect("valid message"),
            ),
            merry_llm::ModelInputItem::ToolCall(continuation.call().clone()),
            merry_llm::ModelInputItem::ToolResult(continuation.result().clone()),
        ],
        Vec::new(),
        merry_llm::GenerationConfig::default(),
        0,
    )
    .expect("valid request");

    let rendered = super::render_responses_request(&request).expect("request should render");

    assert_eq!(
        rendered["input"],
        json!([
            {
                "role": "user",
                "content": [
                    {
                        "type": "input_text",
                        "text": "Weather in Shanghai?"
                    }
                ]
            },
            {
                "type": "function_call",
                "call_id": "call_abc123",
                "name": "lookup_weather",
                "arguments": "{\"city\":\"Shanghai\",\"units\":\"metric\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_abc123",
                "output": "{\"temperature_c\":22}"
            }
        ])
    );
}

#[test]
fn renders_ordered_input_items_without_moving_tool_items_to_tail() {
    let call = ModelToolCall::new(
        ModelToolCallId::new("call_ordered").expect("valid call id"),
        ToolName::new("lookup_weather").expect("valid tool name"),
        ToolArguments::try_from(json!({ "city": "Shanghai" })).expect("valid arguments"),
    );
    let result = ModelToolResult::new(
        call.id().clone(),
        ToolCallResultStatus::Succeeded,
        ModelToolResultContent::text("22 C").expect("valid result content"),
        None,
    )
    .expect("valid result");
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("debug-model").expect("valid model name"),
        vec![
            ModelInputItem::Message(
                ModelMessage::new(
                    ModelMessageRole::User,
                    ModelContent::text("Weather in Shanghai?").expect("valid content"),
                )
                .expect("valid message"),
            ),
            ModelInputItem::ToolCall(call),
            ModelInputItem::ToolResult(result),
            ModelInputItem::Message(
                ModelMessage::new(
                    ModelMessageRole::User,
                    ModelContent::text("Now summarize.").expect("valid content"),
                )
                .expect("valid message"),
            ),
        ],
        Vec::new(),
        GenerationConfig::default(),
        0,
    )
    .expect("valid request");

    let rendered = super::render_responses_request(&request).expect("request renders");

    assert_eq!(
        rendered["input"],
        json!([
            {
                "role": "user",
                "content": [
                    {
                        "type": "input_text",
                        "text": "Weather in Shanghai?"
                    }
                ]
            },
            {
                "type": "function_call",
                "call_id": "call_ordered",
                "name": "lookup_weather",
                "arguments": "{\"city\":\"Shanghai\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_ordered",
                "output": "22 C"
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "input_text",
                        "text": "Now summarize."
                    }
                ]
            }
        ])
    );
}

#[test]
fn failed_tool_result_uses_exact_content_without_special_wire_field() {
    let continuation = failed_continuation();
    let continuation = render_tool_continuation(&continuation).expect("continuation should render");

    assert_eq!(continuation.id, "call_failed");
    assert_eq!(
        continuation.result_content,
        r#"{"stderr":"permission denied"}"#
    );
}

#[test]
fn renders_user_png_as_ordered_responses_input_image_content() {
    let img = ModelMedia::png(
        "[Image #1]",
        Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 42]),
        1,
        1,
    )
    .expect("valid image");
    let content = ModelContent::user_with_media("inspect [Image #1]", vec![img.clone()])
        .expect("valid image content");
    let assistant_parts = vec![
        super::ModelContentPart::Media { media: img },
        super::ModelContentPart::Text {
            text: "Drawn.".into(),
        },
    ];
    let assistant = ModelMessage::new(
        ModelMessageRole::Assistant,
        ModelContent::from_parts(assistant_parts).expect("valid assistant media"),
    )
    .expect("valid assistant message");
    let request = ModelRequest::new(
        ModelName::new("gpt-image-test").expect("valid model"),
        vec![
            ModelMessage::new(ModelMessageRole::User, content).expect("valid user message"),
            assistant,
        ],
        Vec::new(),
        GenerationConfig::default(),
    )
    .expect("valid request");

    let rendered = super::render_responses_request(&request).expect("request should render");

    assert_eq!(
        rendered["input"][0]["content"],
        json!([
            {"type": "input_text", "text": "<image name=[Image #1]>"},
            {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgoq"},
            {"type": "input_text", "text": "</image>"},
            {"type": "input_text", "text": "inspect [Image #1]"}
        ])
    );
    assert_eq!(rendered["input"][1]["role"], "assistant");
    assert_eq!(
        rendered["input"][1]["content"],
        json!([{"type": "output_text", "text": "[Assistant media: [Image #1] (image/png, 9 bytes)]\nDrawn.", "annotations": []}])
    );
}

#[test]
fn renders_tool_result_media_as_native_function_call_output_array() {
    let call_1 = ModelToolCall::new(
        ModelToolCallId::new("call_1").expect("valid id"),
        ToolName::new("browser_tab").expect("valid name"),
        ToolArguments::try_from(json!({"action": "snapshot"})).expect("valid args"),
    );
    let call_2 = ModelToolCall::new(
        ModelToolCallId::new("call_2").expect("valid id"),
        ToolName::new("browser_tab").expect("valid name"),
        ToolArguments::try_from(json!({"action": "console"})).expect("valid args"),
    );
    let screenshot = ModelMedia::png(
        "browser-snapshot.png",
        Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 42]),
        1,
        1,
    )
    .expect("valid image");
    let result_1 = ModelToolResult::succeeded(
        call_1.id().clone(),
        ModelToolResultContent::text("snapshot captured").expect("valid content"),
    )
    .with_media(vec![screenshot]);
    let result_2 = ModelToolResult::succeeded(
        call_2.id().clone(),
        ModelToolResultContent::text("no console errors").expect("valid content"),
    );
    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("gpt-image-test").expect("valid model"),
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

    let rendered = super::render_responses_request(&request).expect("request should render");
    assert_eq!(rendered["input"].as_array().unwrap().len(), 4);
    assert_eq!(
        rendered["input"][2]["output"],
        json!([
            {"type": "input_text", "text": "snapshot captured"},
            {"type": "input_text", "text": "<image name=browser-snapshot.png>"},
            {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgoq"},
            {"type": "input_text", "text": "</image>"}
        ])
    );
    assert_eq!(rendered["input"][3]["output"], json!("no console errors"));
}

#[test]
fn renders_multimodal_images_and_files_and_rejects_audio_video() {
    let mt = |s| MimeType::new(s).unwrap();
    let sha = "a".repeat(64);
    let ib = |m, b: &[u8]| ModelMedia::inline_bytes(mt(m), "b", b).unwrap();
    let ru = |m, u: &str| ModelMedia::remote_url(mt(m), "u", u.into()).unwrap();
    let pf = |m, id: &str| {
        ModelMedia::provider_file(mt(m), "f", sha.clone(), 4, id.into(), None, "o:1".into())
            .unwrap()
    };
    let req = |m| {
        let msg = ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::user_with_media("x", m).unwrap(),
        )
        .unwrap();
        ModelRequest::new(
            ModelName::new("gpt-5").unwrap(),
            vec![msg],
            vec![],
            GenerationConfig::default(),
        )
        .unwrap()
    };
    let media = vec![
        ib("image/jpeg", &[0xff, 0xd8, 0xff, 0xe0]),
        ru("image/webp", "https://example.com/a.webp"),
        pf("image/gif", "file-img"),
        pf("application/pdf", "file-pdf"),
        ru("application/pdf", "https://example.com/a.pdf"),
        ib("application/pdf", b"%PDF-1.7"),
    ];
    let parts =
        super::render_responses_request(&req(media)).unwrap()["input"][0]["content"].clone();
    for (i, exp) in [
        json!({"type": "input_image", "image_url": "data:image/jpeg;base64,/9j/4A=="}),
        json!({"type": "input_image", "image_url": "https://example.com/a.webp"}),
        json!({"type": "input_image", "file_id": "file-img"}),
        json!({"type": "input_file", "file_id": "file-pdf"}),
        json!({"type": "input_file", "file_url": "https://example.com/a.pdf"}),
        json!({"type": "input_file", "filename": "attachment.pdf", "file_data": "data:application/pdf;base64,JVBERi0xLjc="}),
    ].into_iter().enumerate() {
        assert_eq!(parts[i * 3 + 1], exp);
    }
    for (m, b) in [
        ("audio/mpeg", b"ID3x".as_slice()),
        ("video/mp4", b"\0\0\0\x18ftyp".as_slice()),
    ] {
        assert!(matches!(
            super::render_responses_request(&req(vec![ib(m, b)])),
            Err(crate::OpenAiProviderError::InvalidRequest { .. })
        ));
    }
}

#[test]
fn chatgpt_plan_turn1_instructions_excludes_turn_volatile_and_renders_tool_choice_none() {
    let model = ModelName::new("gpt-5.4").expect("valid model");
    let sys = ModelInputItem::Message(
        ModelMessage::new(
            ModelMessageRole::System,
            ModelContent::text("Base instructions.").expect("valid"),
        )
        .expect("valid"),
    );
    let user = ModelInputItem::Message(
        ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::text("Check status.").expect("valid"),
        )
        .expect("valid"),
    );
    let volatile = ModelInputItem::Message(
        ModelMessage::new(
            ModelMessageRole::User,
            ModelContent::text("<ui_state>\nactive_tab=main.rs\n</ui_state>").expect("valid"),
        )
        .expect("valid"),
    );
    let tool = merry_core::ToolSpec::new(
        ToolName::new("read_file").expect("valid"),
        "Read a file",
        merry_core::ToolInputSchema::new(
            schemars::Schema::try_from(json!({"type":"object","properties":{}})).expect("schema"),
        )
        .expect("valid schema"),
    )
    .expect("valid tool");

    let step1 = ModelRequest::new_with_input_and_stable_prefix(
        model.clone(),
        vec![sys.clone(), user.clone(), volatile],
        vec![tool.clone()],
        GenerationConfig::default(),
        1,
    )
    .expect("valid step1")
    .with_segment_boundaries(1, 2)
    .expect("valid boundaries");
    let step2 = ModelRequest::new_with_input_and_stable_prefix(
        model,
        vec![sys, user],
        vec![tool],
        GenerationConfig::default().with_tool_choice(merry_llm::ToolChoice::None),
        1,
    )
    .expect("valid step2")
    .with_segment_boundaries(1, 2)
    .expect("valid boundaries");

    let rendered1 = super::render_responses_request_with_options(
        &step1,
        None,
        None,
        super::ResponsesWireMode::ChatGptPlan,
    )
    .expect("step1");
    let rendered2 = super::render_responses_request_with_options(
        &step2,
        None,
        None,
        super::ResponsesWireMode::ChatGptPlan,
    )
    .expect("step2");

    assert_eq!(rendered1["instructions"], json!("Base instructions."));
    assert_eq!(rendered1["instructions"], rendered2["instructions"]);
    assert_eq!(rendered1["tool_choice"], json!("auto"));
    assert_eq!(rendered2["tool_choice"], json!("none"));
    assert_eq!(rendered1["input"].as_array().expect("input").len(), 2);
    assert_eq!(
        rendered1["input"][1]["content"][0]["text"],
        json!("<ui_state>\nactive_tab=main.rs\n</ui_state>")
    );
}

#[test]
fn renders_json_object_response_format_and_non_strict_tool_flag() {
    let tool = merry_core::ToolSpec::new(
        ToolName::new("merry_final_output").expect("valid"),
        "Submit output",
        merry_core::ToolInputSchema::new(
            schemars::Schema::try_from(json!({"type":"object","properties":{}})).expect("schema"),
        )
        .expect("valid schema"),
    )
    .expect("valid tool")
    .with_strict(false);
    let request = ModelRequest::new_with_input_and_stable_prefix_and_response_format(
        ModelName::new("gpt-5").expect("valid model"),
        vec![ModelInputItem::Message(
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("Return JSON.").expect("valid"),
            )
            .expect("valid"),
        )],
        vec![tool],
        GenerationConfig::default(),
        0,
        Some(merry_llm::ModelResponseFormat::JsonObject),
    )
    .expect("valid request");
    let rendered = super::render_responses_request(&request).expect("renders");
    assert_eq!(rendered["text"]["format"], json!({ "type": "json_object" }));
    assert_eq!(rendered["tools"][0]["strict"], json!(false));
}

fn text_item(role: ModelMessageRole, text: &str) -> ModelInputItem {
    ModelInputItem::Message(
        ModelMessage::new(role, ModelContent::text(text).expect("valid")).expect("valid"),
    )
}

#[test]
fn openai_responses_requests_and_replays_encrypted_reasoning_with_store_false() {
    use merry_llm::{
        ModelEvent, ModelReasoning, ReasoningEffort, ReasoningInputReplay, ReasoningReplayBlock,
    };

    assert_eq!(
        crate::OpenAiProviderConfig::new("sk-test")
            .unwrap()
            .capabilities()
            .reasoning_input_replay(),
        ReasoningInputReplay::ReplayBlocksOnly
    );

    let turn1 = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("gpt-5.1").unwrap(),
        vec![text_item(ModelMessageRole::User, "Check Shanghai weather.")],
        Vec::new(),
        GenerationConfig::default()
            .with_reasoning_effort(Some(ReasoningEffort::new("high").unwrap())),
        0,
    )
    .unwrap();
    let rendered1 = super::render_responses_request(&turn1).unwrap();
    assert_eq!(rendered1["store"], json!(false));
    assert_eq!(rendered1["reasoning"], json!({ "effort": "high" }));
    assert_eq!(rendered1["include"], json!(["reasoning.encrypted_content"]));

    let sse = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[]}}\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Check weather first.\"},{\"type\":\"future_kind\",\"text\":\"ignored\"}],\"encrypted_content\":\"enc_blob_1\"}}\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"reasoning\",\"id\":\"\",\"summary\":null,\"encrypted_content\":\"   \"}}\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_abc123\",\"name\":\"lookup_weather\",\"arguments\":\"{\\\"city\\\":\\\"Shanghai\\\"}\"}}\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n",
        "data: [DONE]\n",
    );
    let events = crate::parse::parse_responses_stream_events(sse).unwrap();
    let ModelEvent::Completed { response } = events.last().unwrap() else {
        panic!("expected Completed event");
    };
    assert_eq!(response.reasoning(), Some("Check weather first."));
    assert_eq!(
        response.reasoning_replay(),
        &[ReasoningReplayBlock::EncryptedReasoning {
            id: Some("rs_1".into()),
            summary: vec!["Check weather first.".into()],
            encrypted_content: "enc_blob_1".into(),
        }]
    );

    // Streamed summary deltas must not be duplicated by output_item.done summary.
    let streamed_sse = concat!(
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"Plan A.\"}\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_s\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Plan A.\"}],\"encrypted_content\":\"enc_s\"}}\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Ok\"}\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n",
        "data: [DONE]\n",
    );
    let streamed = crate::parse::parse_responses_stream_events(streamed_sse).unwrap();
    let ModelEvent::Completed { response: streamed } = streamed.last().unwrap() else {
        panic!("expected Completed");
    };
    assert_eq!(streamed.reasoning(), Some("Plan A."));
    assert_eq!(streamed.reasoning_replay().len(), 1);

    let cont = continuation_with_result_content(ModelToolResultContent::text("22 C").unwrap());
    let turn2 = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("gpt-5.1").unwrap(),
        vec![
            text_item(ModelMessageRole::User, "Check Shanghai weather."),
            ModelInputItem::Reasoning(
                ModelReasoning::with_replay_blocks("", response.reasoning_replay().to_vec())
                    .unwrap(),
            ),
            ModelInputItem::ToolCall(cont.call().clone()),
            ModelInputItem::ToolResult(cont.result().clone()),
            ModelInputItem::Reasoning(
                ModelReasoning::with_replay_blocks(
                    "",
                    vec![ReasoningReplayBlock::EncryptedReasoning {
                        id: None,
                        summary: Vec::new(),
                        encrypted_content: "enc_blob_2".into(),
                    }],
                )
                .unwrap(),
            ),
            text_item(ModelMessageRole::Assistant, "It is 22 C."),
        ],
        Vec::new(),
        GenerationConfig::default(),
        0,
    )
    .unwrap();
    let rendered2 = super::render_responses_request(&turn2).unwrap();
    assert_eq!(rendered2["store"], json!(false));
    assert!(rendered2.get("include").is_none());
    assert_eq!(
        rendered2["input"][1],
        json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [{ "type": "summary_text", "text": "Check weather first." }],
            "encrypted_content": "enc_blob_1"
        })
    );
    assert_eq!(rendered2["input"][2]["type"], json!("function_call"));
    assert_eq!(
        rendered2["input"][4],
        json!({ "type": "reasoning", "summary": [], "encrypted_content": "enc_blob_2" })
    );
    assert_eq!(rendered2["input"][5]["role"], json!("assistant"));
}

#[test]
fn cross_provider_replay_ignores_foreign_reasoning_blocks() {
    use merry_llm::{ModelReasoning, ReasoningReplayBlock};

    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("gpt-5.1").unwrap(),
        vec![
            text_item(ModelMessageRole::User, "Continue from Claude/Gemini."),
            ModelInputItem::Reasoning(
                ModelReasoning::with_replay_blocks(
                    "prior reasoning",
                    vec![
                        ReasoningReplayBlock::SignedThinking {
                            text: "claude thought".into(),
                            signature: "sig_anthropic".into(),
                        },
                        ReasoningReplayBlock::RedactedThinking {
                            data: "redacted_payload".into(),
                        },
                        ReasoningReplayBlock::ToolCallSignature {
                            call_id: ModelToolCallId::new("call_gem").unwrap(),
                            signature: "sig_gemini".into(),
                        },
                    ],
                )
                .unwrap(),
            ),
            ModelInputItem::Reasoning(ModelReasoning::new("plain reasoning").unwrap()),
            text_item(ModelMessageRole::Assistant, "Done."),
        ],
        Vec::new(),
        GenerationConfig::default(),
        0,
    )
    .unwrap();

    let rendered = super::render_responses_request(&request).unwrap();
    let items = rendered["input"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["role"], json!("user"));
    assert_eq!(items[1]["role"], json!("assistant"));
}
