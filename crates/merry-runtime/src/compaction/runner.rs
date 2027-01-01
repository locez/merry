use super::{CitationCompactionInput, format_compact_summary, is_degenerate_summary};
use crate::{
    RuntimeError,
    model_completion::{ModelCompletionError, complete_single_text},
    token_estimate::{ReasoningTokenAccounting, estimate_model_input_tokens},
};
use merry_core::{ProviderName, SessionId};
use merry_llm::{
    FinishReason, ModelCapabilities, ModelProvider, ModelRequest, ModelRetryEvent,
    ModelRetryPolicy, ModelStreamContext, ProviderErrorKind, ToolChoice,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MAX_COMPACTION_PROVIDER_ATTEMPTS: usize = 3;
const COMPACTION_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Resolves the total token window one compaction request may occupy.
///
/// The compaction model may be a different provider than the primary model. A
/// provider that reports no input window keeps the primary window as the
/// conservative assumption; a provider that reports a smaller window than the
/// primary context is a configuration error rather than a request to shrink.
pub(crate) fn compaction_model_window(
    capabilities: &ModelCapabilities,
    primary_window_tokens: u64,
    session_id: &SessionId,
    provider_name: &ProviderName,
) -> Result<u64, RuntimeError> {
    match capabilities.max_input_tokens() {
        Some(compactor_window_tokens) if compactor_window_tokens < primary_window_tokens => {
            Err(RuntimeError::CompactionModelWindowTooSmall {
                primary_window_tokens,
                compactor_window_tokens,
            })
        }
        Some(compactor_window_tokens) => Ok(compactor_window_tokens),
        None => {
            tracing::debug!(
                event = "runtime.compaction.model_window_assumed",
                session_id = session_id.as_str(),
                provider = provider_name.as_str(),
                primary_window_tokens,
                "compaction model input capability is absent; assuming the primary context window"
            );
            Ok(primary_window_tokens)
        }
    }
}

/// Returns the input and output tokens one compaction request needs from a window.
///
/// Compaction reasoning and checkpoint text share the provider output ceiling,
/// so callers must size the window against both numbers together.
pub(crate) fn compaction_request_required_tokens(
    request: &ModelRequest,
    reasoning: ReasoningTokenAccounting,
) -> (u64, u64) {
    (
        estimate_model_input_tokens(request.input(), reasoning).saturating_add(
            crate::token_estimate::estimate_request_contract_tokens(request),
        ),
        request.generation().max_output_tokens().unwrap_or(0),
    )
}

/// Checks that one compaction request fits an already resolved compaction window.
///
/// The caller resolves the window once per attempt through
/// [`compaction_model_window`], so this stays a pure check over the request and
/// does not repeat provider-window discovery or its diagnostics.
pub(crate) fn validate_compaction_model_window(
    request: &ModelRequest,
    compactor_window_tokens: u64,
    reasoning: ReasoningTokenAccounting,
) -> Result<(), RuntimeError> {
    // Compaction reasoning and checkpoint text share the provider output
    // ceiling, so input and output must fit the window together. A request that
    // only fits because its output budget is ignored would be truncated by the
    // provider, which is exactly what this check exists to prevent.
    let (estimated_input_tokens, max_output_tokens) =
        compaction_request_required_tokens(request, reasoning);
    let required_tokens = estimated_input_tokens
        .checked_add(max_output_tokens)
        .ok_or(RuntimeError::CompactionModelRequestTooLarge {
            estimated_input_tokens,
            max_output_tokens,
            compactor_window_tokens,
        })?;
    if required_tokens > compactor_window_tokens {
        return Err(RuntimeError::CompactionModelRequestTooLarge {
            estimated_input_tokens,
            max_output_tokens,
            compactor_window_tokens,
        });
    }
    Ok(())
}

pub(crate) struct CompactionCandidateCall<'a> {
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) retry_policy: ModelRetryPolicy,
    pub(crate) request: ModelRequest,
    pub(crate) stream_context: ModelStreamContext,
    pub(crate) input: &'a CitationCompactionInput,
    pub(crate) compactor_window_tokens: u64,
    pub(crate) session_id: &'a SessionId,
    pub(crate) token: &'a CancellationToken,
    pub(crate) retry_events: Option<mpsc::Sender<ModelRetryEvent>>,
}

