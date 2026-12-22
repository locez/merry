//! Generating and installing one compaction candidate.

use super::fit::ReservePolicy;
use super::install::install_summary_compaction_transactionally;
use super::plan::{MAX_COMPACTION_TRUNCATION_REFITS, fit_compaction_plan};
use super::{
    CompactionAttempt, CompactionPlan, CompactionRequestBudget, RuntimeInner,
    compaction_cancelled_before_request,
};
use crate::{
    CompactionOutcome, RuntimeError, RuntimeModelRole,
    compaction::{
        CompactionCandidateCall, CompactionCoverageBudget, format_continuation,
        generate_validated_compaction_candidate,
    },
    events::ActiveStepPermit,
};
use merry_llm::{ModelRetryEvent, ModelStreamContext, ReasoningEffort};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
pub(in crate::runtime) async fn generate_and_install_compaction(
    inner: &Arc<RuntimeInner>,
    plan: CompactionPlan,
    budget: &CompactionRequestBudget,
    reasoning_effort: Option<&ReasoningEffort>,
    token: CancellationToken,
    active_permit: &ActiveStepPermit,
    retry_events: Option<mpsc::Sender<ModelRetryEvent>>,
) -> Result<CompactionOutcome, RuntimeError> {
    let provider_config = inner
        .model_config_with_primary_fallback(RuntimeModelRole::ContextCompaction)
        .await
        .ok_or(RuntimeError::MissingModelProvider {
            role: RuntimeModelRole::ContextCompaction.as_str(),
        })?;
    let provider = provider_config.provider();
    let retry_policy = provider_config.retry_policy();
    let mut plan = plan;
    let mut attempt = 0;
    loop {
        attempt += 1;
        if token.is_cancelled() {
            return Err(compaction_cancelled_before_request());
        }
        let stream_context = ModelStreamContext::new(token.clone())
            .with_session_id(inner.session_id.clone())
            .with_prompt_cache_key(inner.models.prompt_cache_key.clone());
        match generate_validated_compaction_candidate(CompactionCandidateCall {
            provider: provider.clone(),
            retry_policy,
            request: plan.request.as_ref().clone(),
            stream_context,
            input: &plan.input,
            compactor_window_tokens: plan.compactor_window_tokens,
            session_id: &inner.session_id,
            token: &token,
            retry_events: retry_events.clone(),
        })
        .await
        {
            Ok(cleaned_summary) => {
                let segment_hint = match (
                    inner
                        .persistence
                        .store
                        .as_ref()
                        .filter(|s| s.supports_blobs()),
                    inner.persistence.history_retention.archive_config(),
                ) {
                    (Some(store), Some(cfg))
                        if cfg.export_markdown()
                            && let Some(archive_dir) =
                                store.local_archive_dir(&inner.session_id) =>
                    {
                        Some(format!(
                            "Archived rollouts of compacted history are in {}/seg_*.md. \
                             See {}/INDEX.md for time ranges, summaries, and keywords. \
                             Use read_file to recover exact code, paths, or tool output when this summary is not enough. Do not modify these files.",
                            archive_dir.display(),
                            archive_dir.display(),
                        ))
                    }
                    _ => None,
                };
                let continuation = format_continuation(&cleaned_summary, segment_hint.as_deref());
                return install_summary_compaction_transactionally(
                    Arc::clone(inner),
                    *plan.input,
                    &continuation,
                    token,
                    active_permit.clone(),
                )
                .await;
            }
            Err(RuntimeError::CompactionModelTruncated { message }) => {
                let previous_output_tokens =
                    plan.request.generation().max_output_tokens().unwrap_or(0);
                if attempt > MAX_COMPACTION_TRUNCATION_REFITS
                    || provider
                        .capabilities()
                        .max_output_tokens()
                        .is_some_and(|limit| previous_output_tokens >= limit)
                {
                    return Err(RuntimeError::CompactionModelTruncated { message });
                }
                let next_reserve = plan.reserve.degraded();
                if next_reserve == plan.reserve {
                    return Err(RuntimeError::CompactionModelTruncated { message });
                }
                // The reserve grew, so the covered window has to shrink for the
                // window to host it. Re-planning from the untightened budget lets
                // the fit loop find that covered window.
                let rebuilt = {
                    let session = inner.session.lock().await;
                    super::build_preparation_for_shape(
                        &session,
                        budget.policy,
                        budget.resolved_budget,
                        budget.window_budget,
                        budget.shape,
                        CompactionCoverageBudget::unbounded(),
                    )?
                };
                let Some(rebuilt) = rebuilt else {
                    return Err(RuntimeError::CompactionModelTruncated { message });
                };
                let CompactionAttempt::Generate(next_plan) = fit_compaction_plan(
                    inner,
                    rebuilt,
                    budget,
                    reasoning_effort,
                    next_reserve,
                    ReservePolicy::Required,
                    &token,
                )
                .await?
                else {
                    // Archiving tool results cannot fix a truncated checkpoint, and
                    // installing it here would silently change the reduction the
                    // caller announced.
                    return Err(RuntimeError::CompactionModelTruncated { message });
                };
                if next_plan
                    .request
                    .generation()
                    .max_output_tokens()
                    .unwrap_or(0)
                    <= previous_output_tokens
                {
                    return Err(RuntimeError::CompactionModelTruncated { message });
                }
                tracing::debug!(
                    event = "runtime.compaction.truncation_refit",
                    session_id = inner.session_id.as_str(),
                    attempt,
                    reserve_percent = next_reserve.percent(),
                    message,
                    "compaction output was truncated; retrying with a larger reasoning reserve and a smaller covered window"
                );
                plan = next_plan;
            }
            Err(error) => return Err(error),
        }
    }
}
