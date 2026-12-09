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
    ModelToolResult,
};
use serde_json::Value;
use std::borrow::Cow;

pub(crate) fn render_anthropic_request(
    config: &AnthropicProviderConfig,
    request: &ModelRequest,
) -> Result<Value, AnthropicProviderError> {
    let stable_prefix_len = request.stable_prefix_item_count();
    // Only hoist leading System items (before the first non-System transcript
    // or user item) into Anthropic's top-level `system` array. Post-transcript
    // System items (turn-volatile plan/todo/context slots) stay in-place inside
    // `messages` so mutating them never invalidates the cached `system` prefix
    // or prior conversation history.
    let leading_system_end = request
        .input()
        .iter()
        .position(|item| {
            !matches!(
                item,
                ModelInputItem::Message(message) if message.role() == ModelMessageRole::System
            )
        })
        .unwrap_or(request.input().len());
    let mut stable_system = Vec::new();
    let mut dynamic_system = Vec::new();
    for (index, item) in request.input()[..leading_system_end].iter().enumerate() {
        if let ModelInputItem::Message(message) = item
            && message.role() == ModelMessageRole::System
        {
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
    let messages = render_messages(&request.input()[leading_system_end..]);
    if messages.is_empty() {
        return Err(AnthropicProviderError::invalid_request(
            "Anthropic request must contain at least one user or assistant message",
        ));
    }
    let tool_count = request.tools().len();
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
    let format = request.response_format().map(|format| match format {
        ModelResponseFormat::StructuredOutput(format) => AnthropicOutputFormat {
            kind: "json_schema",
            schema: format.schema(),
        },
    });
    let effort = request
        .generation()
        .reasoning_effort()
        .map(|effort| effort.as_str());
    let output_config =
        (format.is_some() || effort.is_some()).then_some(AnthropicOutputConfig { effort, format });
    let has_tools = !tools.is_empty();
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
        tool_choice: (has_tools && !request.generation().allow_parallel_tool_calls()).then_some(
            AnthropicToolChoice {
                kind: "auto",
                disable_parallel_tool_use: true,
            },
        ),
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

fn render_messages<'a>(input: &'a [ModelInputItem]) -> Vec<AnthropicMessage<'a>> {
    let mut messages = Vec::new();
    let mut items = input.iter().peekable();
    let mut saw_trailing_system = false;
    let mut history_cache_breakpoint: Option<(usize, usize)> = None;
    while let Some(item) = items.next() {
        match item {
            ModelInputItem::Message(message) => {
                if message.role() == ModelMessageRole::System && !saw_trailing_system {
                    saw_trailing_system = true;
                    history_cache_breakpoint = last_content_block_position(&messages);
                }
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
            }
            ModelInputItem::Reasoning(_) => {}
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
            }
            ModelInputItem::ToolResult(first) => {
                let mut tool_results = Vec::new();
                let mut image_blocks = Vec::new();
                append_tool_result(&mut tool_results, &mut image_blocks, first);
                while let Some(ModelInputItem::ToolResult(next)) =
                    items.next_if(|item| matches!(item, ModelInputItem::ToolResult(_)))
                {
                    append_tool_result(&mut tool_results, &mut image_blocks, next);
                }
                append_blocks(
                    &mut messages,
                    AnthropicMessageRole::User,
                    tool_results.into_iter().chain(image_blocks),
                );
            }
        }
    }

    // Mark one ephemeral conversation-history cache breakpoint so multi-turn
    // sessions reuse cached history on Anthropic without exceeding the 4-block
    // limit (`tools.last()` + `system[0]` + 1 history block <= 3).
    // When post-transcript volatile System slots exist, pin the breakpoint right
    // before them so mutating todos/plan reminders/memory does not bust cache.
    let breakpoint = if saw_trailing_system {
        history_cache_breakpoint
    } else if messages.len() >= 2 {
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
mod tests {
    use super::*;
    use merry_core::{ToolInputSchema, ToolName, ToolSpec};
    use merry_llm::{
        GenerationConfig, ModelContent, ModelImage, ModelInputItem, ModelMessage, ModelName,
        ModelReasoning, ModelToolCall, ModelToolCallId, ModelToolResult, ModelToolResultContent,
        ToolArguments,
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
            ModelName::new("claude-image-test").expect("valid model"),
            vec![ModelMessage::new(ModelMessageRole::User, content).expect("valid user message")],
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
    }

    #[test]
    fn renders_tool_result_images_in_same_user_message_after_tool_results() {
        let call_1 = call("call-1", "a");
        let call_2 = call("call-2", "b");
        let screenshot = ModelImage::png(
            "browser-snapshot.png",
            Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 42]),
            1,
            1,
        )
        .expect("valid image");
        let result_1 = result(&call_1, "one").with_images(vec![screenshot]);
        let result_2 = result(&call_2, "two");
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
        assert_eq!(rendered["messages"][0]["role"], "user");
        assert_eq!(
            rendered["messages"][0]["content"],
            json!([{"type": "text", "text": LEADING_USER_BRIDGE_TEXT}])
        );
        assert_eq!(rendered["messages"][1]["role"], "assistant");
        assert_eq!(rendered["messages"][2]["role"], "user");
        assert_eq!(
            rendered["messages"][2]["content"],
            json!([
                {"type": "tool_result", "tool_use_id": "call-1", "content": "one", "is_error": false},
                {"type": "tool_result", "tool_use_id": "call-2", "content": "two", "is_error": false},
                {"type": "text", "text": "<image name=browser-snapshot.png>"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgoq"}},
                {"type": "text", "text": "</image>", "cache_control": {"type": "ephemeral"}}
            ])
        );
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
    fn keeps_post_transcript_system_slots_in_messages_after_history_cache_breakpoint() {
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
                message(
                    ModelMessageRole::System,
                    "<merry_plan_control>todo v1</merry_plan_control>",
                ),
                message(ModelMessageRole::User, "Second request"),
            ],
            vec![tool_spec()],
            GenerationConfig::default(),
            1,
        )
        .expect("valid request");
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
                message(
                    ModelMessageRole::System,
                    "<merry_plan_control>todo v2</merry_plan_control>",
                ),
                message(ModelMessageRole::User, "Third request"),
            ],
            vec![tool_spec()],
            GenerationConfig::default(),
            1,
        )
        .expect("valid request");

        let rendered_two = render_request(&request_turn_two);
        let rendered_three = render_request(&request_turn_three);

        // `system` stays byte-identical because post-transcript volatile System
        // slots are NOT hoisted back into `system[1]`.
        assert_eq!(rendered_two["system"], rendered_three["system"]);
        assert_eq!(
            rendered_two["system"],
            json!([
                {
                    "type": "text",
                    "text": "stable-instructions",
                    "cache_control": { "type": "ephemeral" }
                },
                {
                    "type": "text",
                    "text": "<merry_checkpoint>frozen-summary</merry_checkpoint>"
                }
            ])
        );
        // The history cache breakpoint sits on `First reply`, right before the
        // volatile `<merry_plan_control>` block, so turn 3's prefix matches up
        // through `First reply` without being busted by `todo v1` -> `todo v2`.
        assert_eq!(
            rendered_two["messages"],
            json!([
                {
                    "role": "user",
                    "content": [{"type": "text", "text": "First request"}]
                },
                {
                    "role": "assistant",
                    "content": [{
                        "type": "text",
                        "text": "First reply",
                        "cache_control": { "type": "ephemeral" }
                    }]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "<merry_plan_control>todo v1</merry_plan_control>"},
                        {"type": "text", "text": "Second request"}
                    ]
                }
            ])
        );
        assert_eq!(
            rendered_three["messages"][0], rendered_two["messages"][0],
            "leading user turn stays identical"
        );
        assert_eq!(
            rendered_three["messages"][1]["content"][0]["text"],
            rendered_two["messages"][1]["content"][0]["text"],
            "cached assistant history turn stays identical"
        );
        assert_eq!(
            rendered_three["messages"][3]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" }),
            "turn 3 advances the history breakpoint to Second reply"
        );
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
}
