use crate::{
    AnthropicProviderConfig, AnthropicProviderError, AnthropicSpeed,
    wire::{
        AnthropicCacheControl, AnthropicContentBlock, AnthropicImageSource, AnthropicMessage,
        AnthropicMessageRole, AnthropicOutputConfig, AnthropicOutputFormat, AnthropicRequest,
        AnthropicSystemBlock, AnthropicTool, AnthropicToolChoice,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use merry_core::ToolCallResultStatus;
use merry_llm::{
    ModelContentPart, ModelInputItem, ModelMessageRole, ModelRequest, ModelResponseFormat,
    ModelToolResult, ToolChoice,
};
use serde_json::Value;
use std::borrow::Cow;

pub(crate) fn render_anthropic_request(
    config: &AnthropicProviderConfig,
    request: &ModelRequest,
) -> Result<Value, AnthropicProviderError> {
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
    let messages = render_messages(
        &request.input()[leading_system_end..],
        volatile_offset,
        has_tools,
    );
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
    serde_json::to_value(wire).map_err(|error| {
        AnthropicProviderError::invalid_request(format!(
            "failed to serialize Anthropic request: {error}"
        ))
    })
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
) -> Vec<AnthropicMessage<'a>> {
    let mut messages = Vec::new();
    let mut index = 0;
    let mut pre_volatile_breakpoint: Option<(usize, usize)> = None;
    let has_volatile = volatile_offset < input.len();
    while index < input.len() {
        if has_volatile && index == volatile_offset {
            pre_volatile_breakpoint = last_content_block_position(&messages);
        }
        match &input[index] {
            ModelInputItem::Message(message) => {
                let role = match message.role() {
                    ModelMessageRole::System | ModelMessageRole::User => AnthropicMessageRole::User,
                    ModelMessageRole::Assistant => AnthropicMessageRole::Assistant,
                };
                if message.content().has_images() {
                    append_blocks(
                        &mut messages,
                        role,
                        message.content().parts().iter().map(render_content_part),
                    );
                } else {
                    append_blocks(
                        &mut messages,
                        role,
                        std::iter::once(AnthropicContentBlock::Text {
                            text: Cow::Borrowed(message.content().as_text()),
                            cache_control: None,
                        }),
                    );
                }
                index += 1;
            }
            ModelInputItem::Reasoning(_) => {
                index += 1;
            }
            ModelInputItem::ToolCall(call) => {
                append_blocks(
                    &mut messages,
                    AnthropicMessageRole::Assistant,
                    std::iter::once(AnthropicContentBlock::ToolUse {
                        id: call.id().as_str(),
                        name: call.name().as_str(),
                        input: call.arguments().as_object(),
                        cache_control: None,
                    }),
                );
                index += 1;
            }
            ModelInputItem::ToolResult(first) => {
                let mut tool_results = Vec::new();
                let mut image_blocks = Vec::new();
                append_tool_result(&mut tool_results, &mut image_blocks, first);
                index += 1;
                while index < input.len() {
                    if has_volatile && index == volatile_offset {
                        break;
                    }
                    let ModelInputItem::ToolResult(next) = &input[index] else {
                        break;
                    };
                    append_tool_result(&mut tool_results, &mut image_blocks, next);
                    index += 1;
                }
                append_blocks(
                    &mut messages,
                    AnthropicMessageRole::User,
                    tool_results.into_iter().chain(image_blocks),
                );
            }
        }
    }

    // Mark at most one history cache breakpoint (`tools.last()` + `system[0]` + 1 history <= 3).
    // Gate avoids paying cache-write fees on one-shot toolless requests (e.g. session_topic).
    let breakpoint = if has_volatile {
        pre_volatile_breakpoint
    } else if messages.len() >= 2 || has_tools {
        last_content_block_position(&messages)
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

    messages
}

fn last_content_block_position(messages: &[AnthropicMessage<'_>]) -> Option<(usize, usize)> {
    let message_index = messages.len().checked_sub(1)?;
    let block_index = messages[message_index].content.len().checked_sub(1)?;
    Some((message_index, block_index))
}

fn render_content_part(part: &ModelContentPart) -> AnthropicContentBlock<'_> {
    match part {
        ModelContentPart::Text { text } => AnthropicContentBlock::Text {
            text: Cow::Borrowed(text),
            cache_control: None,
        },
        ModelContentPart::Image { image } => AnthropicContentBlock::Image {
            source: AnthropicImageSource {
                kind: "base64",
                media_type: "image/png",
                data: STANDARD.encode(image.png_bytes()),
            },
            cache_control: None,
        },
    }
}

fn append_tool_result<'a>(
    tool_results: &mut Vec<AnthropicContentBlock<'a>>,
    image_blocks: &mut Vec<AnthropicContentBlock<'a>>,
    result: &'a ModelToolResult,
) {
    tool_results.push(AnthropicContentBlock::ToolResult {
        tool_use_id: result.call_id().as_str(),
        content: result.content().as_str(),
        is_error: result.status() == ToolCallResultStatus::Failed,
        cache_control: None,
    });
    append_tool_result_images(image_blocks, result);
}

/// Appends content blocks under `role`, merging adjacent same-role messages
/// and ensuring the first rendered message uses the `"user"` role.
fn append_blocks<'a>(
    messages: &mut Vec<AnthropicMessage<'a>>,
    role: AnthropicMessageRole,
    blocks: impl IntoIterator<Item = AnthropicContentBlock<'a>>,
) {
    let mut blocks = blocks.into_iter().peekable();
    if blocks.peek().is_none() {
        return;
    }
    if messages.is_empty() && role != AnthropicMessageRole::User {
        messages.push(AnthropicMessage {
            role: AnthropicMessageRole::User,
            content: vec![AnthropicContentBlock::Text {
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

fn append_tool_result_images<'a>(
    content: &mut Vec<AnthropicContentBlock<'a>>,
    result: &'a ModelToolResult,
) {
    for image in result.images() {
        content.push(AnthropicContentBlock::Text {
            text: Cow::Owned(format!("<image name={}>", image.label())),
            cache_control: None,
        });
        content.push(AnthropicContentBlock::Image {
            source: AnthropicImageSource {
                kind: "base64",
                media_type: "image/png",
                data: STANDARD.encode(image.png_bytes()),
            },
            cache_control: None,
        });
        content.push(AnthropicContentBlock::Text {
            text: Cow::Borrowed("</image>"),
            cache_control: None,
        });
    }
}

#[cfg(test)]
#[path = "render_tests.rs"]
mod tests;
