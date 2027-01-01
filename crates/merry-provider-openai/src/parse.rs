//! Streaming event parsing into Merry-owned model types.

use crate::{
    OpenAiProviderError,
    image::finish_output_media,
    siwc_error::{format_stream_error_message, openai_error_kind_from_metadata},
    wire::{
        ResponsesIncompleteDetails, ResponsesReasoningSummaryItem, ResponsesResponse,
        ResponsesStreamEvent, ResponsesStreamOutputItem, ResponsesUsage,
    },
};
use merry_core::{MediaKind, ToolName};
use merry_llm::{
    FinishDetail, FinishReason, ModelEvent, ModelMedia, ModelOutput, ModelOutputProgress,
    ModelResponse, ModelToolCall, ModelToolCallId, OutputProgressTracker, ProviderErrorKind,
    ReasoningReplayBlock, StreamOutputKind, ToolArguments, Usage,
    provider_support::{bounded_provider_metadata, extract_retry_after_from_json_value},
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const OPENAI_COMPATIBLE_HEARTBEAT_EVENT: &str = "ping";

fn reasoning_delta_event(delta: String) -> Vec<ModelEvent> {
    if delta.is_empty() {
        Vec::new()
    } else {
        vec![ModelEvent::ReasoningTextDelta { delta }]
    }
}

#[derive(Default)]
pub(crate) struct ResponsesStreamParser {
    aggregate_text: String,
    aggregate_reasoning: String,
    aggregate_reasoning_summary: String,
    reasoning_replay: Vec<ReasoningReplayBlock>,
    tool_call_buffers: BTreeMap<u64, StreamToolCallBuffer>,
    tool_calls: Vec<ModelToolCall>,
    media: Vec<ModelMedia>,
    completed: bool,
    output: OutputProgressTracker,
    saw_reasoning: bool,
    saw_reasoning_summary_delta: bool,
}

impl ResponsesStreamParser {
    pub(crate) fn new() -> Self {
        Self::default()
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
            if is_ignorable_sse_field(field) {
                return Ok(Vec::new());
            }
            return Err(unexpected_sse_line(line));
        }

        let data = value.strip_prefix(' ').unwrap_or(value);
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if data == "[DONE]" {
            tracing::debug!(
                event_type = "[DONE]",
                data_byte_length = data.len(),
                parser_completed = self.completed,
                "openai Responses stream sentinel received"
            );
            return Ok(Vec::new());
        }
        let metadata = responses_stream_event_metadata(data);
        if self.completed {
            if is_ignorable_post_completion_event(metadata.event_type) {
                tracing::debug!(
                    event_type = metadata.event_type.unwrap_or("<missing-or-invalid>"),
                    sequence_number = ?metadata.sequence_number,
                    data_byte_length = data.len(),
                    parser_completed = self.completed,
                    "openai Responses compatibility heartbeat ignored after response.completed"
                );
                return Ok(Vec::new());
            }

            tracing::warn!(
                event_type = metadata.event_type.unwrap_or("<missing-or-invalid>"),
                sequence_number = ?metadata.sequence_number,
                data_byte_length = data.len(),
                parser_completed = self.completed,
                "openai Responses stream emitted an event after response.completed"
            );
            return Err(OpenAiProviderError::protocol(
                "stream emitted an event after completion",
            ));
        }

        let event: ResponsesStreamEvent = serde_json::from_str(data).map_err(|error| {
            tracing::warn!(
                event_type = metadata.event_type.unwrap_or("<missing-or-invalid>"),
                sequence_number = ?metadata.sequence_number,
                data_byte_length = data.len(),
                "openai Responses stream event JSON rejected"
            );
            OpenAiProviderError::protocol(format!(
                "failed to parse Responses stream event: {error}"
            ))
        })?;

        let result = self.parse_event(event, data, received_at);
        tracing::debug!(
            event_type = metadata.event_type.unwrap_or("<missing-or-invalid>"),
            sequence_number = ?metadata.sequence_number,
            data_byte_length = data.len(),
            parser_completed_after = self.completed,
            buffered_tool_call_count = self.tool_call_buffers.len(),
            emitted_tool_call_count = self.tool_calls.len(),
            parse_succeeded = result.is_ok(),
            "openai Responses stream event applied"
        );
        result
    }

    pub(crate) fn finish(&self) -> Result<(), OpenAiProviderError> {
        if self.completed {
            return Ok(());
        }

        Err(OpenAiProviderError::provider(
            ProviderErrorKind::Unavailable,
            "Responses stream ended before response.completed",
        ))
    }

    fn parse_event(
        &mut self,
        event: ResponsesStreamEvent,
        raw_data: &str,
        received_at: Instant,
    ) -> Result<Vec<ModelEvent>, OpenAiProviderError> {
        match event {
            ResponsesStreamEvent::Created | ResponsesStreamEvent::Other => Ok(Vec::new()),
            ResponsesStreamEvent::ReasoningTextDelta { delta } => {
                self.output
                    .observe(StreamOutputKind::Reasoning, &delta, received_at);
                self.saw_reasoning = true;
                if !delta.is_empty() {
                    self.aggregate_reasoning.push_str(&delta);
                }
                Ok(reasoning_delta_event(delta))
            }
            ResponsesStreamEvent::ReasoningSummaryTextDelta { delta } => {
                self.output
                    .observe(StreamOutputKind::ReasoningSummary, &delta, received_at);
                if self.saw_reasoning {
                    Ok(Vec::new())
                } else {
                    if !delta.is_empty() {
                        self.saw_reasoning_summary_delta = true;
                        self.aggregate_reasoning_summary.push_str(&delta);
                    }
                    Ok(reasoning_delta_event(delta))
                }
            }
            ResponsesStreamEvent::OutputTextDelta { delta } => {
                if delta.is_empty() {
                    return Ok(Vec::new());
                }

                self.output
                    .observe(StreamOutputKind::Content, &delta, received_at);
                self.aggregate_text.push_str(&delta);
                Ok(vec![ModelEvent::OutputTextDelta { delta }])
            }
            ResponsesStreamEvent::OutputItemAdded { output_index, item } => {
                self.merge_output_item(output_index, item, received_at)?;
                Ok(Vec::new())
            }
            ResponsesStreamEvent::FunctionCallArgumentsDelta {
                output_index,
                delta,
            } => {
                self.output
                    .observe(StreamOutputKind::Content, &delta, received_at);
                self.tool_call_buffers
                    .entry(output_index)
                    .or_default()
                    .arguments
                    .push_str(&delta);
                Ok(Vec::new())
            }
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                output_index,
                arguments,
            } => {
                let buffer = self.tool_call_buffers.entry(output_index).or_default();
                let unseen = buffer.arguments.is_empty();
                buffer.set_arguments(arguments)?;
                if unseen {
                    self.output
                        .observe(StreamOutputKind::Content, &buffer.arguments, received_at);
                }
                Ok(Vec::new())
            }
            ResponsesStreamEvent::OutputItemDone { output_index, item } => match item {
                ResponsesStreamOutputItem::Reasoning {
                    id,
                    summary,
                    encrypted_content,
                } => {
                    let summary: Vec<String> = summary
                        .into_iter()
                        .filter_map(|p| match p {
                            ResponsesReasoningSummaryItem::SummaryText { text } => {
                                Some(text.into_owned())
                            }
                            ResponsesReasoningSummaryItem::Other => None,
                        })
                        .collect();
                    if !self.saw_reasoning && !self.saw_reasoning_summary_delta {
                        for text in summary.iter().filter(|t| !t.trim().is_empty()) {
                            let buf = &mut self.aggregate_reasoning_summary;
                            if !buf.is_empty() {
                                buf.push_str("\n\n");
                            }
                            buf.push_str(text);
                        }
                    }
                    if let Some(enc) = encrypted_content.filter(|c| !c.trim().is_empty()) {
                        self.reasoning_replay
                            .push(ReasoningReplayBlock::EncryptedReasoning {
                                id: id.filter(|id| !id.trim().is_empty()),
                                summary,
                                encrypted_content: enc,
                            });
                    }
                    Ok(Vec::new())
                }
                ResponsesStreamOutputItem::ImageGenerationCall {
                    result: Some(encoded),
                    output_format,
                } if !encoded.is_empty() => {
                    let fmt = output_format.as_deref();
                    let idx = self.media.len() + 1;
                    let media = finish_output_media(fmt, MediaKind::Image, idx, vec![], &encoded)?;
                    self.media.push(media.clone());
                    Ok(vec![ModelEvent::OutputMedia { media }])
                }
                ResponsesStreamOutputItem::Other
                | ResponsesStreamOutputItem::ImageGenerationCall { .. } => Ok(Vec::new()),
                item @ ResponsesStreamOutputItem::FunctionCall { .. } => {
                    self.merge_output_item(output_index, item, received_at)?;
                    let buffer = self
                        .tool_call_buffers
                        .remove(&output_index)
                        .ok_or_else(|| {
                            OpenAiProviderError::protocol(
                                "completed function call had no buffered item",
                            )
                        })?;
                    let tool_call = buffer.into_model_tool_call()?;
                    self.tool_calls.push(tool_call.clone());
                    Ok(vec![ModelEvent::ToolCallRequested { call: tool_call }])
                }
            },
            ResponsesStreamEvent::Completed { response } => {
                self.parse_terminal_response(response, "completed")
            }
            ResponsesStreamEvent::Incomplete { response } => {
                self.parse_terminal_response(response, "incomplete")
            }
            ResponsesStreamEvent::Failed { response } => {
                if let Some(error) = response.error.as_ref() {
                    let code = error.code.as_deref();
                    let kind = responses_stream_error_kind(code, error.message.as_deref());
                    if kind != ProviderErrorKind::Protocol {
                        let retry_after = extract_responses_frame_retry_after(raw_data);
                        return Err(responses_stream_error(
                            code,
                            error.message.as_deref(),
                            kind,
                            retry_after,
                        ));
                    }
                }
                self.parse_terminal_response(response, "failed")
            }
            ResponsesStreamEvent::Error { code, message } => {
                let kind = responses_stream_error_kind(code.as_deref(), message.as_deref());
                let retry_after = extract_responses_frame_retry_after(raw_data);
                Err(responses_stream_error(
                    code.as_deref(),
                    message.as_deref(),
                    kind,
                    retry_after,
                ))
            }
        }
    }

    fn parse_terminal_response(
        &mut self,
        response: ResponsesResponse,
        fallback_status: &'static str,
    ) -> Result<Vec<ModelEvent>, OpenAiProviderError> {
        self.completed = true;
        Ok(vec![ModelEvent::Completed {
            response: self.completed_response(response, fallback_status)?,
        }])
    }

    fn merge_output_item(
        &mut self,
        output_index: u64,
        item: ResponsesStreamOutputItem,
        received_at: Instant,
    ) -> Result<(), OpenAiProviderError> {
        match item {
            ResponsesStreamOutputItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => {
                let buffer = self.tool_call_buffers.entry(output_index).or_default();
                let unseen_name = buffer.name.is_none();
                let unseen_arguments = buffer.arguments.is_empty();
                buffer.merge(call_id, name, arguments)?;
                if unseen_name && let Some(name) = buffer.name.as_deref() {
                    self.output
                        .observe(StreamOutputKind::Content, name, received_at);
                }
                if unseen_arguments {
                    self.output
                        .observe(StreamOutputKind::Content, &buffer.arguments, received_at);
                }
                Ok(())
            }
            ResponsesStreamOutputItem::ImageGenerationCall { .. }
            | ResponsesStreamOutputItem::Reasoning { .. }
            | ResponsesStreamOutputItem::Other => Ok(()),
        }
    }

    fn completed_response(
        &mut self,
        response: ResponsesResponse,
        fallback_status: &'static str,
    ) -> Result<ModelResponse, OpenAiProviderError> {
        let usage = response.usage.map(usage_from_wire).transpose()?;
        if !self.tool_call_buffers.is_empty() {
            return Err(OpenAiProviderError::protocol(
                "Responses stream completed with unfinished function call",
            ));
        }

        let reasoning = (!self.aggregate_reasoning.trim().is_empty())
            .then(|| self.aggregate_reasoning.clone())
            .or_else(|| {
                (!self.aggregate_reasoning_summary.trim().is_empty())
                    .then(|| self.aggregate_reasoning_summary.clone())
            });
        let (finish_reason, finish_detail) = if !self.tool_calls.is_empty() {
            (FinishReason::ToolCalls, None)
        } else {
            parse_terminal_finish(
                response.status.as_deref().or(Some(fallback_status)),
                response.incomplete_details.as_ref(),
            )?
        };
        Ok(
            ModelResponse::new(self.stream_outputs(), finish_reason, usage)
                .with_finish_detail(finish_detail)
                .with_reasoning(reasoning)
                .with_reasoning_replay(std::mem::take(&mut self.reasoning_replay)),
        )
    }

    fn stream_outputs(&self) -> Vec<ModelOutput> {
        let mut outputs = Vec::new();
        if !self.aggregate_text.is_empty() {
            outputs.push(ModelOutput::text(&self.aggregate_text));
        }
        outputs.extend(self.media.iter().cloned().map(ModelOutput::media));
        outputs.extend(self.tool_calls.iter().cloned().map(ModelOutput::tool_call));
        outputs
    }
}

