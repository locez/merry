//! Request rendering from Merry-owned model types.

use crate::{
    OpenAiProviderError, OpenAiServiceTier,
    image::{data_url, is_openai_image_mime, media_filename, serialize_json_body},
    wire::{
        ResponsesFunctionCallOutput, ResponsesInputContent as C, ResponsesInputFile as F,
        ResponsesInputImage as I, ResponsesInputItem, ResponsesReasoning, ResponsesRequest,
        ResponsesText, ResponsesTextFormat, ResponsesTool,
    },
};
use merry_core::MediaKind;
use merry_llm::{
    ModelContentPart, ModelInputItem, ModelMedia, ModelMediaSource as S, ModelMessageRole,
    ModelRequest, ModelResponseFormat, ModelStructuredOutputFormat, ModelToolCall, ModelToolResult,
    ProviderExtraBody, provider_support::render_assistant_media_fallback_text,
};
use serde_json::{Map, Value};
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponsesWireMode {
    Standard,
    ChatGptPlan,
}

#[cfg(test)]
pub(crate) fn render_responses_request(r: &ModelRequest) -> Result<Value, OpenAiProviderError> {
    render_responses_request_with_options(r, None, None, ResponsesWireMode::Standard)
}

#[cfg(test)]
pub(crate) fn render_responses_request_with_options(
    r: &ModelRequest,
    k: Option<&str>,
    t: Option<OpenAiServiceTier>,
    m: ResponsesWireMode,
) -> Result<Value, OpenAiProviderError> {
    let b = render_responses_request_bytes(r, k, t, m, &ProviderExtraBody::default())?;
    serde_json::from_slice(&b).map_err(|e| OpenAiProviderError::invalid_request(e.to_string()))
}

pub(crate) fn render_responses_request_bytes(
    request: &ModelRequest,
    prompt_cache_key: Option<&str>,
    service_tier: Option<OpenAiServiceTier>,
    wire_mode: ResponsesWireMode,
    extra_body: &ProviderExtraBody,
) -> Result<Vec<u8>, OpenAiProviderError> {
    let (instructions, remaining_input) = match wire_mode {
        ResponsesWireMode::Standard => (None, request.input()),
        ResponsesWireMode::ChatGptPlan => extract_leading_system_instructions(request),
    };
    let input = render_input_items(remaining_input, wire_mode)?;

    let tools = request
        .tools()
        .iter()
        .map(|tool| {
            Ok(ResponsesTool {
                kind: "function",
                name: tool.name().as_str(),
                description: tool.description(),
                parameters: schema_as_value(tool)?,
                strict: (!tool.strict()).then_some(false),
            })
        })
        .collect::<Result<Vec<_>, OpenAiProviderError>>()?;

    let max_output_tokens = match wire_mode {
        ResponsesWireMode::Standard => request.generation().max_output_tokens(),
        ResponsesWireMode::ChatGptPlan => None,
    };
    let service_tier = service_tier.map(OpenAiServiceTier::as_str);

    let wire = ResponsesRequest {
        model: request.model().as_str(),
        instructions,
        input,
        stream: true,
        store: false,
        parallel_tool_calls: request.generation().allow_parallel_tool_calls(),
        prompt_cache_key,
        max_output_tokens,
        reasoning: request
            .generation()
            .reasoning_effort()
            .map(|effort| ResponsesReasoning {
                effort: effort.as_str(),
            }),
        service_tier,
        text: render_response_format(request.response_format())?,
        tool_choice: (!tools.is_empty()).then_some(request.generation().tool_choice().as_str()),
        tools,
    };

    serialize_json_body(&wire, extra_body, "Responses request")
}

fn extract_leading_system_instructions(
    request: &ModelRequest,
) -> (Option<String>, &[ModelInputItem]) {
    let input = request.input();
    let leading_limit = request.leading_system_item_count();
    let mut leading_texts = Vec::new();
    let mut leading_count = 0;
    for item in &input[..leading_limit] {
        match item {
            ModelInputItem::Message(message) if !message.content().has_media() => {
                let text = message.content().as_text();
                if !text.is_empty() {
                    leading_texts.push(text);
                }
                leading_count += 1;
            }
            _ => break,
        }
    }

    let instructions = (!leading_texts.is_empty()).then(|| leading_texts.join("\n\n"));
    (instructions, &input[leading_count..])
}

