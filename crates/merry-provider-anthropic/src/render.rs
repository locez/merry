use crate::{
    AnthropicProviderConfig, AnthropicProviderError, AnthropicSpeed,
    wire::{
        AnthropicCacheControl, AnthropicContentBlock as B, AnthropicDocumentSource as D,
        AnthropicImageSource as I, AnthropicMessage, AnthropicMessageRole, AnthropicOutputConfig,
        AnthropicOutputFormat, AnthropicRequest, AnthropicSystemBlock, AnthropicTool,
        AnthropicToolChoice, AnthropicToolResultContent as TRC,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use merry_core::{MediaKind, MimeType, ToolCallResultStatus};
use merry_llm::{
    ModelContentPart, ModelInputItem, ModelMedia, ModelMediaSource as S, ModelMessageRole,
    ModelReasoning, ModelRequest, ModelResponseFormat, ModelToolResult, ReasoningReplayBlock as R,
    ToolChoice, provider_support::render_assistant_media_fallback_text,
};
#[cfg(test)]
use serde_json::Value;
use std::borrow::Cow;

pub(crate) fn is_anthropic_image_mime(m: &MimeType) -> bool {
    matches!(
        m.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
}

#[cfg(test)]
pub(crate) fn render_anthropic_request(
    c: &AnthropicProviderConfig,
    r: &ModelRequest,
) -> Result<Value, AnthropicProviderError> {
    let (b, _) = render_anthropic_request_bytes(c, r)?;
    serde_json::from_slice(&b).map_err(|e| AnthropicProviderError::invalid_request(e.to_string()))
}

pub(crate) fn render_anthropic_request_bytes(
    config: &AnthropicProviderConfig,
    request: &ModelRequest,
) -> Result<(Vec<u8>, bool), AnthropicProviderError> {
    let stable_prefix_len = request.stable_prefix_item_count();
    let leading_system_end = request.leading_system_item_count();
    let mut stable_system = Vec::new();
    let mut dynamic_system = Vec::new();
    for (index, item) in request.input()[..leading_system_end].iter().enumerate() {
        if let ModelInputItem::Message(message) = item {
            if index < stable_prefix_len {
                stable_system.push(message.content().as_text());
            } else {
                dynamic_system.push(message.content().as_text());
            }
        }
    }
    let mut system = Vec::new();
    if !stable_system.is_empty() {
        system.push(AnthropicSystemBlock {
            kind: "text",
            text: stable_system.join("\n\n"),
            cache_control: Some(AnthropicCacheControl::ephemeral()),
        });
    }
    if !dynamic_system.is_empty() {
        system.push(AnthropicSystemBlock {
            kind: "text",
            text: dynamic_system.join("\n\n"),
            cache_control: None,
        });
    }

    let tool_count = request.tools().len();
    let has_tools = tool_count > 0;
    let volatile_offset = request.turn_volatile_start() - leading_system_end;
    let mut uses_files_api = false;
    let messages = render_messages(
        &request.input()[leading_system_end..],
        volatile_offset,
        has_tools,
        &mut uses_files_api,
    )?;
    if messages.is_empty() {
        return Err(AnthropicProviderError::invalid_request(
            "Anthropic request must contain at least one user or assistant message",
        ));
    }

    let tools = request
        .tools()
        .iter()
        .enumerate()
        .map(|(index, tool)| AnthropicTool {
            name: tool.name().as_str(),
            description: tool.description(),
            input_schema: tool.input_schema().as_schema(),
            cache_control: (index + 1 == tool_count).then_some(AnthropicCacheControl::ephemeral()),
        })
        .collect::<Vec<_>>();
    let format = match request.response_format() {
        None => None,
        Some(ModelResponseFormat::StructuredOutput(format)) => Some(AnthropicOutputFormat {
            kind: "json_schema",
            schema: format.schema(),
        }),
        Some(ModelResponseFormat::JsonObject) => {
            return Err(AnthropicProviderError::invalid_request(
                "Anthropic Messages API does not support json_object response format; use NativeSchema or Tool mode instead",
            ));
        }
    };
    let effort = request
        .generation()
        .reasoning_effort()
        .map(|effort| effort.as_str());
    let output_config =
        (format.is_some() || effort.is_some()).then_some(AnthropicOutputConfig { effort, format });
    let tool_choice = if !has_tools {
        None
    } else {
        match request.generation().tool_choice() {
            ToolChoice::None => Some(AnthropicToolChoice::None),
            ToolChoice::Auto if !request.generation().allow_parallel_tool_calls() => {
                Some(AnthropicToolChoice::Auto {
                    disable_parallel_tool_use: true,
                })
            }
            ToolChoice::Auto => None,
        }
    };
    let wire = AnthropicRequest {
        model: request.model().as_str(),
        system,
        messages,
        max_tokens: request
            .generation()
            .max_output_tokens()
            .unwrap_or(config.default_max_output_tokens().get()),
        stream: true,
        tools,
        tool_choice,
        output_config,
        speed: config.speed().map(AnthropicSpeed::as_str),
    };
    let ser_err = |e| {
        AnthropicProviderError::invalid_request(format!(
            "failed to serialize Anthropic request: {e}"
        ))
    };
    let bytes = if config.extra_body().is_empty() {
        serde_json::to_vec(&wire).map_err(ser_err)?
    } else {
        let mut value = serde_json::to_value(&wire).map_err(ser_err)?;
        config.extra_body().apply_to(&mut value);
        serde_json::to_vec(&value).map_err(ser_err)?
    };
    Ok((bytes, uses_files_api))
}

/// Synthetic leading user turn prepended when provider-neutral history starts
/// with an assistant turn (for example after checkpoint compaction prunes
/// earlier user turns) because Anthropic Messages requires `messages[0]` to
/// use the `"user"` role.
const LEADING_USER_BRIDGE_TEXT: &str = "Continue from the session context above.";

fn render_messages<'a>(
    input: &'a [ModelInputItem],
    volatile_offset: usize,
    has_tools: bool,
    uses_files_api: &mut bool,
) -> Result<Vec<AnthropicMessage<'a>>, AnthropicProviderError> {
    let mut messages = Vec::new();
    let mut index = 0;
    let mut pre_volatile_breakpoint: Option<(usize, usize)> = None;
    let has_volatile = volatile_offset < input.len();
    while index < input.len() {
        if has_volatile && index == volatile_offset {
            pre_volatile_breakpoint = last_cacheable_block_position(&messages);
        }
        match &input[index] {
            ModelInputItem::Message(message) => {
                let role = match message.role() {
                    ModelMessageRole::System | ModelMessageRole::User => AnthropicMessageRole::User,
                    ModelMessageRole::Assistant => AnthropicMessageRole::Assistant,
                };
                if message.content().has_media() && role != AnthropicMessageRole::Assistant {
                    let blocks = message
                        .content()
                        .parts()
                        .iter()
                        .map(|part| render_content_part(part, uses_files_api))
                        .collect::<Result<Vec<_>, _>>()?;
                    append_blocks(&mut messages, role, blocks);
                } else {
                    let text = if message.content().has_media() {
                        Cow::Owned(render_assistant_media_fallback_text(message.content()))
                    } else {
                        Cow::Borrowed(message.content().as_text())
                    };
                    append_blocks(
                        &mut messages,
                        role,
                        std::iter::once(B::Text {
                            text,
                            cache_control: None,
                        }),
                    );
                }
                index += 1;
            }
            ModelInputItem::Reasoning(reasoning) => {
                append_reasoning_blocks(&mut messages, &mut pre_volatile_breakpoint, reasoning);
                index += 1;
            }
            ModelInputItem::ToolCall(call) => {
                append_blocks(
                    &mut messages,
                    AnthropicMessageRole::Assistant,
                    std::iter::once(B::ToolUse {
                        id: call.id().as_str(),
                        name: call.name().as_str(),
                        input: call.arguments().as_object(),
                        cache_control: None,
                    }),
                );
                index += 1;
            }
            ModelInputItem::ToolResult(first) => {
                let mut tool_results = vec![render_tool_result(first, uses_files_api)?];
                index += 1;
                while index < input.len() {
                    if has_volatile && index == volatile_offset {
                        break;
                    }
                    let ModelInputItem::ToolResult(next) = &input[index] else {
                        break;
                    };
                    tool_results.push(render_tool_result(next, uses_files_api)?);
                    index += 1;
                }
                append_blocks(&mut messages, AnthropicMessageRole::User, tool_results);
            }
        }
    }

    // Mark at most one history cache breakpoint (`tools.last()` + `system[0]` + 1 history <= 3).
    // Gate avoids paying cache-write fees on one-shot toolless requests (e.g. session_topic).
    let breakpoint = if has_volatile {
        pre_volatile_breakpoint
    } else if messages.len() >= 2 || has_tools {
        last_cacheable_block_position(&messages)
    } else {
        None
    };
    if let Some((message_index, block_index)) = breakpoint
        && let Some(block) = messages
            .get_mut(message_index)
            .and_then(|message| message.content.get_mut(block_index))
    {
        block.set_cache_control(AnthropicCacheControl::ephemeral());
    }

    Ok(messages)
}

fn append_reasoning_blocks<'a>(
    messages: &mut Vec<AnthropicMessage<'a>>,
    breakpoint: &mut Option<(usize, usize)>,
    reasoning: &'a ModelReasoning,
) {
    let blocks: Vec<B<'a>> = reasoning
        .replay_blocks()
        .iter()
        .filter_map(|b| match b {
            R::SignedThinking { text, signature } => Some(B::Thinking {
                thinking: text,
                signature,
            }),
            R::RedactedThinking { data } => Some(B::RedactedThinking { data }),
            R::EncryptedReasoning { .. } | R::ToolCallSignature { .. } => None,
        })
        .collect();
    if blocks.is_empty() {
        return;
    }
    let Some(last) = messages
        .last_mut()
        .filter(|m| m.role == AnthropicMessageRole::Assistant)
    else {
        return append_blocks(messages, AnthropicMessageRole::Assistant, blocks);
    };
    let at = last
        .content
        .iter()
        .position(B::supports_cache_control)
        .unwrap_or(last.content.len());
    let inserted = blocks.len();
    last.content.splice(at..at, blocks);
    if let Some((m, b)) = breakpoint
        && *m + 1 == messages.len()
        && at <= *b
    {
        *b += inserted;
    }
}