/// Maps explicit stream error codes (including SIWC and quota codes) to
/// provider-neutral categories.
fn responses_stream_error_kind(code: Option<&str>, message: Option<&str>) -> ProviderErrorKind {
    openai_error_kind_from_metadata(code, None, message).unwrap_or(ProviderErrorKind::Protocol)
}

fn extract_responses_frame_retry_after(raw_data: &str) -> Option<Duration> {
    let value = serde_json::from_str::<Value>(raw_data).ok()?;
    extract_retry_after_from_json_value(&value).or_else(|| {
        value
            .get("response")
            .and_then(extract_retry_after_from_json_value)
    })
}

/// Sanitize provider diagnostics identically for both Responses failure forms.
fn responses_stream_error(
    code: Option<&str>,
    message: Option<&str>,
    kind: ProviderErrorKind,
    retry_after: Option<Duration>,
) -> OpenAiProviderError {
    let bounded_code = code
        .and_then(bounded_provider_metadata)
        .unwrap_or_else(|| "unknown".to_owned());
    let formatted_message = format_stream_error_message(code, message);
    let reason = format!("Responses stream error {bounded_code}: {formatted_message}");
    OpenAiProviderError::provider_with_retry_after(kind, reason, retry_after)
}

#[derive(Debug, Default, Deserialize)]
struct ResponsesStreamEventMetadata<'a> {
    #[serde(rename = "type")]
    event_type: Option<&'a str>,
    #[serde(default)]
    sequence_number: Option<u64>,
}

