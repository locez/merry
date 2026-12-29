//! Consumes one model turn, reducing streamed output and committing its terminal result.

use super::super::{
    RuntimeInner, diagnostic_from_text,
    journal_emission::{
        RateEventDelivery, send_assistant_text_output_completed_events,
        send_assistant_text_output_delta_event, send_model_output_rate_event,
        send_model_tool_call_response_events, send_model_usage_updated_event,
        send_reasoning_output_delta_event,
    },
    model_output::{
        DIAGNOSTIC_MODEL_TOOL_CALL_MIXED_OUTPUT, diagnostic_from_model_error,
        is_cancelled_model_error, pending_tool_call_from_model, pending_tool_calls_from_outputs,
        record_streamed_tool_call, tool_call_commentary_text,
    },
    model_turn_lifecycle::{cancel_model_turn, fail_model_turn},
    output_rate::OutputRateTracker,
    provider_request::StepUsageContextSnapshot,
    provider_stream::{ModelStreamPoll, wait_for_model_stream_item},
};
use crate::{
    events::{RuntimeJournalEventBatch, RuntimeRateUpdateSender},
    session::ModelTurnId,
    token_estimate::RequestTokenObservation,
};
use merry_core::PendingToolCall;
use merry_llm::{FinishReason, ModelEvent, ModelEventStream, ModelOutput, ModelRetryEvent};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(super) struct ModelStreamRun {
    pub(super) stream: ModelEventStream,
    pub(super) retry_event_receiver: mpsc::Receiver<ModelRetryEvent>,
    pub(super) turn_id: ModelTurnId,
    pub(super) usage_context_snapshot: StepUsageContextSnapshot,
    pub(super) request_token_observation: RequestTokenObservation,
    pub(super) resolved_final_output: Option<crate::final_output::ResolvedFinalOutputContract>,
    pub(super) allow_file_not_found_retry: bool,
}

