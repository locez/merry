//! One caller-requested reduction, rolling as needed to reach the destination budget.

use super::{
    CompactionAttempt, CompactionProgress, RuntimeInner, compaction_cancelled_before_request,
    compaction_preparation_for_budget, generate_and_install_compaction, manual_compaction_budget,
    plan_compaction_attempt,
};
use crate::{CitationCompactionPolicy, CompactionOutcome, RuntimeError, events::ActiveStepPermit};
use merry_llm::ModelRetryEvent;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(in crate::runtime) async fn compact_context_once_inner(
    inner: &Arc<RuntimeInner>,
    policy: CitationCompactionPolicy,
    user_context: Option<String>,
    token: CancellationToken,
    active_permit: ActiveStepPermit,
    mut started_notify: Option<oneshot::Sender<()>>,
    retry_events: Option<mpsc::Sender<ModelRetryEvent>>,
) -> Result<Option<CompactionOutcome>, RuntimeError> {
    if token.is_cancelled() {
        return Err(compaction_cancelled_before_request());
    }

    // Manual compaction uses the runtime's compaction reasoning level and prompt config,
    // not the caller's primary-model generation config, resolved once per invocation.
    let (reasoning_effort, prompt) = {
        let config = inner.models.automatic_compaction.read().await;
        (config.reasoning_effort().cloned(), config.prompt().clone())
    };
    let mut budget = manual_compaction_budget(inner, policy)
        .await?
        .with_prompt(prompt.clone())
        .with_user_context(user_context.clone());
    let mut progress = CompactionProgress::new(budget.dynamic_body_estimated_tokens);
    let mut outcome: Option<CompactionOutcome> = None;
    loop {
        if token.is_cancelled() {
            return Err(compaction_cancelled_before_request());
        }
        let Some(preparation) = compaction_preparation_for_budget(inner, &budget).await? else {
            if outcome.is_some() {
                progress.finish(
                    budget.dynamic_body_estimated_tokens,
                    budget.window_budget.max_dynamic_body_tokens(),
                )?;
            }
            return Ok(outcome);
        };
        let plan = match plan_compaction_attempt(
            inner,
            preparation,
            &budget,
            reasoning_effort.as_ref(),
            &token,
        )
        .await?
        {
            CompactionAttempt::ArchiveOnly { reason, .. } => {
                if let Some(error) = reason.budget_failure() {
                    return Err(error);
                }
                if outcome.is_some() {
                    progress.finish(
                        budget.dynamic_body_estimated_tokens,
                        budget.window_budget.max_dynamic_body_tokens(),
                    )?;
                }
                return Ok(outcome);
            }
            CompactionAttempt::Generate(plan) => plan,
        };
        if let Some(sender) = started_notify.take() {
            let _ = sender.send(());
        }
        let next = generate_and_install_compaction(
            inner,
            plan,
            &budget,
            reasoning_effort.as_ref(),
            token.clone(),
            &active_permit,
            retry_events.clone(),
        )
        .await?;
        outcome = Some(match outcome {
            Some(previous) => previous.followed_by(next)?,
            None => next,
        });
        budget = manual_compaction_budget(inner, policy)
            .await?
            .with_prompt(prompt.clone())
            .with_user_context(user_context.clone());
        if progress.observe(
            budget.dynamic_body_estimated_tokens,
            budget.target_dynamic_body_tokens(),
            budget.window_budget.max_dynamic_body_tokens(),
            true,
        )? {
            return Ok(outcome);
        }
    }
}