fn responses_stream_event_metadata(data: &str) -> ResponsesStreamEventMetadata<'_> {
    serde_json::from_str(data).unwrap_or_default()
}

fn is_ignorable_post_completion_event(event_type: Option<&str>) -> bool {
    // Some OpenAI-compatible gateways send a transport heartbeat after the
    // terminal Responses event. It carries no response state, so it is safe
    // to ignore while keeping all other post-completion events strict.
    matches!(event_type, Some(OPENAI_COMPATIBLE_HEARTBEAT_EVENT))
}

fn is_ignorable_sse_field(field: &str) -> bool {
    matches!(field, "event" | "id" | "retry")
}

fn unexpected_sse_line(line: &str) -> OpenAiProviderError {
    OpenAiProviderError::protocol(format!(
        "unexpected Responses stream line {}; expected an SSE `data:` field",
        compact_stream_line(line)
    ))
}

fn compact_stream_line(line: &str) -> String {
    let mut compact = line
        .chars()
        .filter(|character| !character.is_control())
        .take(120)
        .collect::<String>();
    if line.chars().count() > 120 {
        compact.push_str("...");
    }
    format!("{compact:?}")
}

/// Normalizes a terminal Responses status and its `incomplete_details`.
///
/// The Responses API explains an `incomplete` terminal state through
/// `incomplete_details.reason`. The adapter keeps the causes the runtime can
/// report and treats unknown or missing reasons as a plain length stop, so a
/// new provider reason never becomes a protocol failure.
fn parse_terminal_finish(
    status: Option<&str>,
    incomplete_details: Option<&ResponsesIncompleteDetails>,
) -> Result<(FinishReason, Option<FinishDetail>), OpenAiProviderError> {
    match status {
        Some("completed") => Ok((FinishReason::Stop, None)),
        Some("incomplete") => Ok(
            match incomplete_details.and_then(|details| details.reason.as_deref()) {
                Some("max_output_tokens") => {
                    (FinishReason::Length, Some(FinishDetail::MaxOutputTokens))
                }
                Some("content_filter") => {
                    (FinishReason::Blocked, Some(FinishDetail::ContentFilter))
                }
                _ => (FinishReason::Length, None),
            },
        ),
        Some("failed") => Ok((FinishReason::Error, None)),
        Some(other) => Err(OpenAiProviderError::protocol(format!(
            "unsupported Responses status `{other}`"
        ))),
        None => Ok((FinishReason::Stop, None)),
    }
}

