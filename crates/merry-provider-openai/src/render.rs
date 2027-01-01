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
    ProviderExtraBody, ReasoningReplayBlock,
    provider_support::render_assistant_media_fallback_text,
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

    let reasoning = request
        .generation()
        .reasoning_effort()
        .map(|effort| ResponsesReasoning {
            effort: effort.as_str(),
        });
    let include = reasoning
        .as_ref()
        .map_or_else(Vec::new, |_| vec!["reasoning.encrypted_content"]);

    let wire = ResponsesRequest {
        model: request.model().as_str(),
        instructions,
        input,
        stream: true,
        store: false,
        parallel_tool_calls: request.generation().allow_parallel_tool_calls(),
        prompt_cache_key,
        max_output_tokens,
        reasoning,
        include,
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
            ModelInputItem::Reasoning(r) => {
                rendered.extend(r.replay_blocks().iter().filter_map(|b| match b {
                    ReasoningReplayBlock::EncryptedReasoning {
                        id,
                        summary,
                        encrypted_content,
                    } => Some(ResponsesInputItem::reasoning(
                        id.as_deref(),
                        summary,
                        encrypted_content,
                    )),
                    _ => None,
                }));
            }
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
#[path = "render_tests.rs"]
mod tests;