pub(super) async fn consume_model_stream(
    inner: &RuntimeInner,
    sender: &mpsc::Sender<RuntimeJournalEventBatch>,
    rate_sender: &RuntimeRateUpdateSender,
    token: &CancellationToken,
    run: ModelStreamRun,
) -> bool {
    let ModelStreamRun {
        mut stream,
        mut retry_event_receiver,
        turn_id,
        usage_context_snapshot,
        request_token_observation,
        resolved_final_output,
        allow_file_not_found_retry,
    } = run;
    let mut commentary_text = String::new();
    let mut output_rate = OutputRateTracker::default();
    let mut streamed_tool_calls: Vec<PendingToolCall> = Vec::new();
    let mut saw_reasoning = false;
    let mut retry_wait_guard = None;

    loop {
        let item = wait_for_model_stream_item(
            inner,
            sender,
            token,
            &mut stream,
            &mut retry_event_receiver,
            &mut retry_wait_guard,
        )
        .await;

        let item = match item {
            ModelStreamPoll::Item(item) => item,
            ModelStreamPoll::RetryScheduled => {
                commentary_text.clear();
                streamed_tool_calls.clear();
                output_rate = OutputRateTracker::default();
                saw_reasoning = false;
                continue;
            }
            ModelStreamPoll::Cancelled => {
                cancel_model_turn(inner, sender, turn_id).await;
                return false;
            }
        };

        match item {
            Some(Ok(ModelEvent::OutputProgress { progress })) => {
                let rate = output_rate.observe(progress);
                let delivery = if rate.is_some() {
                    RateEventDelivery::Replaceable
                } else {
                    RateEventDelivery::Boundary
                };
                if !send_model_output_rate_event(inner, rate_sender, token, rate, delivery).await {
                    cancel_model_turn(inner, sender, turn_id).await;
                    return false;
                }
            }
            Some(Ok(ModelEvent::Started)) => {
                tracing::debug!(category = "started", "runtime model stream event received");
            }
            Some(Ok(ModelEvent::ReasoningTextDelta { delta })) => {
                if !delta.is_empty() {
                    if !delta.trim().is_empty() {
                        saw_reasoning = true;
                    }
                    if !send_reasoning_output_delta_event(inner, sender, token, delta).await {
                        cancel_model_turn(inner, sender, turn_id).await;
                        return false;
                    }
                }
            }
            Some(Ok(ModelEvent::OutputTextDelta { delta })) => {
                if !delta.is_empty() {
                    tracing::trace!(
                        category = "output_text_delta_nonempty",
                        "runtime model stream event received"
                    );
                    commentary_text.push_str(&delta);
                    if !send_assistant_text_output_delta_event(inner, sender, token, delta).await {
                        cancel_model_turn(inner, sender, turn_id).await;
                        return false;
                    }
                }
            }
            Some(Ok(ModelEvent::Completed { response })) => {
                if let Some(rate) = output_rate.rate(response.usage())
                    && !send_model_output_rate_event(
                        inner,
                        rate_sender,
                        token,
                        Some(rate),
                        RateEventDelivery::Boundary,
                    )
                    .await
                {
                    cancel_model_turn(inner, sender, turn_id).await;
                    return false;
                }
                tracing::debug!(
                    category = "completed",
                    finish_reason = ?response.finish_reason(),
                    "runtime model stream event received"
                );
                if let Some(model_usage) = response.usage() {
                    match send_model_usage_updated_event(
                        inner,
                        sender,
                        token,
                        model_usage,
                        usage_context_snapshot.context,
                        usage_context_snapshot.compaction,
                        (response.finish_reason() != FinishReason::Cancelled)
                            .then_some(request_token_observation),
                    )
                    .await
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            cancel_model_turn(inner, sender, turn_id).await;
                            return false;
                        }
                        Err(diagnostic) => {
                            fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                            return false;
                        }
                    }
                }
                let reasoning = response
                    .reasoning()
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_owned);
                match response.finish_reason() {
                    FinishReason::Stop => {
                        if !streamed_tool_calls.is_empty() {
                            let diagnostic = diagnostic_from_text(
                                DIAGNOSTIC_MODEL_TOOL_CALL_MIXED_OUTPUT,
                                "model requested a tool call before completing with text output",
                            );
                            fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                            return false;
                        }

                        let text = match response.outputs() {
                            [ModelOutput::Text { text }] if !text.trim().is_empty() => text,
                            outputs => {
                                let message = match outputs {
                                    [ModelOutput::Text { .. }] => {
                                        "model stop output text must not be blank"
                                    }
                                    [] if reasoning.is_some() || saw_reasoning => {
                                        "model stopped after reasoning without returning any text output"
                                    }
                                    [] => "model stopped without returning any text output",
                                    _ => "model stop output must contain exactly one text item",
                                };
                                let diagnostic =
                                    diagnostic_from_text("model_output_unsupported", message);
                                fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                                return false;
                            }
                        };

                        if !send_assistant_text_output_completed_events(
                            inner,
                            sender,
                            token,
                            turn_id,
                            text.clone(),
                            reasoning,
                        )
                        .await
                        {
                            cancel_model_turn(inner, sender, turn_id).await;
                        }
                        return false;
                    }
                    FinishReason::ToolCalls => {
                        match pending_tool_calls_from_outputs(
                            response.outputs(),
                            &streamed_tool_calls,
                        ) {
                            Ok(calls) => {
                                if calls.len() > 1
                                    && resolved_final_output.as_ref().is_some_and(|resolved| {
                                        resolved.mode()
                                            == crate::final_output::ResolvedStructuredOutputMode::Tool
                                            && calls
                                                .iter()
                                                .any(|call| call.name() == resolved.contract().tool_name())
                                    })
                                {
                                    let diagnostic = diagnostic_from_text(
                                        "final_output_tool_batch_mixed",
                                        "final-output tool calls must be the only call in their model batch",
                                    );
                                    fail_model_turn(inner, sender, token, turn_id, diagnostic)
                                        .await;
                                    return false;
                                }
                                let commentary =
                                    tool_call_commentary_text(response.outputs(), &commentary_text);
                                let sent = send_model_tool_call_response_events(
                                    inner, sender, token, turn_id, commentary, calls, reasoning,
                                )
                                .await;
                                if !sent {
                                    cancel_model_turn(inner, sender, turn_id).await;
                                }
                            }
                            Err(diagnostic) => {
                                fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                            }
                        }
                        return false;
                    }
                    FinishReason::Length => {
                        let diagnostic = diagnostic_from_text(
                            "model_length",
                            "model output stopped because it reached a length limit",
                        );
                        fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                        return false;
                    }
                    FinishReason::Blocked => {
                        let diagnostic = diagnostic_from_text(
                            "model_blocked",
                            "model output was blocked by provider safety or content policy",
                        );
                        fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                        return false;
                    }
                    FinishReason::Cancelled => {
                        cancel_model_turn(inner, sender, turn_id).await;
                        return false;
                    }
                    FinishReason::Error => {
                        let diagnostic = diagnostic_from_text(
                            "model_finish_error",
                            "model output stopped because the provider reported a finish error",
                        );
                        fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                        return false;
                    }
                }
            }
            Some(Ok(ModelEvent::ToolCallRequested { call })) => {
                tracing::debug!(
                    category = "tool_call_requested",
                    "runtime model stream event received"
                );
                match pending_tool_call_from_model(&call)
                    .and_then(|call| record_streamed_tool_call(&mut streamed_tool_calls, call))
                {
                    Ok(()) => {}
                    Err(diagnostic) => {
                        fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                        return false;
                    }
                }
            }
            Some(Err(error)) => {
                let error_kind = error.kind();
                tracing::debug!(
                    category = "provider_error",
                    error_kind = ?error_kind,
                    "runtime model stream event received"
                );
                if allow_file_not_found_retry
                    && error_kind == merry_llm::ProviderErrorKind::FileNotFound
                    && commentary_text.is_empty()
                    && streamed_tool_calls.is_empty()
                    && !saw_reasoning
                {
                    return true;
                }
                if is_cancelled_model_error(&error) {
                    cancel_model_turn(inner, sender, turn_id).await;
                    return false;
                }

                let diagnostic = diagnostic_from_model_error(error);
                fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                return false;
            }
            None => {
                tracing::debug!(category = "eof", "runtime model stream ended");
                let diagnostic = diagnostic_from_text(
                    "model_stream_eof",
                    "model stream ended before completion",
                );
                fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                return false;
            }
        }
    }
}