fn usage_from_wire(usage: ResponsesUsage) -> Result<Usage, OpenAiProviderError> {
    let total_tokens = match usage.total_tokens {
        Some(total_tokens) => total_tokens,
        None => usage
            .input_tokens
            .checked_add(usage.output_tokens)
            .ok_or_else(|| OpenAiProviderError::protocol("usage total token count overflowed"))?,
    };

    Ok(Usage::with_details(
        usage.input_tokens,
        usage
            .input_tokens_details
            .and_then(|details| details.cached_tokens),
        usage.output_tokens,
        usage
            .output_tokens_details
            .and_then(|details| details.reasoning_tokens),
        total_tokens,
    ))
}

fn parse_tool_call(
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
) -> Result<ModelToolCall, OpenAiProviderError> {
    let call_id = required_field(call_id, "function call id")?;
    let name = required_field(name, "function call name")?;
    let arguments = required_field(arguments, "function call arguments")?;
    let arguments: Value =
        crate::tool_arguments::parse_tool_arguments(&arguments).map_err(|error| {
            OpenAiProviderError::invalid_tool_call(format!(
                "function call arguments must be valid JSON: {error}"
            ))
        })?;
    let arguments = ToolArguments::try_from(arguments).map_err(|error| {
        OpenAiProviderError::invalid_tool_call(format!(
            "function call arguments must be a JSON object: {error}"
        ))
    })?;
    let call_id = ModelToolCallId::new(&call_id).map_err(|error| {
        OpenAiProviderError::protocol(format!("function call id is invalid: {error}"))
    })?;
    let name = ToolName::new(&name).map_err(|error| {
        OpenAiProviderError::protocol(format!("function call name is invalid: {error}"))
    })?;

    Ok(ModelToolCall::new(call_id, name, arguments))
}

