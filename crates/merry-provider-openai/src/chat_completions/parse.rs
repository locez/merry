use super::wire::{ChatChunk, ChatStreamError, ChatUsage};
use crate::{
    OpenAiProviderError,
    image::{finish_output_media, push_b64_chunk},
    siwc_error::openai_error_kind_from_metadata,
};
use merry_core::{MediaKind, ToolName};
use merry_llm::{
    FinishReason, ModelEvent, ModelMedia, ModelOutput, ModelOutputProgress, ModelResponse,
    ModelToolCall, ModelToolCallId, OutputProgressTracker, ProviderErrorKind, StreamOutputKind,
    ToolArguments, Usage,
    provider_support::{
        bounded_provider_error_message, bounded_provider_metadata, classify_http_status_code,
        extract_retry_after_from_json_value,
    },
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct ChatStreamParser {
    aggregate_text: String,
    aggregate_reasoning: String,
    tool_buffers: BTreeMap<u64, ChatToolBuffer>,
    tool_calls: Vec<ModelToolCall>,
    audio_b64: Vec<u8>,
    audio_bytes: Vec<u8>,
    audio_format: Option<String>,
    media: Vec<ModelMedia>,
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
    completed: bool,
    output: OutputProgressTracker,
}

impl ChatStreamParser {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn parse_sse_line(
        &mut self,
        raw_line: &str,
    ) -> Result<Vec<ModelEvent>, OpenAiProviderError> {
        self.parse_sse_line_at(raw_line, Instant::now())
    }

    pub(crate) fn output_progress(&self) -> Option<ModelOutputProgress> {
        self.output.snapshot()
    }

    pub(crate) fn parse_sse_line_at(
        &mut self,
        raw_line: &str,
        received_at: Instant,
    ) -> Result<Vec<ModelEvent>, OpenAiProviderError> {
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
        let data = value.strip_prefix(' ').unwrap_or(value);
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if self.completed {
            return Err(OpenAiProviderError::protocol(
                "Chat Completions stream emitted data after [DONE]",
            ));
        }
        if data == "[DONE]" {
            let response = self.completed_response()?;
            self.completed = true;
            return Ok(vec![ModelEvent::Completed { response }]);
        }

        let chunk: ChatChunk = serde_json::from_str(data).map_err(|error| {
            OpenAiProviderError::protocol(format!(
                "failed to parse Chat Completions stream chunk: {error}"
            ))
        })?;
        if let Some(error) = chunk.error {
            let retry_after = serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|value| extract_retry_after_from_json_value(&value));
            return Err(chat_stream_error(error, retry_after));
        }
        self.parse_chunk(chunk, received_at)
    }

    pub(crate) fn finish(&self) -> Result<(), OpenAiProviderError> {
        if self.completed {
            Ok(())
        } else {
            Err(OpenAiProviderError::provider(
                ProviderErrorKind::Unavailable,
                "Chat Completions stream ended before [DONE]",
            ))
        }
    }

    fn parse_chunk(
        &mut self,
        chunk: ChatChunk,
        received_at: Instant,
    ) -> Result<Vec<ModelEvent>, OpenAiProviderError> {
        if chunk.choices.len() > 1 {
            return Err(OpenAiProviderError::protocol(
                "Chat Completions stream returned multiple choices",
            ));
        }
        if let Some(usage) = chunk.usage {
            self.usage = Some(usage_from_wire(usage)?);
        }
        let Some(choice) = chunk.choices.into_iter().next() else {
            return Ok(Vec::new());
        };
        if choice.index != 0 {
            return Err(OpenAiProviderError::protocol(format!(
                "Chat Completions stream returned unsupported choice index {}",
                choice.index
            )));
        }

        let mut events = Vec::new();
        if let Some(reasoning) = choice
            .delta
            .reasoning_content
            .filter(|text| !text.is_empty())
            .or(choice.delta.reasoning)
            .filter(|text| !text.is_empty())
        {
            self.output
                .observe(StreamOutputKind::Reasoning, &reasoning, received_at);
            self.aggregate_reasoning.push_str(&reasoning);
            events.push(ModelEvent::ReasoningTextDelta { delta: reasoning });
        }
        let audio = choice.delta.audio;
        let transcript = audio.as_ref().and_then(|delta| delta.transcript.as_deref());
        for text in [choice.delta.content.as_deref(), transcript]
            .into_iter()
            .flatten()
            .filter(|text| !text.is_empty())
        {
            self.output
                .observe(StreamOutputKind::Content, text, received_at);
            self.aggregate_text.push_str(text);
            events.push(ModelEvent::OutputTextDelta { delta: text.into() });
        }
        if let Some(audio_delta) = audio {
            if let Some(format) = audio_delta.format.filter(|s| !s.trim().is_empty()) {
                self.audio_format = Some(format);
            }
            if let Some(chunk) = audio_delta.data {
                push_b64_chunk(&mut self.audio_b64, &mut self.audio_bytes, &chunk)?;
            }
        }
        for delta in choice.delta.tool_calls {
            if let Some(function) = delta.function.as_ref() {
                for fragment in [function.name.as_deref(), function.arguments.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    self.output
                        .observe(StreamOutputKind::Content, fragment, received_at);
                }
            }
            self.tool_buffers
                .entry(delta.index)
                .or_default()
                .merge(delta.id, delta.function)?;
        }

        if let Some(reason) = choice.finish_reason {
            if self.finish_reason.is_some() {
                return Err(OpenAiProviderError::protocol(
                    "Chat Completions stream returned more than one finish reason",
                ));
            }
            let reason = parse_finish_reason(&reason)?;
            if reason == FinishReason::ToolCalls {
                for (_, buffer) in std::mem::take(&mut self.tool_buffers) {
                    let call = buffer.into_model_tool_call()?;
                    events.push(ModelEvent::ToolCallRequested { call: call.clone() });
                    self.tool_calls.push(call);
                }
                if self.tool_calls.is_empty() {
                    return Err(OpenAiProviderError::protocol(
                        "Chat Completions finished with tool_calls but emitted no calls",
                    ));
                }
            } else if !self.tool_buffers.is_empty() {
                return Err(OpenAiProviderError::protocol(
                    "Chat Completions finished without tool_calls but left tool deltas pending",
                ));
            }
            if !self.audio_b64.is_empty() || !self.audio_bytes.is_empty() {
                if !self.audio_b64.is_empty() {
                    return Err(OpenAiProviderError::protocol("invalid base64 length"));
                }
                let fmt = self.audio_format.as_deref();
                let bytes = std::mem::take(&mut self.audio_bytes);
                let idx = self.media.len() + 1;
                let media = finish_output_media(fmt, MediaKind::Audio, idx, bytes, "")?;
                self.media.push(media.clone());
                events.push(ModelEvent::OutputMedia { media });
            }
            self.finish_reason = Some(reason);
        }

        Ok(events)
    }

    fn completed_response(&self) -> Result<ModelResponse, OpenAiProviderError> {
        let finish_reason = self.finish_reason.ok_or_else(|| {
            OpenAiProviderError::protocol("Chat Completions [DONE] arrived before a finish reason")
        })?;
        if !self.tool_buffers.is_empty() {
            return Err(OpenAiProviderError::protocol(
                "Chat Completions [DONE] arrived with unfinished tool calls",
            ));
        }

        let mut outputs = Vec::new();
        if !self.aggregate_text.is_empty() {
            outputs.push(ModelOutput::text(&self.aggregate_text));
        }
        outputs.extend(self.media.iter().cloned().map(ModelOutput::media));
        outputs.extend(self.tool_calls.iter().cloned().map(ModelOutput::tool_call));
        Ok(
            ModelResponse::new(outputs, finish_reason, self.usage).with_reasoning(
                (!self.aggregate_reasoning.trim().is_empty())
                    .then(|| self.aggregate_reasoning.clone()),
            ),
        )
    }
}

