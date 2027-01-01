//! Consumes one model turn, reducing streamed output and committing its terminal result.

use super::super::{
    RuntimeInner, diagnostic_from_text,
    journal_emission::{
        AssistantTextCommit, RateEventDelivery, ToolCallResponseCommit,
        send_assistant_text_output_completed_events, send_model_output_rate_event,
        send_model_tool_call_response_events, send_model_usage_updated_event, send_normal_event,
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
use merry_core::{PendingToolCall, RuntimeJournalPayload};
use merry_llm::{FinishReason, ModelEvent, ModelEventStream, ModelOutput, ModelRetryEvent};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(super) struct ModelStreamRun<'a> {
    pub(super) stream: ModelEventStream,
    pub(super) retry_event_receiver: mpsc::Receiver<ModelRetryEvent>,
    pub(super) turn_id: ModelTurnId,
    pub(super) usage_context_snapshot: StepUsageContextSnapshot,
    pub(super) request_token_observation: RequestTokenObservation,
    pub(super) resolved_final_output: Option<crate::final_output::ResolvedFinalOutputContract>,
    pub(super) allow_file_not_found_retry: bool,
    pub(super) length_recovery: &'a mut Option<super::LengthRecoveryTx>,
}

/// Returns `Some(error)` when a retryable/rollbackable error occurred before any output streamed.
pub(super) async fn consume_model_stream(
    inner: &RuntimeInner,
    sender: &mpsc::Sender<RuntimeJournalEventBatch>,
    rate_sender: &RuntimeRateUpdateSender,
    token: &CancellationToken,
    run: ModelStreamRun<'_>,
) -> Option<merry_llm::ModelError> {
    let ModelStreamRun {
        mut stream,
        mut retry_event_receiver,
        turn_id,
        usage_context_snapshot,
        request_token_observation,
        resolved_final_output,
        allow_file_not_found_retry,
        length_recovery,
    } = run;
    let mut commentary_text = String::new();
    let mut output_rate = OutputRateTracker::default();
    let mut streamed_tool_calls: Vec<PendingToolCall> = Vec::new();
    let mut streamed_media = Vec::new();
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
            ModelStreamPoll::Item(item) => *item,
            ModelStreamPoll::RetryScheduled => {
                commentary_text.clear();
                streamed_tool_calls.clear();
                streamed_media.clear();
                output_rate = OutputRateTracker::default();
                saw_reasoning = false;
                continue;
            }
            ModelStreamPoll::Cancelled => {
                cancel_model_turn(inner, sender, turn_id).await;
                return None;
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
                    return None;
                }
            }
            Some(Ok(ModelEvent::Started)) => {
                tracing::debug!(category = "started", "runtime model stream event received");
            }
            Some(Ok(
                event
                @ (ModelEvent::ReasoningTextDelta { .. } | ModelEvent::OutputTextDelta { .. }),
            )) => {
                let payload = match event {
                    ModelEvent::ReasoningTextDelta { delta } if !delta.is_empty() => {
                        saw_reasoning |= !delta.trim().is_empty();
                        RuntimeJournalPayload::ReasoningOutputDelta { delta }
                    }
                    ModelEvent::OutputTextDelta { delta } if !delta.is_empty() => {
                        commentary_text.push_str(&delta);
                        RuntimeJournalPayload::AssistantOutputDelta { delta }
                    }
                    _ => continue,
                };
                let sent = send_normal_event(inner, sender, token, |session| {
                    Some(session.record_transient_event(payload))
                });
                if !sent.await {
                    cancel_model_turn(inner, sender, turn_id).await;
                    return None;
                }
            }
            Some(Ok(ModelEvent::OutputMedia { media })) => {
                streamed_media.push(media);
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
                    return None;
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
                            return None;
                        }
                        Err(diagnostic) => {
                            fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                            return None;
                        }
                    }
                }
                let reasoning = response
                    .reasoning()
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_owned);
                let replay_blocks = response.reasoning_replay().to_vec();
                saw_reasoning |= reasoning.is_some() || !replay_blocks.is_empty();
                let has_media =
                    !streamed_media.is_empty() || response.output_media().next().is_some();
                match response.finish_reason() {
                    FinishReason::Stop => {
                        if !streamed_tool_calls.is_empty() {
                            let diagnostic = diagnostic_from_text(
                                DIAGNOSTIC_MODEL_TOOL_CALL_MIXED_OUTPUT,
                                "model requested a tool call before completing with text output",
                            );
                            fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                            return None;
                        }

                        let mut non_media = response
                            .outputs()
                            .iter()
                            .filter(|output| !matches!(output, ModelOutput::Media { .. }));
                        let text = match (non_media.next(), non_media.next()) {
                            (Some(ModelOutput::Text { text }), None) if !text.trim().is_empty() => {
                                Some(text.clone())
                            }
                            (None | Some(ModelOutput::Text { .. }), None) if has_media => None,
                            pair => {
                                let message = match pair {
                                    (Some(ModelOutput::Text { .. }), None) => {
                                        "model stop output text must not be blank"
                                    }
                                    (None, None) if saw_reasoning => {
                                        "model stopped after reasoning without returning any text output"
                                    }
                                    (None, None) => {
                                        "model stopped without returning any text output"
                                    }
                                    _ => "model stop output must contain exactly one text item",
                                };
                                let diagnostic =
                                    diagnostic_from_text("model_output_unsupported", message);
                                fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                                return None;
                            }
                        };

                        streamed_media
                            .extend(response.output_media().skip(streamed_media.len()).cloned());
                        if !send_assistant_text_output_completed_events(
                            inner,
                            sender,
                            token,
                            turn_id,
                            AssistantTextCommit {
                                text,
                                media: streamed_media,
                                reasoning,
                                replay_blocks,
                            },
                        )
                        .await
                        {
                            cancel_model_turn(inner, sender, turn_id).await;
                        }
                        return None;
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
                                    return None;
                                }
                                streamed_media.extend(
                                    response.output_media().skip(streamed_media.len()).cloned(),
                                );
                                let commentary =
                                    tool_call_commentary_text(response.outputs(), &commentary_text);
                                let sent = send_model_tool_call_response_events(
                                    inner,
                                    sender,
                                    token,
                                    turn_id,
                                    ToolCallResponseCommit {
                                        commentary,
                                        media: streamed_media,
                                        calls,
                                        reasoning,
                                        replay_blocks,
                                    },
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
                        return None;
                    }
                    FinishReason::Length | FinishReason::Blocked | FinishReason::Error => {
                        let outputs = response.outputs();
                        let has_tool = !streamed_tool_calls.is_empty()
                            || outputs
                                .iter()
                                .any(|o| matches!(o, ModelOutput::ToolCall { .. }));
                        if response.finish_reason() == FinishReason::Length
                            && !has_tool
                            && let Some(tx) = length_recovery.take()
                        {
                            let text = tool_call_commentary_text(outputs, &commentary_text);
                            streamed_media.extend(
                                response.output_media().skip(streamed_media.len()).cloned(),
                            );
                            let had_output = text.is_some() || !streamed_media.is_empty();
                            let commit = AssistantTextCommit {
                                text,
                                media: streamed_media,
                                reasoning,
                                replay_blocks,
                            };
                            if send_assistant_text_output_completed_events(
                                inner, sender, token, turn_id, commit,
                            )
                            .await
                            {
                                let _ = tx.send((response.finish_detail(), had_output));
                            } else {
                                cancel_model_turn(inner, sender, turn_id).await;
                            }
                            return None;
                        }
                        let (code, msg) = match response.finish_reason() {
                            FinishReason::Length => (
                                "model_length",
                                "model output stopped because it reached a length limit",
                            ),
                            FinishReason::Blocked => (
                                "model_blocked",
                                "model output was blocked by provider safety or content policy",
                            ),
                            _ => (
                                "model_finish_error",
                                "model output stopped because the provider reported a finish error",
                            ),
                        };
                        let diagnostic = diagnostic_from_text(code, msg);
                        fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                        return None;
                    }
                    FinishReason::Cancelled => {
                        cancel_model_turn(inner, sender, turn_id).await;
                        return None;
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
                        return None;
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
                let no_output = commentary_text.is_empty()
                    && streamed_tool_calls.is_empty()
                    && streamed_media.is_empty()
                    && !saw_reasoning;
                if no_output
                    && (matches!(
                        error_kind,
                        merry_llm::ProviderErrorKind::PayloadTooLarge
                            | merry_llm::ProviderErrorKind::ContextLengthExceeded
                    ) || (allow_file_not_found_retry
                        && error_kind == merry_llm::ProviderErrorKind::FileNotFound))
                {
                    return Some(error);
                }
                if is_cancelled_model_error(&error) {
                    cancel_model_turn(inner, sender, turn_id).await;
                    return None;
                }

                let diagnostic = diagnostic_from_model_error(error);
                fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                return None;
            }
            None => {
                tracing::debug!(category = "eof", "runtime model stream ended");
                let diagnostic = diagnostic_from_text(
                    "model_stream_eof",
                    "model stream ended before completion",
                );
                fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
                return None;
            }
        }
    }
}