fn required_field(
    value: Option<String>,
    field: &'static str,
) -> Result<String, OpenAiProviderError> {
    match value {
        Some(value) if !value.trim().is_empty() => Ok(value),
        _ => Err(OpenAiProviderError::protocol(format!("{field} is missing"))),
    }
}

#[derive(Debug, Default)]
struct StreamToolCallBuffer {
    call_id: Option<String>,
    name: Option<String>,
    arguments: String,
}

impl StreamToolCallBuffer {
    fn merge(
        &mut self,
        call_id: Option<String>,
        name: Option<String>,
        arguments: Option<String>,
    ) -> Result<(), OpenAiProviderError> {
        merge_optional_field(&mut self.call_id, call_id, "streamed function call id")?;
        merge_optional_field(&mut self.name, name, "streamed function call name")?;
        if let Some(arguments) = arguments {
            self.set_arguments(arguments)?;
        }

        Ok(())
    }

    fn set_arguments(&mut self, arguments: String) -> Result<(), OpenAiProviderError> {
        if self.arguments.is_empty() || self.arguments == arguments {
            self.arguments = arguments;
            Ok(())
        } else {
            Err(OpenAiProviderError::protocol(
                "streamed function call arguments changed across stream events",
            ))
        }
    }

    fn into_model_tool_call(self) -> Result<ModelToolCall, OpenAiProviderError> {
        parse_tool_call(
            Some(required_field(self.call_id, "streamed function call id")?),
            Some(required_field(self.name, "streamed function call name")?),
            Some(self.arguments),
        )
    }
}

