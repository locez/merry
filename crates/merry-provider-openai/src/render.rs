//! Request rendering from Merry-owned model types.

use crate::{
    OpenAiProviderError,
    image::png_data_url,
    wire::{
        ResponsesInputContent, ResponsesInputItem, ResponsesReasoning, ResponsesRequest,
        ResponsesText, ResponsesTextFormat, ResponsesTool,
    },
};
use merry_llm::{
    ModelContentPart, ModelInputItem, ModelMessageRole, ModelRequest, ModelResponseFormat,
    ModelStructuredOutputFormat, ModelToolCall, ModelToolResult,
};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponsesWireMode {
    Standard,
    ChatGptPlan,
}

#[cfg(test)]
pub(crate) fn render_responses_request(
    request: &ModelRequest,
) -> Result<Value, OpenAiProviderError> {
    render_responses_request_with_options(request, None, ResponsesWireMode::Standard)
}

pub(crate) fn render_responses_request_with_options(
    request: &ModelRequest,
    prompt_cache_key: Option<&str>,
    wire_mode: ResponsesWireMode,
) -> Result<Value, OpenAiProviderError> {
    let (instructions, remaining_input) = match wire_mode {
        ResponsesWireMode::Standard => (None, request.input()),
        ResponsesWireMode::ChatGptPlan => extract_leading_system_instructions(request.input()),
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
            })
        })
        .collect::<Result<Vec<_>, OpenAiProviderError>>()?;

    let (max_output_tokens, service_tier) = match wire_mode {
        ResponsesWireMode::Standard => (
            request.generation().max_output_tokens(),
            request
                .generation()
                .service_tier()
                .map(|tier| tier.as_str()),
        ),
        ResponsesWireMode::ChatGptPlan => (None, None),
    };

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
        tool_choice: if tools.is_empty() { None } else { Some("auto") },
        tools,
    };

    serde_json::to_value(wire).map_err(|error| {
        OpenAiProviderError::invalid_request(format!(
            "failed to serialize Responses request: {error}"
        ))
    })
}

fn extract_leading_system_instructions(
    input: &[ModelInputItem],
) -> (Option<String>, &[ModelInputItem]) {
    let mut leading_texts = Vec::new();
    let mut leading_count = 0;
    for item in input {
        match item {
            ModelInputItem::Message(message)
                if message.role() == ModelMessageRole::System
                    && !message.content().has_images() =>
            {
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
        format: ResponsesTextFormat {
            kind: "json_schema",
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
    let mut index = 0;
    while index < input.len() {
        match &input[index] {
            ModelInputItem::Message(message) if message.content().has_images() => {
                rendered.push(ResponsesInputItem::message_content(
                    render_role(message.role(), wire_mode),
                    message
                        .content()
                        .parts()
                        .iter()
                        .map(|part| match part {
                            ModelContentPart::Text { text } => {
                                ResponsesInputContent::input_text(text)
                            }
                            ModelContentPart::Image { image } => {
                                ResponsesInputContent::input_image(png_data_url(image.png_bytes()))
                            }
                        })
                        .collect(),
                ));
                index += 1;
            }
            ModelInputItem::Message(message) => {
                rendered.push(ResponsesInputItem::message(
                    render_role(message.role(), wire_mode),
                    message.content().as_text(),
                ));
                index += 1;
            }
            // Responses reasoning replay is provider-managed for the OpenAI
            // endpoint, so the neutral reasoning item is not rendered here.
            ModelInputItem::Reasoning(_) => {
                index += 1;
            }
            ModelInputItem::ToolCall(call) => {
                let call = render_tool_call(call)?;
                rendered.push(ResponsesInputItem::function_call(
                    call.id,
                    call.name,
                    call.arguments,
                ));
                index += 1;
            }
            ModelInputItem::ToolResult(_) => {
                let mut tool_images = Vec::new();
                while let Some(ModelInputItem::ToolResult(result)) = input.get(index) {
                    rendered.push(ResponsesInputItem::function_call_output(
                        result.call_id().as_str(),
                        result.content().as_str(),
                    ));
                    append_tool_result_images(&mut tool_images, result);
                    index += 1;
                }
                if !tool_images.is_empty() {
                    rendered.push(ResponsesInputItem::message_content("user", tool_images));
                }
            }
        }
    }
    Ok(rendered)
}

fn append_tool_result_images<'a>(
    content: &mut Vec<ResponsesInputContent<'a>>,
    result: &'a ModelToolResult,
) {
    for image in result.images() {
        content.push(ResponsesInputContent::owned_text(format!(
            "<image name={}>",
            image.label()
        )));
        content.push(ResponsesInputContent::input_image(png_data_url(
            image.png_bytes(),
        )));
        content.push(ResponsesInputContent::input_text("</image>"));
    }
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
    use merry_core::{ErrorInfo, ToolCallResultStatus, ToolName};
    use merry_llm::{
        GenerationConfig, ModelContent, ModelImage, ModelInputItem, ModelMessage, ModelMessageRole,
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
        let request = merry_llm::ModelRequest::new_with_continuations(
            merry_llm::ModelName::new("debug-model").expect("valid model name"),
            vec![
                merry_llm::ModelMessage::new(
                    merry_llm::ModelMessageRole::User,
                    merry_llm::ModelContent::text("Weather in Shanghai?").expect("valid content"),
                )
                .expect("valid message"),
            ],
            Vec::new(),
            vec![continuation_with_result_content(
                ModelToolResultContent::json(r#"{"temperature_c":22}"#)
                    .expect("valid JSON result content"),
            )],
            merry_llm::GenerationConfig::default(),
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
        let content = ModelContent::user_with_images(
            "inspect [Image #1]",
            vec![
                ModelImage::png(
                    "[Image #1]",
                    Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 42]),
                    1,
                    1,
                )
                .expect("valid image"),
            ],
        )
        .expect("valid image content");
        let request = ModelRequest::new(
            ModelName::new("gpt-image-test").expect("valid model"),
            vec![ModelMessage::new(ModelMessageRole::User, content).expect("valid user message")],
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
    }

    #[test]
    fn renders_tool_result_images_after_contiguous_function_call_outputs() {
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
        let screenshot = ModelImage::png(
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
        .with_images(vec![screenshot]);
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
        assert_eq!(rendered["input"][2]["type"], "function_call_output");
        assert_eq!(rendered["input"][3]["type"], "function_call_output");
        assert_eq!(rendered["input"][4]["role"], "user");
        assert_eq!(
            rendered["input"][4]["content"],
            json!([
                {"type": "input_text", "text": "<image name=browser-snapshot.png>"},
                {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgoq"},
                {"type": "input_text", "text": "</image>"}
            ])
        );
    }
}
