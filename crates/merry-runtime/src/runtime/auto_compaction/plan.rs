//! Choosing a covered window the compaction model window can host.

use super::super::RuntimeInner;
use super::fit::{
    CompactionModelLimits, CompactionRequestFit, ReservePolicy, compile_fitted_compaction_request,
    trace_compaction_request,
};
use super::{
    ArchiveOnlyReason, CompactionAttempt, CompactionPlan, CompactionRequestBudget,
    build_preparation_for_shape, compaction_cancelled_before_request,
};
use crate::{
    CompactionError, RuntimeError, RuntimeModelRole,
    compaction::{
        CompactionCoverageBudget, CompactionPreparation, CompactionReasoningReserve,
        CompactionRequestMode, CompactionRequestProjection, CompactionShape,
        append_mode_compatible_with_compactor, compaction_model_window, tightened_covered_budget,
        validate_compaction_model_window,
    },
};
use merry_llm::ReasoningEffort;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
pub(in crate::runtime) async fn plan_compaction_attempt(
    inner: &Arc<RuntimeInner>,
    preparation: CompactionPreparation,
    budget: &CompactionRequestBudget,
    reasoning_effort: Option<&ReasoningEffort>,
    token: &CancellationToken,
) -> Result<CompactionAttempt, RuntimeError> {
    fit_compaction_plan(
        inner,
        preparation,
        budget,
        reasoning_effort,
        (
            CompactionReasoningReserve::INITIAL,
            ReservePolicy::BestEffort,
            None,
        ),
        token,
    )
    .await
}