pub(crate) async fn generate_validated_compaction_candidate(
    call: CompactionCandidateCall<'_>,
) -> Result<String, (RuntimeError, Option<ProviderErrorKind>)> {
    let CompactionCandidateCall {
        provider,
        retry_policy,
        mut request,
        stream_context,
        input,
        compactor_window_tokens,
        session_id,
        token,
        retry_events,
    } = call;
    for attempt in 1..=MAX_COMPACTION_PROVIDER_ATTEMPTS {
        if token.is_cancelled() {
            return Err((cancelled_setup_error("before compaction model setup"), None));
        }
        tracing::debug!(
            event = "runtime.compaction.attempt_started",
            session_id = session_id.as_str(),
            attempt,
            max_attempts = MAX_COMPACTION_PROVIDER_ATTEMPTS,
            soft_target_tokens = input.resolved_budget().target_output_tokens(),
            output_limit_tokens = input.resolved_budget().output_token_limit(),
            retained_turn_count = input.window_plan().retained_turn_ids().len(),
            covered_turn_count = input.window_plan().covered_turn_ids().len(),
            archived_tool_count = input.window_plan().archived_tool_call_ids().len(),
            model = request.model().as_str(),
            message_count = request.messages().len(),
            tool_choice = request.generation().tool_choice().as_str(),
            estimated_input_tokens = estimate_model_input_tokens(
                request.input(),
                ReasoningTokenAccounting::from_capabilities(provider.capabilities()),
            ),
            "starting compaction model attempt"
        );
        let candidate = match run_compaction_attempt(
            Arc::clone(&provider),
            retry_policy,
            request.clone(),
            stream_context.clone(),
            token,
            retry_events.clone(),
        )
        .await
        {
            Ok(candidate) => candidate,
            Err(failure) => {
                trace_attempt_failure(attempt, &failure);
                if failure.cancelled
                    || !failure.retryable
                    || attempt == MAX_COMPACTION_PROVIDER_ATTEMPTS
                {
                    return Err((failure.error, failure.provider_error_kind));
                }
                if failure.tool_call_requested
                    && request.generation().tool_choice() != ToolChoice::None
                {
                    let escalated = request
                        .generation()
                        .clone()
                        .with_tool_choice(ToolChoice::None);
                    request = request.with_generation(escalated);
                    tracing::debug!(
                        event = "runtime.compaction.tool_choice_escalated",
                        session_id = session_id.as_str(),
                        attempt,
                        "compaction model requested a tool call; escalating tool_choice to none for retry"
                    );
                }
                trace_retry(attempt, &failure.error);
                wait_before_compaction_retry(token)
                    .await
                    .map_err(|err| (err, None))?;
                continue;
            }
        };

        let cleaned = format_compact_summary(&candidate);
        let accepted = !is_degenerate_summary(&candidate);
        tracing::debug!(
            event = "runtime.compaction.summary_evaluated",
            session_id = session_id.as_str(),
            attempt,
            accepted,
            summary_chars = cleaned.chars().count(),
            compactor_window_tokens,
            "compaction summary cleaned without a schema check"
        );
        if accepted {
            return Ok(cleaned);
        }
        let error = RuntimeError::Compaction {
            source: crate::CompactionError::InvalidModelResponseShape {
                reason: "compaction summary was empty or too short to continue the session",
            },
        };
        if attempt == MAX_COMPACTION_PROVIDER_ATTEMPTS {
            return Err((error, None));
        }
        trace_retry(attempt, &error);
        wait_before_compaction_retry(token)
            .await
            .map_err(|err| (err, None))?;
    }
    unreachable!("compaction attempt loop always returns on its final attempt")
}

async fn run_compaction_attempt(
    provider: Arc<dyn ModelProvider>,
    retry_policy: ModelRetryPolicy,
    request: ModelRequest,
    stream_context: ModelStreamContext,
    token: &CancellationToken,
    retry_events: Option<mpsc::Sender<ModelRetryEvent>>,
) -> Result<String, AttemptFailure> {
    complete_single_text(
        provider,
        retry_policy,
        request,
        stream_context,
        token,
        retry_events,
    )
    .await
    .map_err(|error| completion_failure(&error, retry_policy))
}

