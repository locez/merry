//! Response and streaming event parsing into Merry-owned model types.

#[cfg(test)]
use crate::wire::{ResponsesOutputContent, ResponsesOutputItem};
use crate::{
    OpenAiProviderError,
    siwc_error::{format_stream_error_message, openai_error_kind_from_metadata},
    wire::{
        ResponsesIncompleteDetails, ResponsesResponse, ResponsesStreamEvent,
        ResponsesStreamOutputItem, ResponsesUsage,
    },
};
use merry_core::ToolName;
use merry_llm::{
    FinishDetail, FinishReason, ModelEvent, ModelOutput, ModelOutputProgress, ModelResponse,
    ModelToolCall, ModelToolCallId, OutputProgressTracker, ProviderErrorKind, StreamOutputKind,
    ToolArguments, Usage,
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

#[cfg(test)]
pub(crate) fn parse_responses_response(
    fixture: &str,
) -> Result<ModelResponse, merry_llm::ModelError> {
    parse_responses_response_inner(fixture).map_err(Into::into)
}

#[cfg(test)]
fn parse_responses_response_inner(body: &str) -> Result<ModelResponse, OpenAiProviderError> {
    let response: ResponsesResponse = serde_json::from_str(body).map_err(|error| {
        OpenAiProviderError::protocol(format!("failed to parse Responses response: {error}"))
    })?;

    parse_response(response)
}

#[cfg(test)]
pub(crate) fn parse_responses_stream_events(
    jsonl: &str,
) -> Result<Vec<ModelEvent>, merry_llm::ModelError> {
    parse_responses_stream_events_inner(jsonl).map_err(Into::into)
}

#[cfg(test)]
fn parse_responses_stream_events_inner(
    jsonl: &str,
) -> Result<Vec<ModelEvent>, OpenAiProviderError> {
    let mut events = vec![ModelEvent::Started];
    let mut parser = ResponsesStreamParser::new();

    for raw_line in jsonl.lines() {
        events.extend(parser.parse_sse_line(raw_line)?);
    }

    parser.finish()?;

    Ok(events)
}

pub(crate) struct ResponsesStreamParser {
    aggregate_text: String,
    aggregate_reasoning: String,
    aggregate_reasoning_summary: String,
    tool_call_buffers: BTreeMap<u64, StreamToolCallBuffer>,
    tool_calls: Vec<ModelToolCall>,
    completed: bool,
    output: OutputProgressTracker,
    saw_reasoning: bool,
}

impl ResponsesStreamParser {
    pub(crate) fn new() -> Self {
        Self {
            aggregate_text: String::new(),
            aggregate_reasoning: String::new(),
            aggregate_reasoning_summary: String::new(),
            tool_call_buffers: BTreeMap::new(),
            tool_calls: Vec::new(),
            completed: false,
            output: OutputProgressTracker::default(),
            saw_reasoning: false,
        }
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
                ResponsesStreamOutputItem::Other => Ok(Vec::new()),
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
                    let kind = responses_stream_error_kind(code);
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
                let kind = responses_stream_error_kind(code.as_deref());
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
            ResponsesStreamOutputItem::Other => Ok(()),
        }
    }

    fn completed_response(
        &self,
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
        if !self.tool_calls.is_empty() {
            return Ok(ModelResponse::new(
                stream_outputs(&self.aggregate_text, &self.tool_calls),
                FinishReason::ToolCalls,
                usage,
            )
            .with_reasoning(reasoning));
        }
        let (finish_reason, finish_detail) = parse_terminal_finish(
            response.status.as_deref().or(Some(fallback_status)),
            response.incomplete_details.as_ref(),
        )?;
        Ok(ModelResponse::new(
            stream_outputs(&self.aggregate_text, &self.tool_calls),
            finish_reason,
            usage,
        )
        .with_finish_detail(finish_detail)
        .with_reasoning(reasoning))
    }
}

/// Maps explicit stream error codes (including SIWC and quota codes) to
/// provider-neutral categories.
fn responses_stream_error_kind(code: Option<&str>) -> ProviderErrorKind {
    openai_error_kind_from_metadata(code, None).unwrap_or(ProviderErrorKind::Protocol)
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

#[cfg(test)]
fn parse_response(response: ResponsesResponse) -> Result<ModelResponse, OpenAiProviderError> {
    let mut outputs = Vec::new();
    for item in response.output {
        match item {
            ResponsesOutputItem::Message { content } => {
                for content in content {
                    if let ResponsesOutputContent::OutputText { text } = content
                        && !text.is_empty()
                    {
                        outputs.push(ModelOutput::text(&text));
                    }
                }
            }
            ResponsesOutputItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => {
                outputs.push(ModelOutput::tool_call(parse_tool_call(
                    call_id, name, arguments,
                )?));
            }
            ResponsesOutputItem::Other => {}
        }
    }

    let has_tool_call = outputs
        .iter()
        .any(|output| matches!(output, ModelOutput::ToolCall { .. }));
    if has_tool_call {
        return Ok(ModelResponse::new(
            outputs,
            FinishReason::ToolCalls,
            response.usage.map(usage_from_wire).transpose()?,
        ));
    }
    let (finish_reason, finish_detail) = parse_terminal_finish(
        response.status.as_deref(),
        response.incomplete_details.as_ref(),
    )?;
    Ok(ModelResponse::new(
        outputs,
        finish_reason,
        response.usage.map(usage_from_wire).transpose()?,
    )
    .with_finish_detail(finish_detail))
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

fn stream_outputs(aggregate_text: &str, tool_calls: &[ModelToolCall]) -> Vec<ModelOutput> {
    let mut outputs = Vec::new();
    if !aggregate_text.is_empty() {
        outputs.push(ModelOutput::text(aggregate_text));
    }
    outputs.extend(tool_calls.iter().cloned().map(ModelOutput::tool_call));
    outputs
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