fn render_role(role: ModelMessageRole, wire_mode: ResponsesWireMode) -> &'static str {
    match (role, wire_mode) {
        (ModelMessageRole::System, ResponsesWireMode::Standard) => "system",
        (ModelMessageRole::System, ResponsesWireMode::ChatGptPlan) => "developer",
        (ModelMessageRole::User, _) => "user",
        (ModelMessageRole::Assistant, _) => "assistant",
    }
}

fn schema_as_value(tool: &merry_core::ToolSpec) -> Result<&Value, OpenAiProviderError> {
    let schema = tool.input_schema().as_schema();
    if schema.as_object().is_none() {
        return Err(OpenAiProviderError::invalid_request(format!(
            "tool {} input schema must be a JSON object",
            tool.name()
        )));
    }

    Ok(schema.as_value())
}

fn render_response_format<'a>(
    format: Option<&'a ModelResponseFormat>,
) -> Result<Option<ResponsesText<'a>>, OpenAiProviderError> {
    match format {
        None => Ok(None),
        Some(ModelResponseFormat::StructuredOutput(format)) => {
            Ok(Some(render_structured_output_format(format)?))
        }
        Some(ModelResponseFormat::JsonObject) => Ok(Some(ResponsesText {
            format: ResponsesTextFormat::JsonObject,
        })),
    }
}

fn render_structured_output_format<'a>(
    format: &'a ModelStructuredOutputFormat,
) -> Result<ResponsesText<'a>, OpenAiProviderError> {
    if format.schema().as_object().is_none() {
        return Err(OpenAiProviderError::invalid_request(format!(
            "structured output {} schema must be a JSON object",
            format.name()
        )));
    }

    Ok(ResponsesText {
        format: ResponsesTextFormat::JsonSchema {
            name: format.name(),
            strict: format.strict(),
            schema: format.schema().as_value(),
        },
    })
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
struct RenderedToolContinuation<'a> {
    id: &'a str,
    name: &'a str,
    arguments: String,
    result_content: &'a str,
}

fn render_input_items<'a>(
    input: &'a [ModelInputItem],
    wire_mode: ResponsesWireMode,
) -> Result<Vec<ResponsesInputItem<'a>>, OpenAiProviderError> {
    let mut rendered = Vec::with_capacity(input.len());
    for item in input {
        match item {
            ModelInputItem::Message(msg)
                if msg.content().has_media() && msg.role() != ModelMessageRole::Assistant =>
            {
                let content = msg
                    .content()
                    .parts()
                    .iter()
                    .map(|p| match p {
                        ModelContentPart::Text { text } => Ok(C::input_text(text)),
                        ModelContentPart::Media { media } => render_media_content(media),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                rendered.push(ResponsesInputItem::message_content(
                    render_role(msg.role(), wire_mode),
                    content,
                ));
            }
            ModelInputItem::Message(msg) => {
                let text = if msg.content().has_media() {
                    Cow::Owned(render_assistant_media_fallback_text(msg.content()))
                } else {
                    Cow::Borrowed(msg.content().as_text())
                };
                rendered.push(ResponsesInputItem::message(
                    render_role(msg.role(), wire_mode),
                    text,
                ));
            }
            ModelInputItem::Reasoning(_) => {}
            ModelInputItem::ToolCall(call) => {
                let c = render_tool_call(call)?;
                rendered.push(ResponsesInputItem::function_call(c.id, c.name, c.arguments));
            }
            ModelInputItem::ToolResult(res) => {
                rendered.push(ResponsesInputItem::function_call_output(
                    res.call_id().as_str(),
                    render_tool_out(res)?,
                ))
            }
        }
    }
    Ok(rendered)
}

fn render_media_content<'a>(m: &'a ModelMedia) -> Result<C<'a>, OpenAiProviderError> {
    let (d, f) = (I::default(), F::default());
    match (m.kind, &m.source) {
        (MediaKind::Image, _) if !is_openai_image_mime(&m.mime_type) => Err(
            OpenAiProviderError::invalid_request(format!("unsupported image {}", m.mime_type)),
        ),
        (MediaKind::Image, S::InlineBytes { bytes }) => Ok(C::Image(I {
            image_url: Some(data_url(&m.mime_type, bytes)),
            ..d
        })),
        (MediaKind::Image, S::RemoteUrl { url }) => Ok(C::Image(I {
            image_url: Some(url.clone()),
            ..d
        })),
        (MediaKind::Image, S::ProviderFile { file_id, .. }) => Ok(C::Image(I {
            file_id: Some(file_id),
            ..d
        })),
        (MediaKind::Document, S::ProviderFile { file_id, .. }) => Ok(C::File(F {
            file_id: Some(file_id),
            ..f
        })),
        (MediaKind::Document, S::RemoteUrl { url }) => Ok(C::File(F {
            file_url: Some(url),
            ..f
        })),
        (MediaKind::Document, S::InlineBytes { bytes }) => Ok(C::File(F {
            filename: Some(media_filename(m)),
            file_data: Some(data_url(&m.mime_type, bytes)),
            ..f
        })),
        _ => Err(OpenAiProviderError::invalid_request(format!(
            "Responses does not support {} ({})",
            m.kind.as_str(),
            m.mime_type
        ))),
    }
}