/// Fit attempts one prepared compaction may spend before reporting a budget failure.
const MAX_COMPACTION_FIT_ATTEMPTS: usize = 3;
/// Provider calls one truncated compaction may spend before failing: at most one
/// degraded re-plan on top of the original attempt.
pub(super) const MAX_COMPACTION_TRUNCATION_REFITS: usize = 1;
/// Fits one prepared compaction under a specific reasoning reserve and optional forced mode.
pub(super) async fn fit_compaction_plan(
    inner: &Arc<RuntimeInner>,
    preparation: CompactionPreparation,
    budget: &CompactionRequestBudget,
    reasoning_effort: Option<&ReasoningEffort>,
    (reserve, policy, initial_mode): (
        CompactionReasoningReserve,
        ReservePolicy,
        Option<CompactionRequestMode>,
    ),
    token: &CancellationToken,
) -> Result<CompactionAttempt, RuntimeError> {
    if token.is_cancelled() {
        return Err(compaction_cancelled_before_request());
    }
    let provider_config = inner
        .model_config_with_primary_fallback(RuntimeModelRole::ContextCompaction)
        .await
        .ok_or(RuntimeError::MissingModelProvider {
            role: RuntimeModelRole::ContextCompaction.as_str(),
        })?;
    let provider = provider_config.provider();
    let compactor_window_tokens = compaction_model_window(
        provider.capabilities(),
        budget.primary_window_tokens,
        &inner.session_id,
        provider.name(),
    )?;
    let reasoning_tokens =
        crate::token_estimate::ReasoningTokenAccounting::from_capabilities(provider.capabilities());
    let limits = CompactionModelLimits {
        window_tokens: compactor_window_tokens,
        max_output_tokens: provider.capabilities().max_output_tokens(),
        reasoning_tokens,
        capabilities: provider.capabilities(),
    };
    let primary_name = inner
        .model_config(RuntimeModelRole::Primary)
        .await
        .map(|cfg| cfg.provider().name().clone());
    let compactor_file_scope = provider.file_store().map(|fs| fs.provider_scope());
    let start_payload = initial_mode == Some(CompactionRequestMode::Payload)
        || budget.force_payload_mode
        || !append_mode_compatible_with_compactor(
            budget.source.request(),
            primary_name.as_ref(),
            provider.name(),
            provider.capabilities(),
            compactor_file_scope.as_deref(),
        );
    let mut mode = if start_payload {
        CompactionRequestMode::Payload
    } else {
        CompactionRequestMode::Append
    };
    let mut degradation_reason = start_payload.then_some("compactor_media_payload_mode");

    let mut preparation = preparation;
    // The shape the loop is currently building, which starts at the strategy the
    // step chose and can fall back to rolling when one pass cannot fit.
    let mut shape = budget.shape;
    let mut attempt = 0;
    // Coverage tightening is what this bounds. Changing the shape is progress of a
    // different kind, so it does not consume the budget.
    let mut tightening_attempts = 0;
    let mut tightened_coverage = false;
    let mut previous_input_tokens: Option<u64> = None;
    let mut smallest_rejected_request: Option<(u64, u64)> = None;
    loop {
        attempt += 1;
        let input = match preparation {
            CompactionPreparation::ArchiveToolResults(input) => {
                let reason = if tightened_coverage {
                    let Some((estimated_input_tokens, max_output_tokens)) =
                        smallest_rejected_request
                    else {
                        return Err(RuntimeError::Compaction {
                            source: CompactionError::InvalidModelResponseShape {
                                reason: "compaction refit lost its rejection record",
                            },
                        });
                    };
                    ArchiveOnlyReason::BudgetExhausted {
                        estimated_input_tokens,
                        max_output_tokens,
                        compactor_window_tokens,
                    }
                } else {
                    ArchiveOnlyReason::PlanChoseArchiveOnly
                };
                tracing::debug!(
                    event = "runtime.compaction.archive_only_requested",
                    session_id = inner.session_id.as_str(),
                    attempt,
                    ?reason,
                    "compaction keeps every turn raw and archives tool results instead"
                );
                return Ok(CompactionAttempt::ArchiveOnly { input, reason });
            }
            CompactionPreparation::ReplaceCheckpoint(input) => *input,
        };
        let effective_reasoning_effort = provider_config.reasoning_effort().or(reasoning_effort);
        let request = match compile_fitted_compaction_request(
            &input,
            provider_config.model(),
            CompactionRequestProjection {
                source: &budget.source,
                mode,
                prompt: &budget.prompt,
                user_context: budget.user_context.as_deref(),
            },
            effective_reasoning_effort,
            limits,
            reserve,
            policy,
        )? {
            CompactionRequestFit::Request { request, .. } => request,
            CompactionRequestFit::WindowTooSmall {
                estimated_input_tokens,
                max_output_tokens,
            } => {
                let too_large = RuntimeError::CompactionModelRequestTooLarge {
                    estimated_input_tokens,
                    max_output_tokens,
                    compactor_window_tokens,
                };
                smallest_rejected_request = Some((estimated_input_tokens, max_output_tokens));
                let next_shape = if mode == CompactionRequestMode::Append {
                    mode = CompactionRequestMode::Payload;
                    degradation_reason = Some("append_window_too_small");
                    Some(CompactionShape::OneShot {
                        retained_tool_exchanges: budget
                            .policy
                            .one_shot_retained_tool_exchanges()
                            .min(input.payload_tool_exchange_count()),
                    })
                } else {
                    match shape {
                        CompactionShape::OneShot {
                            retained_tool_exchanges,
                        } if retained_tool_exchanges > 0 => {
                            degradation_reason = Some("one_shot_retained_tool_exchanges_reduced");
                            Some(CompactionShape::OneShot {
                                retained_tool_exchanges: retained_tool_exchanges - 1,
                            })
                        }
                        CompactionShape::OneShot { .. } => {
                            degradation_reason = Some("payload_fallback_to_rolling");
                            Some(CompactionShape::RollingText)
                        }
                        _ => None,
                    }
                };
                if let Some(next_shape) = next_shape {
                    shape = next_shape;
                    previous_input_tokens = None;
                    let Some(rebuilt) = rebuild_preparation(
                        inner,
                        budget,
                        shape,
                        CompactionCoverageBudget::unbounded(),
                    )
                    .await?
                    else {
                        return Err(too_large);
                    };
                    preparation = rebuilt;
                    continue;
                }
                // Rolling cannot shrink the request any further by rebuilding the
                // same plan, so report the budget failure instead of repeating it.
                if previous_input_tokens == Some(estimated_input_tokens) {
                    return Err(too_large);
                }
                let covered_payload_tokens = input
                    .covered_payload_token_estimate()
                    .map_err(|source| RuntimeError::Compaction { source })?;
                // The reserve is a share of the request input, so giving up one
                // token of covered history frees its own reserve as well. Solve
                // for the input the window can host instead of subtracting the
                // raw overshoot, which would give up far more history than needed.
                let allowed_input_tokens = reserve.allowed_input_tokens(
                    compactor_window_tokens,
                    input.resolved_budget().output_token_limit(),
                );
                let Some(tightened) = tightened_covered_budget(
                    covered_payload_tokens,
                    estimated_input_tokens,
                    allowed_input_tokens,
                ) else {
                    return Err(too_large);
                };
                tightening_attempts += 1;
                if tightening_attempts > MAX_COMPACTION_FIT_ATTEMPTS {
                    return Err(too_large);
                }
                tracing::debug!(
                    event = "runtime.compaction.request_refit",
                    session_id = inner.session_id.as_str(),
                    attempt,
                    compactor_window_tokens,
                    estimated_input_tokens,
                    max_output_tokens,
                    covered_payload_tokens,
                    tightened_covered_payload_tokens = tightened,
                    "compaction window cannot host the checkpoint text budget and reasoning reserve; retaining more raw history"
                );
                let coverage = CompactionCoverageBudget::limited(tightened);
                tightened_coverage = true;
                degradation_reason = Some("covered_window_tightened");
                previous_input_tokens = Some(estimated_input_tokens);
                let Some(rebuilt) = rebuild_preparation(inner, budget, shape, coverage).await?
                else {
                    return Err(too_large);
                };
                preparation = rebuilt;
                continue;
            }
        };
        trace_compaction_request(
            inner,
            provider.as_ref(),
            &request,
            budget,
            attempt,
            mode,
            degradation_reason,
        );
        // One gate owns the invariant: the fitter only decides which covered
        // window to try, and this check decides whether the request may be sent.
        validate_compaction_model_window(&request, compactor_window_tokens, reasoning_tokens)?;
        return Ok(CompactionAttempt::Generate(CompactionPlan {
            compactor_window_tokens,
            input: Box::new(input),
            request,
            reserve,
            mode,
        }));
    }
}

/// Rebuilds the preparation for one shape and coverage.
pub(super) async fn rebuild_preparation(
    inner: &Arc<RuntimeInner>,
    budget: &CompactionRequestBudget,
    shape: CompactionShape,
    coverage: CompactionCoverageBudget,
) -> Result<Option<CompactionPreparation>, RuntimeError> {
    let session = inner.session.lock().await;
    build_preparation_for_shape(
        &session,
        budget.policy,
        budget.resolved_budget,
        budget.window_budget,
        shape,
        coverage,
    )
}