#[derive(Default)]
struct ChatToolBuffer {
    id: Option<String>,
    name: String,
    arguments: String,
}

impl ChatToolBuffer {
    fn merge(
        &mut self,
        id: Option<String>,
        function: Option<super::wire::ChatToolCallFunctionDelta>,
    ) -> Result<(), OpenAiProviderError> {
        if let Some(id) = id {
            match &self.id {
                Some(existing) if existing != &id => {
                    return Err(OpenAiProviderError::protocol(
                        "Chat Completions changed a tool call id mid-stream",
                    ));
                }
                Some(_) => {}
                None => self.id = Some(id),
            }
        }
        if let Some(function) = function {
            if let Some(name) = function.name {
                self.name.push_str(&name);
            }
            if let Some(arguments) = function.arguments {
                self.arguments.push_str(&arguments);
            }
        }
        Ok(())
    }

    fn into_model_tool_call(self) -> Result<ModelToolCall, OpenAiProviderError> {
        let id = self.id.ok_or_else(|| {
            OpenAiProviderError::protocol("Chat Completions tool call is missing id")
        })?;
        if self.name.is_empty() {
            return Err(OpenAiProviderError::protocol(
                "Chat Completions tool call is missing function name",
            ));
        }
        let raw_arguments = if self.arguments.is_empty() {
            "{}"
        } else {
            &self.arguments
        };
        let arguments =
            crate::tool_arguments::parse_tool_arguments(raw_arguments).map_err(|error| {
                OpenAiProviderError::invalid_tool_call(format!(
                    "Chat Completions tool arguments are not valid JSON: {error}"
                ))
            })?;
        Ok(ModelToolCall::new(
            ModelToolCallId::new(&id).map_err(|error| {
                OpenAiProviderError::protocol(format!(
                    "Chat Completions tool call id is invalid: {error}"
                ))
            })?,
            ToolName::new(&self.name).map_err(|error| {
                OpenAiProviderError::protocol(format!(
                    "Chat Completions tool name is invalid: {error}"
                ))
            })?,
            ToolArguments::try_from(arguments).map_err(|error| {
                OpenAiProviderError::invalid_tool_call(format!(
                    "Chat Completions tool arguments are invalid: {error}"
                ))
            })?,
        ))
    }
}