fn render_tool_out<'a>(
    r: &'a ModelToolResult,
) -> Result<ResponsesFunctionCallOutput<'a>, OpenAiProviderError> {
    if r.media().is_empty() {
        return Ok(ResponsesFunctionCallOutput::Text(r.content().as_str()));
    }
    let mut parts = vec![C::input_text(r.content().as_str())];
    for m in r.media() {
        let (t, c) = if m.kind == MediaKind::Image {
            ("image", "</image>")
        } else {
            ("media", "</media>")
        };
        parts.extend([
            C::owned_text(format!("<{t} name={}>", m.label)),
            render_media_content(m)?,
            C::input_text(c),
        ]);
    }
    Ok(ResponsesFunctionCallOutput::Parts(parts))
}

fn render_tool_call<'a>(
    call: &'a ModelToolCall,
) -> Result<RenderedToolCall<'a>, OpenAiProviderError> {
    let arguments = stringify_json_object(call.arguments().as_object(), "tool call arguments")?;

    Ok(RenderedToolCall {
        id: call.id().as_str(),
        name: call.name().as_str(),
        arguments,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct RenderedToolCall<'a> {
    id: &'a str,
    name: &'a str,
    arguments: String,
}

#[cfg(test)]
fn render_tool_continuation<'a>(
    continuation: &'a merry_llm::ModelToolContinuation,
) -> Result<RenderedToolContinuation<'a>, OpenAiProviderError> {
    let result = continuation.result();
    let call = continuation.call();
    let call = render_tool_call(call)?;

    Ok(RenderedToolContinuation {
        id: call.id,
        name: call.name,
        arguments: call.arguments,
        result_content: result.content().as_str(),
    })
}

fn stringify_json_object(
    value: &Map<String, Value>,
    kind: &'static str,
) -> Result<String, OpenAiProviderError> {
    stringify_json(value, kind)
}

fn stringify_json<T>(value: &T, kind: &'static str) -> Result<String, OpenAiProviderError>
where
    T: serde::Serialize,
{
    serde_json::to_string(value).map_err(|error| {
        OpenAiProviderError::invalid_request(format!("failed to serialize {kind}: {error}"))
    })
}

#[cfg(test)]
mod tests {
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
            Some(
                ErrorInfo::new("tool_failed", "Tool exited with status 2")
                    .expect("valid diagnostic"),
            ),
        )
        .expect("valid failed result");

        ModelToolContinuation::new(call, result).expect("valid continuation")
    }

    #[test]
    fn renders_tool_continuation_arguments_as_json_string_and_text_result() {
        let continuation = continuation_with_result_content(
            ModelToolResultContent::text("22 C and clear").expect("valid text result content"),
        );
        let continuation =
            render_tool_continuation(&continuation).expect("continuation should render");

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
        let continuation =
            render_tool_continuation(&continuation).expect("continuation should render");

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
            ModelToolResultContent::json(r#"{"temperature_c":22}"#)
                .expect("valid JSON result content"),
        );
        let request = merry_llm::ModelRequest::new_with_input_and_stable_prefix(
            merry_llm::ModelName::new("debug-model").expect("valid model name"),
            vec![
                merry_llm::ModelInputItem::Message(
                    merry_llm::ModelMessage::new(
                        merry_llm::ModelMessageRole::User,
                        merry_llm::ModelContent::text("Weather in Shanghai?")
                            .expect("valid content"),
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
        let continuation =
            render_tool_continuation(&continuation).expect("continuation should render");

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
                schemars::Schema::try_from(json!({"type":"object","properties":{}}))
                    .expect("schema"),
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
                schemars::Schema::try_from(json!({"type":"object","properties":{}}))
                    .expect("schema"),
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
}