fn last_cacheable_block_position(messages: &[AnthropicMessage<'_>]) -> Option<(usize, usize)> {
    messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(msg_idx, msg)| {
            msg.content
                .iter()
                .rposition(B::supports_cache_control)
                .map(|block_idx| (msg_idx, block_idx))
        })
}

fn render_content_part<'a>(
    part: &'a ModelContentPart,
    uses_files_api: &mut bool,
) -> Result<B<'a>, AnthropicProviderError> {
    match part {
        ModelContentPart::Text { text } => Ok(B::Text {
            text: Cow::Borrowed(text),
            cache_control: None,
        }),
        ModelContentPart::Media { media } => render_media_block(media, uses_files_api),
    }
}

fn render_media_block<'a>(
    m: &'a ModelMedia,
    uses_files: &mut bool,
) -> Result<B<'a>, AnthropicProviderError> {
    let err = |msg: String| AnthropicProviderError::invalid_request(msg);
    let mime = m.mime_type.as_str();
    match (m.kind, &m.source) {
        (MediaKind::Image, _) if !is_anthropic_image_mime(&m.mime_type) => {
            Err(err(format!("unsupported Anthropic image {mime}")))
        }
        (MediaKind::Image, s) => {
            let source = match s {
                S::InlineBytes { bytes } => I::Base64 {
                    media_type: mime,
                    data: STANDARD.encode(bytes),
                },
                S::RemoteUrl { url } => I::Url { url },
                S::ProviderFile { file_id, .. } => {
                    *uses_files = true;
                    I::File { file_id }
                }
            };
            Ok(B::Image {
                source,
                cache_control: None,
            })
        }
        (MediaKind::Document, _) if !matches!(mime, "application/pdf" | "text/plain") => Err(err(
            format!("Anthropic documents require pdf/text; got {mime}"),
        )),
        (MediaKind::Document, s) => {
            let source = match s {
                S::InlineBytes { bytes } if mime == "text/plain" => D::Text {
                    media_type: "text/plain",
                    data: std::str::from_utf8(bytes)
                        .map_err(|_| err("text/plain must be UTF-8".into()))?,
                },
                S::InlineBytes { bytes } => D::Base64 {
                    media_type: mime,
                    data: STANDARD.encode(bytes),
                },
                S::RemoteUrl { url } if mime == "application/pdf" => D::Url { url },
                S::RemoteUrl { .. } => {
                    return Err(err("Anthropic URL documents require pdf".into()));
                }
                S::ProviderFile { file_id, .. } => {
                    *uses_files = true;
                    D::File { file_id }
                }
            };
            Ok(B::Document {
                source,
                cache_control: None,
            })
        }
        _ => Err(err(format!(
            "Anthropic does not support {} ({mime})",
            m.kind.as_str()
        ))),
    }
}