fn parse_finish_reason(reason: &str) -> Result<FinishReason, OpenAiProviderError> {
    match reason {
        "stop" => Ok(FinishReason::Stop),
        "tool_calls" => Ok(FinishReason::ToolCalls),
        "length" => Ok(FinishReason::Length),
        "content_filter" => Ok(FinishReason::Blocked),
        other => Err(OpenAiProviderError::protocol(format!(
            "unsupported Chat Completions finish reason `{other}`"
        ))),
    }
}

fn usage_from_wire(usage: ChatUsage) -> Result<Usage, OpenAiProviderError> {
    let total = usage.total_tokens.unwrap_or(
        usage
            .prompt_tokens
            .checked_add(usage.completion_tokens)
            .ok_or_else(|| OpenAiProviderError::protocol("usage total token count overflowed"))?,
    );
    Ok(Usage::with_details(
        usage.prompt_tokens,
        usage
            .prompt_tokens_details
            .and_then(|details| details.cached_tokens),
        usage.completion_tokens,
        usage
            .completion_tokens_details
            .and_then(|details| details.reasoning_tokens),
        total,
    ))
}

fn unexpected_sse_line(line: &str) -> OpenAiProviderError {
    let compact = line
        .chars()
        .filter(|character| !character.is_control())
        .take(120)
        .collect::<String>();
    OpenAiProviderError::protocol(format!(
        "unexpected Chat Completions stream line {compact:?}; expected an SSE `data:` field"
    ))
}

