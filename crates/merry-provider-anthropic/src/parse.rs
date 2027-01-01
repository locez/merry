use crate::{
    AnthropicProviderError,
    wire::{
        AnthropicContentBlockDelta, AnthropicContentBlockStart, AnthropicStreamEvent,
        AnthropicUsage,
    },
};
use merry_core::ToolName;
use merry_llm::{
    FinishReason, ModelEvent, ModelOutput, ModelOutputProgress, ModelResponse, ModelToolCall,
    ModelToolCallId, OutputProgressTracker, ProviderErrorKind, ReasoningReplayBlock,
    StreamOutputKind, ToolArguments, Usage, provider_support::extract_retry_after_from_json_value,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct AnthropicStreamParser {
    aggregate_text: String,
    aggregate_reasoning: String,
    thinking_buffers: BTreeMap<u64, (String, String)>,
    reasoning_replay: BTreeMap<u64, ReasoningReplayBlock>,
    tool_buffers: BTreeMap<u64, AnthropicToolBuffer>,
    tool_calls: BTreeMap<u64, ModelToolCall>,
    last_streamed_tool_index: Option<u64>,
    finish_reason: Option<FinishReason>,
    usage: UsageAccumulator,
    completed: bool,
    output: OutputProgressTracker,
}

impl AnthropicStreamParser {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn parse_sse_line(
        &mut self,
        raw_line: &str,
    ) -> Result<Vec<ModelEvent>, AnthropicProviderError> {
        self.parse_sse_line_at(raw_line, Instant::now())
    }

    pub(crate) fn output_progress(&self) -> Option<ModelOutputProgress> {
        self.output.snapshot()
    }

    pub(crate) fn parse_sse_line_at(
        &mut self,
        raw_line: &str,
        received_at: Instant,
    ) -> Result<Vec<ModelEvent>, AnthropicProviderError> {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line.is_empty() || line.starts_with(':') {
            return Ok(Vec::new());
        }
        let Some((field, value)) = line.split_once(':') else {
            return Err(unexpected_sse_line(line));
        };
        if field != "data" {
            if matches!(field, "event" | "id" | "retry") {
                return Ok(Vec::new());
            }
            return Err(unexpected_sse_line(line));
        }
        if self.completed {
            return Err(AnthropicProviderError::protocol(
                "Anthropic stream emitted data after message_stop",
            ));
        }
        let data = value.strip_prefix(' ').unwrap_or(value);
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let event: AnthropicStreamEvent = serde_json::from_str(data).map_err(|error| {
            AnthropicProviderError::protocol(format!(
                "failed to parse Anthropic stream event: {error}"
            ))
        })?;
        self.parse_event(event, data, received_at)
    }

    /// Thinking text can be a summary rather than a complete token-level trace.
    fn observe_thinking(&mut self, thinking: &str, received_at: Instant) -> Vec<ModelEvent> {
        self.output.mark_incomplete_reasoning();
        self.output
            .observe(StreamOutputKind::Reasoning, thinking, received_at);
        if thinking.is_empty() {
            Vec::new()
        } else {
            self.aggregate_reasoning.push_str(thinking);
            vec![ModelEvent::ReasoningTextDelta {
                delta: thinking.to_owned(),
            }]
        }
    }

    pub(crate) fn finish(&self) -> Result<(), AnthropicProviderError> {
        if self.completed {
            Ok(())
        } else {
            Err(AnthropicProviderError::provider_with_retry_after(
                ProviderErrorKind::Unavailable,
                "Anthropic stream ended before message_stop",
                None,
            ))
        }
    }

    fn parse_event(
        &mut self,
        event: AnthropicStreamEvent,
        raw_data: &str,
        received_at: Instant,
    ) -> Result<Vec<ModelEvent>, AnthropicProviderError> {
        match event {
            AnthropicStreamEvent::MessageStart { message } => {
                if let Some(usage) = message.usage {
                    self.usage.apply(usage);
                }
                Ok(Vec::new())
            }
            AnthropicStreamEvent::ContentBlockStart {
                index,
                content_block,
            } => match content_block {
                AnthropicContentBlockStart::RedactedThinking { data } => {
                    self.output.mark_incomplete_reasoning();
                    self.reasoning_replay
                        .insert(index, ReasoningReplayBlock::RedactedThinking { data });
                    Ok(Vec::new())
                }
                AnthropicContentBlockStart::Thinking {
                    thinking,
                    signature,
                } => {
                    let events = self.observe_thinking(&thinking, received_at);
                    if self
                        .thinking_buffers
                        .insert(index, (thinking, signature))
                        .is_some()
                    {
                        return Err(AnthropicProviderError::protocol(
                            "Anthropic stream repeated a thinking content block index",
                        ));
                    }
                    Ok(events)
                }
                AnthropicContentBlockStart::Text { text } if !text.is_empty() => {
                    self.output
                        .observe(StreamOutputKind::Content, &text, received_at);
                    self.aggregate_text.push_str(&text);
                    Ok(vec![ModelEvent::OutputTextDelta { delta: text }])
                }
                AnthropicContentBlockStart::Text { .. } | AnthropicContentBlockStart::Other => {
                    Ok(Vec::new())
                }
                AnthropicContentBlockStart::ToolUse { id, name, input } => {
                    let initial_input = if input.as_object().is_some_and(|object| object.is_empty())
                    {
                        String::new()
                    } else {
                        serde_json::to_string(&input).map_err(|error| {
                            AnthropicProviderError::protocol(format!(
                                "failed to serialize initial Anthropic tool input: {error}"
                            ))
                        })?
                    };
                    self.output
                        .observe(StreamOutputKind::Content, &name, received_at);
                    self.output
                        .observe(StreamOutputKind::Content, &initial_input, received_at);
                    if self
                        .tool_buffers
                        .insert(
                            index,
                            AnthropicToolBuffer {
                                id,
                                name,
                                input: initial_input,
                            },
                        )
                        .is_some()
                    {
                        return Err(AnthropicProviderError::protocol(
                            "Anthropic stream repeated a tool content block index",
                        ));
                    }
                    Ok(Vec::new())
                }
            },
            AnthropicStreamEvent::ContentBlockDelta { index, delta } => match delta {
                AnthropicContentBlockDelta::ThinkingDelta { thinking } => {
                    if let Some((text, _)) = self.thinking_buffers.get_mut(&index) {
                        text.push_str(&thinking);
                    }
                    Ok(self.observe_thinking(&thinking, received_at))
                }
                AnthropicContentBlockDelta::SignatureDelta { signature } => {
                    if let Some((_, buffered_signature)) = self.thinking_buffers.get_mut(&index) {
                        buffered_signature.push_str(&signature);
                    }
                    Ok(Vec::new())
                }
                AnthropicContentBlockDelta::TextDelta { text } if !text.is_empty() => {
                    self.output
                        .observe(StreamOutputKind::Content, &text, received_at);
                    self.aggregate_text.push_str(&text);
                    Ok(vec![ModelEvent::OutputTextDelta { delta: text }])
                }
                AnthropicContentBlockDelta::TextDelta { .. }
                | AnthropicContentBlockDelta::Other => Ok(Vec::new()),
                AnthropicContentBlockDelta::InputJsonDelta { partial_json } => {
                    self.tool_buffers
                        .get_mut(&index)
                        .ok_or_else(|| {
                            AnthropicProviderError::protocol(
                                "Anthropic tool input delta referenced an unknown content block",
                            )
                        })?
                        .input
                        .push_str(&partial_json);
                    self.output
                        .observe(StreamOutputKind::Content, &partial_json, received_at);
                    Ok(Vec::new())
                }
            },
            AnthropicStreamEvent::ContentBlockStop { index } => {
                if let Some((text, signature)) = self.thinking_buffers.remove(&index) {
                    self.reasoning_replay.insert(
                        index,
                        ReasoningReplayBlock::SignedThinking { text, signature },
                    );
                    return Ok(Vec::new());
                }
                let Some(buffer) = self.tool_buffers.remove(&index) else {
                    return Ok(Vec::new());
                };
                if self
                    .last_streamed_tool_index
                    .is_some_and(|previous| index <= previous)
                {
                    return Err(AnthropicProviderError::protocol(
                        "Anthropic tool content blocks completed out of order",
                    ));
                }
                self.last_streamed_tool_index = Some(index);
                let call = buffer.into_model_tool_call()?;
                self.tool_calls.insert(index, call.clone());
                Ok(vec![ModelEvent::ToolCallRequested { call }])
            }
            AnthropicStreamEvent::MessageDelta { delta, usage } => {
                if let Some(usage) = usage {
                    self.usage.apply(usage);
                }
                if let Some(reason) = delta.stop_reason {
                    self.finish_reason = Some(parse_stop_reason(&reason)?);
                }
                Ok(Vec::new())
            }
            AnthropicStreamEvent::MessageStop => {
                if !self.tool_buffers.is_empty() {
                    return Err(AnthropicProviderError::protocol(
                        "Anthropic message stopped with unfinished tool input",
                    ));
                }
                let finish_reason = self.finish_reason.ok_or_else(|| {
                    AnthropicProviderError::protocol(
                        "Anthropic message_stop arrived before a stop reason",
                    )
                })?;
                for (index, (text, signature)) in std::mem::take(&mut self.thinking_buffers) {
                    self.reasoning_replay.insert(
                        index,
                        ReasoningReplayBlock::SignedThinking { text, signature },
                    );
                }
                let mut outputs = Vec::new();
                if !self.aggregate_text.is_empty() {
                    outputs.push(ModelOutput::text(&self.aggregate_text));
                }
                outputs.extend(
                    self.tool_calls
                        .values()
                        .cloned()
                        .map(ModelOutput::tool_call),
                );
                self.completed = true;
                Ok(vec![ModelEvent::Completed {
                    response: ModelResponse::new(
                        outputs,
                        finish_reason,
                        Some(self.usage.finish()?),
                    )
                    .with_reasoning(Some(self.aggregate_reasoning.clone()))
                    .with_reasoning_replay(self.reasoning_replay.values().cloned().collect()),
                }])
            }
            AnthropicStreamEvent::Error { error } => {
                let mut message = format!(
                    "Anthropic stream returned error type {}",
                    error.kind.as_deref().unwrap_or("unknown")
                );
                if let Some(server_message) = error
                    .message
                    .as_deref()
                    .and_then(bounded_stream_error_message)
                {
                    message.push_str(&format!(" (server error: {server_message})"));
                }
                let retry_after = extract_anthropic_frame_retry_after(raw_data);
                Err(classify_anthropic_stream_error(
                    error.kind.as_deref(),
                    message,
                    retry_after,
                ))
            }
            AnthropicStreamEvent::Ping | AnthropicStreamEvent::Other => Ok(Vec::new()),
        }
    }
}

struct AnthropicToolBuffer {
    id: String,
    name: String,
    input: String,
}

impl AnthropicToolBuffer {
    fn into_model_tool_call(self) -> Result<ModelToolCall, AnthropicProviderError> {
        let raw_input = if self.input.is_empty() {
            "{}"
        } else {
            &self.input
        };
        let input = serde_json::from_str::<serde_json::Value>(raw_input).map_err(|error| {
            AnthropicProviderError::invalid_tool_call(format!(
                "Anthropic tool input is not valid JSON: {error}"
            ))
        })?;
        Ok(ModelToolCall::new(
            ModelToolCallId::new(&self.id).map_err(|error| {
                AnthropicProviderError::protocol(format!(
                    "Anthropic tool call id is invalid: {error}"
                ))
            })?,
            ToolName::new(&self.name).map_err(|error| {
                AnthropicProviderError::protocol(format!("Anthropic tool name is invalid: {error}"))
            })?,
            ToolArguments::try_from(input).map_err(|error| {
                AnthropicProviderError::invalid_tool_call(format!(
                    "Anthropic tool input must be an object: {error}"
                ))
            })?,
        ))
    }
}

#[derive(Default)]
struct UsageAccumulator {
    input_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    output_tokens: u64,
}

impl UsageAccumulator {
    fn apply(&mut self, usage: AnthropicUsage) {
        if let Some(value) = usage.input_tokens {
            self.input_tokens = value;
        }
        if let Some(value) = usage.cache_creation_input_tokens {
            self.cache_creation_input_tokens = value;
        }
        if let Some(value) = usage.cache_read_input_tokens {
            self.cache_read_input_tokens = value;
        }
        if let Some(value) = usage.output_tokens {
            self.output_tokens = value;
        }
    }

    fn finish(&self) -> Result<Usage, AnthropicProviderError> {
        let input_tokens = self
            .input_tokens
            .checked_add(self.cache_creation_input_tokens)
            .and_then(|total| total.checked_add(self.cache_read_input_tokens))
            .ok_or_else(|| AnthropicProviderError::protocol("input token count overflowed"))?;
        let total_tokens = input_tokens
            .checked_add(self.output_tokens)
            .ok_or_else(|| AnthropicProviderError::protocol("total token count overflowed"))?;
        Ok(Usage::with_details(
            input_tokens,
            (self.cache_read_input_tokens > 0).then_some(self.cache_read_input_tokens),
            self.output_tokens,
            None,
            total_tokens,
        )
        .with_cache_creation_input_tokens(
            (self.cache_creation_input_tokens > 0).then_some(self.cache_creation_input_tokens),
        ))
    }
}

fn parse_stop_reason(reason: &str) -> Result<FinishReason, AnthropicProviderError> {
    match reason {
        "end_turn" | "stop_sequence" => Ok(FinishReason::Stop),
        "tool_use" => Ok(FinishReason::ToolCalls),
        "max_tokens" | "model_context_window_exceeded" => Ok(FinishReason::Length),
        "refusal" => Ok(FinishReason::Blocked),
        "pause_turn" => Ok(FinishReason::Error),
        other => Err(AnthropicProviderError::protocol(format!(
            "unsupported Anthropic stop reason `{other}`"
        ))),
    }
}

fn unexpected_sse_line(line: &str) -> AnthropicProviderError {
    let compact = line
        .chars()
        .filter(|character| !character.is_control())
        .take(120)
        .collect::<String>();
    AnthropicProviderError::protocol(format!(
        "unexpected Anthropic stream line {compact:?}; expected an SSE `data:` field"
    ))
}

pub(crate) fn is_anthropic_context_length_message(msg_lower: &str) -> bool {
    msg_lower.contains("prompt is too long") || msg_lower.contains("too many tokens")
}

fn classify_anthropic_stream_error(
    error_kind: Option<&str>,
    message: String,
    retry_after: Option<Duration>,
) -> AnthropicProviderError {
    let kind = match error_kind {
        Some("overloaded_error" | "api_error" | "timeout_error") => ProviderErrorKind::Unavailable,
        Some("rate_limit_error") => ProviderErrorKind::RateLimited,
        Some("quota_exceeded" | "usage_limit_reached" | "usage_limit_exceeded") => {
            ProviderErrorKind::QuotaExceeded
        }
        Some("authentication_error" | "permission_error") => ProviderErrorKind::Authentication,
        Some("request_too_large") => ProviderErrorKind::PayloadTooLarge,
        Some("invalid_request_error")
            if is_anthropic_context_length_message(&message.to_ascii_lowercase()) =>
        {
            ProviderErrorKind::ContextLengthExceeded
        }
        Some("invalid_request_error" | "not_found_error") => ProviderErrorKind::InvalidRequest,
        _ => ProviderErrorKind::Protocol,
    };
    AnthropicProviderError::provider_with_retry_after(kind, message, retry_after)
}

fn extract_anthropic_frame_retry_after(raw_data: &str) -> Option<Duration> {
    let value = serde_json::from_str::<serde_json::Value>(raw_data).ok()?;
    extract_retry_after_from_json_value(&value)
}

fn bounded_stream_error_message(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    if [
        "sk-",
        "rk-",
        "bearer ",
        "api_key",
        "apikey",
        "access_token",
        "password",
        "secret",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return None;
    }

    let sanitized: String = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let message = sanitized.trim();
    (!message.is_empty()).then(|| message.chars().take(1_024).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use merry_llm::{ModelError, ProviderErrorKind};

    #[test]
    fn parses_text_tool_use_partial_json_usage_and_completion() {
        let lines = [
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":3,"output_tokens":0}}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Checking"}}"#,
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"search","input":{}}}"#,
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"notes\"}"}}"#,
            r#"data: {"type":"content_block_stop","index":1}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
            r#"data: {"type":"message_stop"}"#,
        ];
        let mut parser = AnthropicStreamParser::new();
        let mut events = Vec::new();
        for line in lines {
            events.extend(parser.parse_sse_line(line).expect("line should parse"));
        }
        parser.finish().expect("stream should complete");
        assert!(matches!(events[0], ModelEvent::OutputTextDelta { .. }));
        assert!(matches!(events[1], ModelEvent::ToolCallRequested { .. }));
        let completed = match &events[2] {
            ModelEvent::Completed { response } => response,
            _ => panic!("completion expected"),
        };
        assert_eq!(completed.finish_reason(), FinishReason::ToolCalls);
        let usage = completed.usage().expect("usage");
        assert_eq!(usage.input_tokens, 13);
        assert_eq!(usage.cached_input_tokens(), Some(3));
        assert_eq!(usage.cache_creation_input_tokens(), None);
        assert_eq!(usage.total_tokens, 18);
    }

    #[test]
    fn anthropic_parse_preserves_cache_creation_tokens() {
        let lines = [
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":100,"cache_creation_input_tokens":800,"cache_read_input_tokens":200,"output_tokens":0}}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Ok"}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":50}}"#,
            r#"data: {"type":"message_stop"}"#,
        ];
        let mut parser = AnthropicStreamParser::new();
        let mut events = Vec::new();
        for line in lines {
            events.extend(parser.parse_sse_line(line).expect("line should parse"));
        }
        parser.finish().expect("stream should complete");
        let completed = events
            .iter()
            .find_map(|event| match event {
                ModelEvent::Completed { response } => Some(response),
                _ => None,
            })
            .expect("completion expected");
        let usage = completed.usage().expect("usage");
        assert_eq!(usage.input_tokens, 1100);
        assert_eq!(usage.cached_input_tokens(), Some(200));
        assert_eq!(usage.cache_creation_input_tokens(), Some(800));
        assert_eq!(usage.output_tokens, 50);
        assert_eq!(usage.total_tokens, 1150);
    }

    #[test]
    fn parses_tool_use_with_empty_input_object() {
        let lines = [
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":0}}}"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_empty","name":"list_items","input":{}}}"#,
            r#"data: {"type":"content_block_stop","index":0}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}"#,
            r#"data: {"type":"message_stop"}"#,
        ];
        let mut parser = AnthropicStreamParser::new();
        let mut events = Vec::new();
        for line in lines {
            events.extend(parser.parse_sse_line(line).expect("line should parse"));
        }

        let call = events.iter().find_map(|event| match event {
            ModelEvent::ToolCallRequested { call } => Some(call),
            _ => None,
        });
        let call = call.expect("tool call should be emitted");
        assert!(call.arguments().as_object().is_empty());
        parser.finish().expect("stream should complete");
    }

    #[test]
    fn malformed_tool_input_is_classified_as_invalid_tool_call() {
        let error = AnthropicToolBuffer {
            id: "toolu_bad".to_owned(),
            name: "search".to_owned(),
            input: "[".to_owned(),
        }
        .into_model_tool_call()
        .expect_err("malformed tool input should fail");

        assert_eq!(
            ModelError::from(error).kind(),
            ProviderErrorKind::InvalidToolCall
        );
    }

    #[test]
    fn stream_error_preserves_safe_server_message() {
        let mut parser = AnthropicStreamParser::new();
        let error = parser
            .parse_sse_line(
                r#"data: {"type":"error","error":{"type":"invalid_request_error","message":"messages.0.content is invalid"}}"#,
            )
            .expect_err("provider stream error should be surfaced");

        let message = ModelError::from(error).message().to_owned();
        assert!(message.contains("invalid_request_error"));
        assert!(message.contains("server error: messages.0.content is invalid"));
    }

    #[test]
    fn premature_eof_and_sse_error_events_classify_retryability_accurately() {
        let mut parser = AnthropicStreamParser::new();
        parser
            .parse_sse_line(r#"data: {"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":0}}}"#)
            .expect("message_start");
        let eof_error = ModelError::from(parser.finish().expect_err("premature EOF must fail"));
        assert_eq!(eof_error.kind(), ProviderErrorKind::Unavailable);

        for (line, expected_kind) in [
            (
                r#"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                ProviderErrorKind::Unavailable,
            ),
            (
                r#"data: {"type":"error","error":{"type":"api_error","message":"Internal error"}}"#,
                ProviderErrorKind::Unavailable,
            ),
            (
                r#"data: {"type":"error","error":{"type":"rate_limit_error","message":"Too many requests"}}"#,
                ProviderErrorKind::RateLimited,
            ),
            (
                r#"data: {"type":"error","error":{"type":"authentication_error","message":"Invalid key"}}"#,
                ProviderErrorKind::Authentication,
            ),
            (
                r#"data: {"type":"error","error":{"type":"invalid_request_error","message":"Bad field"}}"#,
                ProviderErrorKind::InvalidRequest,
            ),
            (
                r#"data: {"type":"error","error":{"type":"unexpected_vendor_error","message":"Weird"}}"#,
                ProviderErrorKind::Protocol,
            ),
        ] {
            let mut parser = AnthropicStreamParser::new();
            let error = ModelError::from(
                parser
                    .parse_sse_line(line)
                    .expect_err("SSE error event must fail"),
            );
            assert_eq!(error.kind(), expected_kind, "for line: {line}");
        }
    }
}
