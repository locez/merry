//! Generating and installing one compaction candidate.

use super::fit::ReservePolicy;
use super::install::install_summary_compaction_transactionally;
use super::plan::{MAX_COMPACTION_TRUNCATION_REFITS, fit_compaction_plan, rebuild_preparation};
use super::{
    CompactionAttempt, CompactionPlan, CompactionRequestBudget, RuntimeInner,
    compaction_cancelled_before_request,
};
use crate::{
    CompactionOutcome, RuntimeError, RuntimeModelRole,
    compaction::{
        CompactionCandidateCall, CompactionCoverageBudget, CompactionRequestMode,
        format_continuation, generate_validated_compaction_candidate, request_has_media,
    },
    events::ActiveStepPermit,
};
use merry_llm::{ModelRetryEvent, ModelStreamContext, ProviderErrorKind, ReasoningEffort};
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
    let mut truncation_refits = 0;
    let mut used_payload_fallback = false;
    loop {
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
            Err((error, kind))
                if plan.mode == CompactionRequestMode::Append
                    && !used_payload_fallback
                    && can_fallback_to_payload(kind, &plan.request) =>
            {
                used_payload_fallback = true;
                let opts = (
                    plan.reserve,
                    ReservePolicy::BestEffort,
                    Some(CompactionRequestMode::Payload),
                );
                let Some(next_plan) =
                    refit_plan(inner, budget, reasoning_effort, opts, &token).await?
                else {
                    return Err(error);
                };
                tracing::debug!(event = "runtime.compaction.payload_fallback", session_id = inner.session_id.as_str(), %error, "compaction append failed; retrying in payload mode");
                plan = next_plan;
            }
            Err((RuntimeError::CompactionModelTruncated { message }, _)) => {
                truncation_refits += 1;
                let previous_output_tokens =
                    plan.request.generation().max_output_tokens().unwrap_or(0);
                if truncation_refits > MAX_COMPACTION_TRUNCATION_REFITS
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
                let opts = (next_reserve, ReservePolicy::Required, Some(plan.mode));
                let Some(next_plan) =
                    refit_plan(inner, budget, reasoning_effort, opts, &token).await?
                else {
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
                    attempt = truncation_refits,
                    reserve_percent = next_reserve.percent(),
                    message,
                    "compaction output was truncated; retrying with a larger reasoning reserve and a smaller covered window"
                );
                plan = next_plan;
            }
            Err((error, _)) => return Err(error),
        }
    }
}

fn can_fallback_to_payload(kind: Option<ProviderErrorKind>, req: &merry_llm::ModelRequest) -> bool {
    matches!(
        kind,
        Some(ProviderErrorKind::PayloadTooLarge | ProviderErrorKind::ContextLengthExceeded)
    ) || (matches!(
        kind,
        Some(ProviderErrorKind::InvalidRequest | ProviderErrorKind::FileNotFound)
    ) && request_has_media(req))
}

async fn refit_plan(
    inner: &Arc<RuntimeInner>,
    budget: &CompactionRequestBudget,
    effort: Option<&ReasoningEffort>,
    opts: (
        crate::compaction::CompactionReasoningReserve,
        ReservePolicy,
        Option<CompactionRequestMode>,
    ),
    token: &CancellationToken,
) -> Result<Option<CompactionPlan>, RuntimeError> {
    let cov = CompactionCoverageBudget::unbounded();
    let Some(rebuilt) = rebuild_preparation(inner, budget, budget.shape, cov).await? else {
        return Ok(None);
    };
    match fit_compaction_plan(inner, rebuilt, budget, effort, opts, token).await? {
        CompactionAttempt::Generate(plan) => Ok(Some(plan)),
        CompactionAttempt::ArchiveOnly { .. } => Ok(None),
    }
}