fn chat_stream_error(error: ChatStreamError, retry_after: Option<Duration>) -> OpenAiProviderError {
    let numeric_status = error
        .code
        .as_ref()
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u16::try_from(value).ok());
    let string_code = error
        .code
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .and_then(bounded_provider_metadata);
    let error_type = error
        .error_type
        .as_deref()
        .and_then(bounded_provider_metadata);
    let kind = openai_error_kind_from_metadata(
        string_code.as_deref(),
        error_type.as_deref(),
        error.message.as_deref(),
    )
    .or_else(|| numeric_status.map(classify_http_status_code))
    .unwrap_or(ProviderErrorKind::Protocol);

    let label = string_code
        .or_else(|| numeric_status.map(|code| code.to_string()))
        .or(error_type)
        .unwrap_or_else(|| "unknown".to_owned());
    let detail = error
        .message
        .as_deref()
        .and_then(bounded_provider_error_message)
        .unwrap_or_else(|| "provider returned stream error".to_owned());
    let message = format!("Chat Completions stream error {label}: {detail}");
    OpenAiProviderError::provider_with_retry_after(kind, message, retry_after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn parse_chat_events(lines: &[&str]) -> Result<Vec<ModelEvent>, OpenAiProviderError> {
        let (mut parser, mut events) = (ChatStreamParser::new(), Vec::new());
        for raw in lines {
            events.extend(parser.parse_sse_line(raw)?);
        }
        parser.finish()?;
        Ok(events)
    }

    #[test]
    fn parses_interleaved_tool_calls_and_usage_in_call_order() {
        let lines = [
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call-2","function":{"name":"search","arguments":"{\"query\":\"b\"}"}},{"index":0,"id":"call-1","function":{"name":"search","arguments":"{\"query\":\"a\"}"}}]},"finish_reason":null}],"usage":null}"#,
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":null}"#,
            r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
            "data: [DONE]",
        ];
        let events = parse_chat_events(&lines).expect("stream should finish");

        let ids = events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::ToolCallRequested { call } => Some(call.id().as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, ["call-1", "call-2"]);
        let completed = events
            .iter()
            .find_map(|event| match event {
                ModelEvent::Completed { response } => Some(response),
                _ => None,
            })
            .expect("completion should be emitted");
        assert_eq!(completed.finish_reason(), FinishReason::ToolCalls);
        assert_eq!(completed.usage().expect("usage").total_tokens, 15);
    }

    #[test]
    fn aggregates_reasoning_for_continuation_replay() {
        let lines = [
            r#"data: {"choices":[{"index":0,"delta":{"reasoning_content":"Inspect "},"finish_reason":null}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{"reasoning_content":"the notes."},"finish_reason":null}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call-1","function":{"name":"search_notes","arguments":"{\"query\":\"a\"}"}}]},"finish_reason":null}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]",
        ];
        let events = parse_chat_events(&lines).expect("stream should finish");

        let completed = events
            .iter()
            .find_map(|event| match event {
                ModelEvent::Completed { response } => Some(response),
                _ => None,
            })
            .expect("completion should be emitted");
        assert_eq!(completed.reasoning(), Some("Inspect the notes."));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ModelEvent::ReasoningTextDelta { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn recovers_literal_controls_in_nested_tool_arguments() {
        let lines = [
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-control-chars\",\"function\":{\"name\":\"run_process\",\"arguments\":\"{\\\"command\\\":\\\"printf 'line one\\nline two\\tvalue'\\\"}\"}}]},\"finish_reason\":null}],\"usage\":null}",
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":null}"#,
            "data: [DONE]",
        ];
        let events = parse_chat_events(&lines).expect("nested controls should recover");
        let call = events
            .iter()
            .find_map(|event| match event {
                ModelEvent::ToolCallRequested { call } => Some(call),
                _ => None,
            })
            .expect("expected a tool call event");
        assert_eq!(
            call.arguments().as_object().get("command"),
            Some(&Value::String(
                "printf 'line one\nline two\tvalue'".to_owned()
            ))
        );
    }

    #[test]
    fn parses_tool_call_without_argument_fragments_as_empty_object() {
        let lines = [
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call-empty","function":{"name":"list_items"}}]},"finish_reason":null}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]",
        ];
        let events = parse_chat_events(&lines).expect("stream should finish");
        let call = events.iter().find_map(|event| match event {
            ModelEvent::ToolCallRequested { call } => Some(call),
            _ => None,
        });
        assert!(
            call.expect("tool call should be emitted")
                .arguments()
                .as_object()
                .is_empty()
        );
    }

    #[test]
    fn treats_null_delta_and_arrays_as_empty() {
        let lines = [
            r#"data: {"choices":null,"usage":null}"#,
            r#"data: {"choices":[{"index":0,"delta":null,"finish_reason":null}],"usage":null}"#,
            r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","content":"done","tool_calls":null},"finish_reason":"stop"}],"usage":null}"#,
            "data: [DONE]",
        ];
        let events = parse_chat_events(&lines).expect("stream should finish");
        let completed = events
            .iter()
            .find_map(|event| match event {
                ModelEvent::Completed { response } => Some(response),
                _ => None,
            })
            .expect("completion should be emitted");
        assert_eq!(completed.finish_reason(), FinishReason::Stop);
        assert!(events.iter().any(|event| matches!(
            event,
            ModelEvent::OutputTextDelta { delta } if delta == "done"
        )));
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, ModelEvent::ToolCallRequested { .. }))
        );
    }

    #[test]
    fn premature_eof_and_stream_error_frames_classify_retryability_accurately() {
        let mut parser = ChatStreamParser::new();
        parser
            .parse_sse_line(r#"data: {"choices":[{"index":0,"delta":{"content":"hi"}}]}"#)
            .expect("partial delta");
        let eof_error: merry_llm::ModelError = parser
            .finish()
            .expect_err("premature EOF must error")
            .into();
        assert_eq!(eof_error.kind(), ProviderErrorKind::Unavailable);

        for (line, expected_kind, expected_retry_after) in [
            (
                r#"data: {"error":{"code":503,"message":"upstream overloaded"}}"#,
                ProviderErrorKind::Unavailable,
                None,
            ),
            (
                r#"data: {"error":{"code":"rate_limit_exceeded","message":"slow down","retry_after":12}}"#,
                ProviderErrorKind::RateLimited,
                Some(Duration::from_secs(12)),
            ),
            (
                r#"data: {"error":{"code":"insufficient_quota","message":"quota exhausted","resets_in_seconds":900}}"#,
                ProviderErrorKind::QuotaExceeded,
                Some(Duration::from_secs(900)),
            ),
            (
                r#"data: {"error":{"type":"unknown_stream_fault","message":"weird"}}"#,
                ProviderErrorKind::Protocol,
                None,
            ),
        ] {
            let mut parser = ChatStreamParser::new();
            let error: merry_llm::ModelError = parser
                .parse_sse_line(line)
                .expect_err("stream error frame must fail")
                .into();
            assert_eq!(error.kind(), expected_kind, "for line: {line}");
            assert_eq!(
                error.retry_after(),
                expected_retry_after,
                "for line: {line}"
            );
        }
    }

    #[test]
    fn parses_chunked_delta_audio_pcm16_fallback_and_rejects_malformed_or_oversized() {
        let line = |body: &str| {
            format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"audio\":{{{body}}}}},\"finish_reason\":null}}]}}"
            )
        };
        let stop = r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        let c1 = line(r#""data":"UklGRg==","transcript":"Hi ""#);
        let c2 = line(r#""data":"BAAAAFdBVkU=","transcript":"there""#);
        let wav = parse_chat_events(&[&c1, &c2, stop, "data: [DONE]"]).expect("WAV parses");
        assert!(matches!(&wav[2], ModelEvent::OutputMedia { media }
            if media.mime_type.as_str() == "audio/wav"
            && matches!(&media.source, merry_llm::ModelMediaSource::InlineBytes { bytes }
                if bytes.as_ref() == b"RIFF\x04\0\0\0WAVE")));
        assert!(matches!(&wav[3], ModelEvent::Completed { response }
            if response.output_media().count() == 1
            && response.outputs().iter().any(|o| matches!(o, ModelOutput::Text { text } if text == "Hi there"))));
        // OpenAI stream:true omits audio.format and emits raw PCM16 without a WAV header.
        let pcm =
            parse_chat_events(&[&line(r#""data":"AQIDBA==""#), stop, "data: [DONE]"]).unwrap();
        assert!(
            matches!(&pcm[0], ModelEvent::OutputMedia { media } if media.mime_type.as_str() == "audio/pcm")
        );
        let bad_utf8 = line("\"data\":\"AAA\u{00e9}\"");
        let bad_wav = line(r#""data":"AQIDBA==","format":"wav""#);
        let big = line(&format!("\"data\":\"{}\"", "A".repeat(15_000_000)));
        for (seq, expected) in [
            (vec![bad_utf8.as_str()], "non-ASCII"),
            (vec![bad_wav.as_str(), stop], "magic"),
            (vec![big.as_str(), big.as_str()], "20 MiB"),
        ] {
            let err = parse_chat_events(&seq).expect_err("invalid audio stream must fail");
            assert!(err.to_string().contains(expected), "got {err}");
        }
    }
}