fn completion_failure(
    error: &ModelCompletionError,
    retry_policy: ModelRetryPolicy,
) -> AttemptFailure {
    let provider_retry_active = retry_policy.can_retry();
    let provider_handled_kind = |kind: ProviderErrorKind| -> bool {
        provider_retry_active
            || (retry_policy.quota_wait_enabled() && kind == ProviderErrorKind::RateLimited)
    };
    match error {
        ModelCompletionError::Cancelled => {
            AttemptFailure::cancelled(cancelled_stream_error("while running the compaction model"))
        }
        ModelCompletionError::Setup { kind, message } => AttemptFailure {
            error: RuntimeError::CompactionModelSetup {
                message: message.clone(),
            },
            cancelled: false,
            retryable: !provider_handled_kind(*kind) && is_retryable_provider_error(*kind),
            tool_call_requested: false,
            provider_error_kind: Some(*kind),
        },
        ModelCompletionError::Stream { kind, message } => AttemptFailure {
            error: RuntimeError::CompactionModelStream {
                message: message.clone(),
            },
            cancelled: false,
            retryable: !provider_handled_kind(*kind) && is_retryable_provider_error(*kind),
            tool_call_requested: false,
            provider_error_kind: Some(*kind),
        },
        ModelCompletionError::ToolCallRequested => AttemptFailure {
            error: RuntimeError::CompactionModelStream {
                message: "compaction model requested a tool call".to_owned(),
            },
            cancelled: false,
            retryable: true,
            tool_call_requested: true,
            provider_error_kind: None,
        },
        ModelCompletionError::NonStopFinish {
            finish_reason,
            finish_detail,
        } => {
            let detail = finish_detail
                .map(|detail| format!(" ({})", detail.as_str()))
                .unwrap_or_default();
            let message = format!("compaction model finished with {finish_reason:?}{detail}");
            if is_truncated_finish(*finish_reason) {
                // Re-running the identical request cannot fix an exhausted
                // output budget; the caller owns the degraded re-plan.
                AttemptFailure {
                    error: RuntimeError::CompactionModelTruncated { message },
                    cancelled: false,
                    retryable: false,
                    tool_call_requested: false,
                    provider_error_kind: None,
                }
            } else {
                AttemptFailure::retryable(RuntimeError::CompactionModelStream { message })
            }
        }
        ModelCompletionError::NotSingleText => {
            AttemptFailure::retryable(RuntimeError::CompactionModelStream {
                message: "compaction model must return exactly one text output".to_owned(),
            })
        }
        ModelCompletionError::EndedBeforeCompletion => AttemptFailure {
            error: RuntimeError::CompactionModelStream {
                message: "compaction model stream ended before completion".to_owned(),
            },
            cancelled: false,
            retryable: !provider_retry_active,
            tool_call_requested: false,
            provider_error_kind: None,
        },
    }
}

/// Returns whether one compaction attempt may be retried for this provider error.
///
/// This is the runtime's attempt-level policy, not the provider-level
/// [`merry_llm::ModelRetryPolicy`]: provider retries already ran inside
/// `stream_model`, so an error that reaches runtime is what the whole attempt
/// observed. Request-shape, authentication, quota exhaustion, and cancellation
/// failures cannot be fixed by another attempt, so only transport and
/// availability classes retry.
fn is_retryable_provider_error(kind: ProviderErrorKind) -> bool {
    match kind {
        ProviderErrorKind::InvalidRequest
        | ProviderErrorKind::PayloadTooLarge
        | ProviderErrorKind::ContextLengthExceeded
        | ProviderErrorKind::FileNotFound
        | ProviderErrorKind::InvalidToolCall
        | ProviderErrorKind::Cancelled
        | ProviderErrorKind::Authentication
        | ProviderErrorKind::QuotaExceeded => false,
        ProviderErrorKind::RateLimited
        | ProviderErrorKind::Unavailable
        | ProviderErrorKind::Protocol
        | ProviderErrorKind::Other => true,
    }
}

fn cancelled_setup_error(stage: &'static str) -> RuntimeError {
    RuntimeError::CompactionModelSetup {
        message: format!("compaction cancelled {stage}"),
    }
}

/// Returns whether one finish means the provider cut the checkpoint short.
///
/// A length stop means the model exhausted its output budget, including
/// reasoning tokens, before the candidate was complete. A blocked response is
/// not a truncation: a smaller window would be filtered again.
fn is_truncated_finish(finish_reason: FinishReason) -> bool {
    matches!(finish_reason, FinishReason::Length)
}

fn cancelled_stream_error(stage: &'static str) -> RuntimeError {
    RuntimeError::CompactionModelStream {
        message: format!("compaction cancelled {stage}"),
    }
}