fn render_tool_result<'a>(
    r: &'a ModelToolResult,
    uses_files: &mut bool,
) -> Result<B<'a>, AnthropicProviderError> {
    let txt = |text| B::Text {
        text,
        cache_control: None,
    };
    let content = if r.media().is_empty() {
        TRC::Text(r.content().as_str())
    } else {
        let mut blocks = vec![txt(Cow::Borrowed(r.content().as_str()))];
        for m in r.media() {
            let (t, c) = if m.kind == MediaKind::Image {
                ("image", "</image>")
            } else {
                ("media", "</media>")
            };
            blocks.extend([
                txt(Cow::Owned(format!("<{t} name={}>", m.label))),
                render_media_block(m, uses_files)?,
                txt(Cow::Borrowed(c)),
            ]);
        }
        TRC::Blocks(blocks)
    };
    Ok(B::ToolResult {
        tool_use_id: r.call_id().as_str(),
        content,
        is_error: r.status() == ToolCallResultStatus::Failed,
        cache_control: None,
    })
}

/// Appends content blocks under `role`, merging adjacent same-role messages
/// and ensuring the first rendered message uses the `"user"` role.
fn append_blocks<'a>(
    messages: &mut Vec<AnthropicMessage<'a>>,
    role: AnthropicMessageRole,
    blocks: impl IntoIterator<Item = B<'a>>,
) {
    let mut blocks = blocks.into_iter().peekable();
    if blocks.peek().is_none() {
        return;
    }
    if messages.is_empty() && role != AnthropicMessageRole::User {
        messages.push(AnthropicMessage {
            role: AnthropicMessageRole::User,
            content: vec![B::Text {
                text: Cow::Borrowed(LEADING_USER_BRIDGE_TEXT),
                cache_control: None,
            }],
        });
    }
    if let Some(last) = messages.last_mut()
        && last.role == role
    {
        last.content.extend(blocks);
    } else {
        messages.push(AnthropicMessage {
            role,
            content: blocks.collect(),
        });
    }
}

#[cfg(test)]
#[path = "render_tests.rs"]
mod tests;