fn merge_optional_field(
    slot: &mut Option<String>,
    value: Option<String>,
    field: &'static str,
) -> Result<(), OpenAiProviderError> {
    if let Some(value) = value {
        if value.trim().is_empty() {
            return Err(OpenAiProviderError::protocol(format!("{field} is blank")));
        }

        match slot {
            Some(existing) if existing != &value => Err(OpenAiProviderError::protocol(format!(
                "{field} changed across stream events"
            ))),
            Some(_) => Ok(()),
            None => {
                *slot = Some(value);
                Ok(())
            }
        }
    } else {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) use test_helpers::parse_responses_stream_events;

#[cfg(test)]
mod test_helpers {
    use super::*;

    impl ResponsesStreamParser {
        pub(crate) fn parse_sse_line(
            &mut self,
            raw_line: &str,
        ) -> Result<Vec<ModelEvent>, OpenAiProviderError> {
            self.parse_sse_line_at(raw_line, Instant::now())
        }
    }

    pub(crate) fn parse_responses_stream_events(
        jsonl: &str,
    ) -> Result<Vec<ModelEvent>, merry_llm::ModelError> {
        let mut events = vec![ModelEvent::Started];
        let mut parser = ResponsesStreamParser::new();

        for raw_line in jsonl.lines() {
            events.extend(parser.parse_sse_line(raw_line)?);
        }

        parser.finish()?;

        Ok(events)
    }

    #[test]
    fn parses_image_generation_call_and_rejects_malformed_or_oversized_payloads() {
        let done = |fields: &str| {
            format!(
                "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"image_generation_call\",{fields}}}}}"
            )
        };
        let added = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"image_generation_call","result":null}}"#;
        let ok = done(r#""result":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1Pe""#);
        let end = r#"data: {"type":"response.completed","response":{"status":"completed"}}"#;
        let events = parse_responses_stream_events(&format!("{added}\n{ok}\n{end}")).unwrap();
        assert!(matches!(&events[1], ModelEvent::OutputMedia { media }
            if media.mime_type.as_str() == "image/png" && (media.width, media.height) == (Some(1), Some(1))));
        assert!(
            matches!(&events[2], ModelEvent::Completed { response } if response.output_media().count() == 1)
        );
        let pdf = done(r#""result":"AA==","output_format":"pdf""#);
        let oversized = done(&format!("\"result\":\"{}\"", "A".repeat(28_000_000)));
        for (line, expected_err) in [
            (pdf, "unsupported"),
            (done(r#""result":"AAAA""#), "magic"),
            (done("\"result\":\"AAA\u{00e9}\""), "non-ASCII"),
            (oversized, "20 MiB"),
        ] {
            let err = parse_responses_stream_events(&line).expect_err("invalid payload must fail");
            assert!(err.to_string().contains(expected_err), "got {err}");
        }
    }
}