async fn wait_before_compaction_retry(token: &CancellationToken) -> Result<(), RuntimeError> {
    tokio::select! {
        biased;
        () = token.cancelled() => Err(cancelled_setup_error("before compaction retry")),
        () = tokio::time::sleep(COMPACTION_RETRY_DELAY) => Ok(()),
    }
}

fn trace_retry(attempt: usize, error: &RuntimeError) {
    tracing::debug!(
        event = "runtime.compaction.retry",
        attempt,
        next_attempt = attempt + 1,
        max_attempts = MAX_COMPACTION_PROVIDER_ATTEMPTS,
        error = %error,
        "retrying failed compaction model attempt"
    );
}

fn trace_attempt_failure(attempt: usize, failure: &AttemptFailure) {
    tracing::debug!(
        event = "runtime.compaction.attempt_failed",
        attempt,
        max_attempts = MAX_COMPACTION_PROVIDER_ATTEMPTS,
        cancelled = failure.cancelled,
        retryable = failure.retryable,
        error = %failure.error,
        "compaction model attempt failed"
    );
}

struct AttemptFailure {
    error: RuntimeError,
    cancelled: bool,
    retryable: bool,
    tool_call_requested: bool,
    provider_error_kind: Option<ProviderErrorKind>,
}

impl AttemptFailure {
    fn retryable(error: RuntimeError) -> Self {
        Self {
            error,
            cancelled: false,
            retryable: true,
            tool_call_requested: false,
            provider_error_kind: None,
        }
    }

    fn cancelled(error: RuntimeError) -> Self {
        Self {
            error,
            cancelled: true,
            retryable: false,
            tool_call_requested: false,
            provider_error_kind: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use merry_llm::{FinishDetail, FinishReason};

    #[test]
    fn non_stop_finish_message_carries_the_provider_detail() {
        let failure = completion_failure(
            &ModelCompletionError::NonStopFinish {
                finish_reason: FinishReason::Length,
                finish_detail: Some(FinishDetail::MaxOutputTokens),
            },
            ModelRetryPolicy::disabled(),
        );

        assert!(
            !failure.retryable,
            "a truncated checkpoint must not be retried with the identical request"
        );
        assert!(
            failure
                .error
                .to_string()
                .contains("compaction model finished with Length (max_output_tokens)"),
            "unexpected message: {}",
            failure.error
        );
        assert!(matches!(
            failure.error,
            RuntimeError::CompactionModelTruncated { .. }
        ));
    }

    #[test]
    fn non_stop_finish_without_detail_keeps_the_plain_reason() {
        let failure = completion_failure(
            &ModelCompletionError::NonStopFinish {
                finish_reason: FinishReason::Blocked,
                finish_detail: None,
            },
            ModelRetryPolicy::disabled(),
        );

        assert!(
            failure
                .error
                .to_string()
                .contains("compaction model finished with Blocked"),
            "unexpected message: {}",
            failure.error
        );
    }

    #[test]
    fn quota_exceeded_provider_error_is_not_retryable() {
        assert!(!is_retryable_provider_error(
            ProviderErrorKind::QuotaExceeded
        ));
        assert!(is_retryable_provider_error(ProviderErrorKind::RateLimited));
        assert!(is_retryable_provider_error(ProviderErrorKind::Unavailable));
    }

    #[test]
    fn outer_compaction_loop_does_not_multiply_retries_when_provider_retry_or_quota_wait_is_active()
    {
        let active = ModelRetryPolicy::coding_agent_default();
        let disabled = ModelRetryPolicy::disabled();
        let quota_only = ModelRetryPolicy::disabled().with_quota_wait_enabled(true);

        let stream_err = ModelCompletionError::Stream {
            kind: ProviderErrorKind::Unavailable,
            message: "eof".to_owned(),
        };
        assert!(!completion_failure(&stream_err, active).retryable);
        assert!(completion_failure(&stream_err, disabled).retryable);
        assert!(
            !completion_failure(&ModelCompletionError::EndedBeforeCompletion, active).retryable
        );
        assert!(completion_failure(&ModelCompletionError::ToolCallRequested, active).retryable);

        // With regular retries disabled + quota_wait enabled, a RateLimited failure
        // that already exhausted inner quota wait must NOT multiply 3x in the outer loop.
        let rate_err = ModelCompletionError::Stream {
            kind: ProviderErrorKind::RateLimited,
            message: "long window exhausted".to_owned(),
        };
        assert!(!completion_failure(&rate_err, quota_only).retryable);
    }
}
