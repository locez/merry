//! Reuses the primary request compiler for manually requested compaction.

use super::{CompactionRequestBudget, RuntimeInner};
use crate::{
    CitationCompactionPolicy, RuntimeError, RuntimeModelRole, StepInput,
    compaction::CompactionRequestSource,
    runtime::provider_request::{
        FixedDynamicTokenInput, compile_step_request_from_inputs,
        estimate_compaction_fixed_dynamic_tokens, request_context_budget_with_threshold,
        step_request_inputs_from_session,
    },
};
use merry_llm::GenerationConfig;

/// Compiles the session and budgets the destination request for manual compaction.
pub(super) async fn manual_compaction_budget(
    inner: &RuntimeInner,
    policy: CitationCompactionPolicy,
) -> Result<CompactionRequestBudget, RuntimeError> {
    let config = inner.model_config(RuntimeModelRole::Primary).await.ok_or(
        RuntimeError::MissingModelProvider {
            role: RuntimeModelRole::Primary.as_str(),
        },
    )?;
    let (inputs, history_ids) = {
        let session = inner.session.lock().await;
        (
            step_request_inputs_from_session(&session, inner.workspace_writable())?
                .with_memory_context(inner.memory.frozen_context.clone()),
            session.provider_transcript_history_ids(),
        )
    };
    let input = StepInput::no_new_user_input();
    let tools = inner.visible_tool_specs();
    let generation = GenerationConfig::default()
        .resolve_parallel_tool_calls(config.provider().capabilities())
        .map_err(|error| RuntimeError::CompactionModelRequest {
            message: error.to_string(),
        })?;
    let provider = config.provider();
    let file_store = provider.file_store();
    let cancel = tokio_util::sync::CancellationToken::new();
    let (resolved_media, force_payload_mode) = match crate::media::resolve_step_media(
        inner,
        &inputs.transcript,
        &[],
        provider.capabilities().media(),
        file_store.as_ref(),
        &cancel,
        false,
    )
    .await
    {
        Ok((resolved, _)) => (resolved, false),
        Err(error) => {
            tracing::warn!(session_id = %inner.session_id, %error, "manual compaction media fallback");
            (
                crate::media::demote_transcript_media(&inputs.transcript),
                true,
            )
        }
    };
    let request = compile_step_request_from_inputs(
        &input,
        config.model(),
        &inputs,
        tools.clone(),
        generation.clone(),
        &inner.models,
        None,
        Some(&resolved_media),
    )
    .map_err(|error| RuntimeError::CompactionModelRequest {
        message: error.to_string(),
    })?;
    let fixed_tokens = estimate_compaction_fixed_dynamic_tokens(FixedDynamicTokenInput {
        input: &input,
        model: config.model(),
        inputs: &inputs,
        tool_specs: tools,
        generation_config: generation,
        prompt_profile: &inner.models.prompt_profile,
        progress_commentary: inner.models.progress_commentary,
        resolved_media: Some(&resolved_media),
    })
    .map_err(|error| RuntimeError::CompactionModelRequest {
        message: error.to_string(),
    })?;
    let context_window_override = inner
        .models
        .context_window_tokens
        .read()
        .await
        .map(std::num::NonZeroU64::get);
    let compaction_threshold_percent = inner
        .models
        .automatic_compaction
        .read()
        .await
        .trigger_threshold_percent();
    let request_budget = request_context_budget_with_threshold(
        config.provider().capabilities(),
        &request,
        context_window_override,
        config.catalog_context_window(),
        inner
            .session
            .lock()
            .await
            .token_estimate_scale(config.provider().name(), &request),
        compaction_threshold_percent,
        0,
    )?;
    let source = CompactionRequestSource::new(request, &history_ids, 0).map_err(|error| {
        RuntimeError::CompactionModelRequest {
            message: error.to_string(),
        }
    })?;
    let mut budget = CompactionRequestBudget::new(source, policy, &request_budget, fixed_tokens)?;
    budget.force_payload_mode = force_payload_mode;
    Ok(budget)
}
