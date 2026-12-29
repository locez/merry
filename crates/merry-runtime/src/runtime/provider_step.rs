mod consume;

use super::auto_compaction::{
    CompactionPhase, CompactionPhaseOutcome, CompactionProgress, reduce_context_over_threshold,
};
use super::journal_emission::{
    send_cancelled_event, send_compaction_completed_event, send_failed_event,
    trace_provider_step_cancelled, trace_provider_step_failed,
};
use super::model_output::{diagnostic_from_model_error, is_cancelled_model_error};
use super::model_turn_lifecycle::{
    InProgressModelTurnGuard, cancel_model_turn, fail_model_turn, fail_model_turn_with_rollback,
};
use super::provider_request::{
    compile_step_request_from_inputs, estimate_first_step_ephemeral_tokens,
    request_context_budget_with_threshold, step_request_compile_diagnostic,
    step_request_inputs_from_session, step_usage_context_snapshot, trace_provider_request,
    trace_provider_request_budget_unavailable,
};
use super::provider_stream::{stream_model_with_retry_policy, wait_for_retrying_stream_setup};

use super::{DIAGNOSTIC_TOOL_CALL_RESULT_REQUIRED, RuntimeInner, diagnostic_from_text};

use crate::{
    CheckpointDecision, StoredMediaRef,
    events::{ActiveStepPermit, RuntimeJournalEventBatch, RuntimeRateUpdateSender},
    media::{ingest_user_messages, resolve_step_media, transcript_item_media},
    model_config::ModelProviderConfig,
    step::{ResolvedStepMedia, StepInput},
};
use merry_llm::{GenerationConfig, ModelFileStore, ModelStreamContext, ProviderErrorKind};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

async fn has_unresolved_pending_tool_calls(inner: &RuntimeInner) -> bool {
    let session = inner.session.lock().await;
    matches!(
        session.turn_phase(),
        crate::session::SessionTurnPhase::AwaitingToolResults
    )
}

pub(super) struct ProviderStepControl<'a> {
    token: &'a CancellationToken,
    active_permit: &'a ActiveStepPermit,
    rate_sender: &'a RuntimeRateUpdateSender,
    step_sequence: u64,
    compaction_user_context: Option<String>,
}

impl<'a> ProviderStepControl<'a> {
    pub(super) const fn new(
        token: &'a CancellationToken,
        active_permit: &'a ActiveStepPermit,
        rate_sender: &'a RuntimeRateUpdateSender,
        step_sequence: u64,
        compaction_user_context: Option<String>,
    ) -> Self {
        Self {
            token,
            active_permit,
            rate_sender,
            step_sequence,
            compaction_user_context,
        }
    }
}

pub(super) async fn run_provider_step(
    inner: &Arc<RuntimeInner>,
    sender: &mpsc::Sender<RuntimeJournalEventBatch>,
    control: ProviderStepControl<'_>,
    input: StepInput,
    generation_config: GenerationConfig,
    resolved_final_output: Option<crate::final_output::ResolvedFinalOutputContract>,
    provider_config: ModelProviderConfig,
) {
    let ProviderStepControl {
        token,
        active_permit,
        rate_sender,
        step_sequence,
        compaction_user_context,
    } = control;
    if has_unresolved_pending_tool_calls(inner).await {
        tracing::debug!(
            category = "unresolved_pending_tool_gate",
            diagnostic_code = DIAGNOSTIC_TOOL_CALL_RESULT_REQUIRED,
            "runtime provider step gated by unresolved pending tool call"
        );
        let diagnostic = diagnostic_from_text(
            DIAGNOSTIC_TOOL_CALL_RESULT_REQUIRED,
            "a pending tool call must be resolved before the next provider step",
        );
        trace_provider_step_failed(&diagnostic);
        let _ = send_failed_event(inner, sender, token, diagnostic).await;
        return;
    }

    if token.is_cancelled() {
        trace_provider_step_cancelled();
        let _ = send_cancelled_event(inner, sender).await;
        return;
    }

    let request_inputs = {
        let mut session = inner.session.lock().await;
        if token.is_cancelled() {
            drop(session);
            trace_provider_step_cancelled();
            let _ = send_cancelled_event(inner, sender).await;
            return;
        }
        let request_inputs =
            match step_request_inputs_from_session(&session, inner.workspace_writable()) {
                Ok(inputs) => inputs,
                Err(error) => {
                    let diagnostic = diagnostic_from_text(
                        "transcript_artifact",
                        format!("transcript artifact could not be read: {error}"),
                    );
                    drop(session);
                    trace_provider_step_failed(&diagnostic);
                    let _ = send_failed_event(inner, sender, token, diagnostic).await;
                    return;
                }
            };
        session.plan_state_mut().record_prompt_delivered();
        request_inputs
    };
    let mut request_inputs =
        request_inputs.with_memory_context(inner.memory.frozen_context.clone());
    let provider = provider_config.provider();
    let generation_config =
        match generation_config.resolve_parallel_tool_calls(provider.capabilities()) {
            Ok(generation_config) => generation_config,
            Err(error) => {
                let diagnostic = diagnostic_from_text(
                    "provider_parallel_tool_calls_unsupported",
                    error.to_string(),
                );
                trace_provider_step_failed(&diagnostic);
                let _ = send_failed_event(inner, sender, token, diagnostic).await;
                return;
            }
        };
    let mut tool_specs = inner.visible_tool_specs();
    let response_format = match resolved_final_output.as_ref() {
        Some(resolved)
            if resolved.mode() == crate::final_output::ResolvedStructuredOutputMode::Tool =>
        {
            tool_specs.push(resolved.contract().tool_spec().clone());
            None
        }
        Some(resolved) => match resolved.response_format() {
            Ok(format) => format,
            Err(error) => {
                let diagnostic = diagnostic_from_text("model_request", error.to_string());
                trace_provider_step_failed(&diagnostic);
                let _ = send_failed_event(inner, sender, token, diagnostic).await;
                return;
            }
        },
        None => None,
    };
    if !tool_specs.is_empty() && !provider.capabilities().supports_tool_calls() {
        let diagnostic = diagnostic_from_text(
            "provider_tool_calls_unsupported",
            format!(
                "provider {} does not support tool calls required by runtime tools",
                provider.name()
            ),
        );
        trace_provider_step_failed(&diagnostic);
        let _ = send_failed_event(inner, sender, token, diagnostic).await;
        return;
    }
    tracing::debug!(
        category = "transcript_and_tools",
        transcript_item_count = request_inputs.transcript.len(),
        tool_spec_count = tool_specs.len(),
        "runtime provider request inputs counted"
    );

    let ingested_user_messages =
        match ingest_user_messages(inner, input.user_messages_for_history()).await {
            Ok(msgs) => msgs,
            Err(error) => {
                let diagnostic = diagnostic_from_text("media_ingest", error.to_string());
                trace_provider_step_failed(&diagnostic);
                let _ = send_failed_event(inner, sender, token, diagnostic).await;
                return;
            }
        };

    let file_store = provider.file_store();
    let req_ctx = StepReqCtx {
        inner,
        input: &input,
        model: provider_config.model(),
        ingested: &ingested_user_messages,
        tool_specs: &tool_specs,
        generation_config: &generation_config,
        response_format: &response_format,
        caps: provider.capabilities().media(),
        file_store: file_store.as_ref(),
        token,
    };
    let (mut request, mut resolved_media, mut used_provider_files) =
        match req_ctx.compile(&request_inputs, false).await {
            Ok(res) => {
                tracing::debug!(
                    category = "model_request_compiled",
                    "runtime model request compiled"
                );
                res
            }
            Err(diagnostic) => {
                trace_provider_step_failed(&diagnostic);
                let _ = send_failed_event(inner, sender, token, diagnostic).await;
                return;
            }
        };

    // Read the compaction policy once for this step instead of re-locking per
    // compaction attempt.
    let compaction_config = inner.models.automatic_compaction.read().await.clone();
    let automatic_compaction_enabled = compaction_config.is_enabled();
    let automatic_policy = compaction_config.policy();
    let compaction_reasoning_effort = compaction_config.reasoning_effort().cloned();
    let compaction_threshold_percent = compaction_config.trigger_threshold_percent();
    let compaction_prompt = compaction_config.prompt().clone();

    let context_window_override = inner
        .models
        .context_window_tokens
        .read()
        .await
        .map(std::num::NonZeroU64::get);
    let first_step_ephemeral_tokens = estimate_first_step_ephemeral_tokens(&input);
    let mut token_estimate_scale = inner
        .session
        .lock()
        .await
        .token_estimate_scale(provider.name(), &request);
    let mut request_budget = request_context_budget_with_threshold(
        provider.capabilities(),
        &request,
        context_window_override,
        provider_config.catalog_context_window(),
        token_estimate_scale,
        compaction_threshold_percent,
        first_step_ephemeral_tokens,
    );
    if let Err(error) = &request_budget {
        trace_provider_request_budget_unavailable(
            inner.session_id.as_str(),
            provider.name().as_str(),
            &request,
            error,
        );
        if automatic_compaction_enabled {
            let diagnostic = diagnostic_from_text(
                "auto_compaction",
                format!(
                    "cannot confirm request budget before automatic context reduction: {error}"
                ),
            );
            trace_provider_step_failed(&diagnostic);
            let _ = send_failed_event(inner, sender, token, diagnostic).await;
            return;
        }
    }
    if automatic_compaction_enabled
        && let Ok(initial_budget) = &request_budget
        && matches!(initial_budget.decision, CheckpointDecision::Compact)
    {
        // Rolling compaction: each pass covers as much history as the compaction
        // window can host, and passes continue until the recompiled request lands
        // under the destination body target. Crossing the compact-at threshold
        // starts the work; finishing it requires the preferred tail, not merely
        // dropping below the trigger.
        let mut current_budget = *initial_budget;
        let mut progress = CompactionProgress::new(current_budget.dynamic_body_estimated_tokens);
        loop {
            let outcome = reduce_context_over_threshold(
                inner,
                sender,
                rate_sender,
                token,
                active_permit,
                CompactionPhase {
                    policy: automatic_policy,
                    reasoning_effort: compaction_reasoning_effort.as_ref(),
                    prompt: &compaction_prompt,
                    user_context: compaction_user_context.as_deref(),
                    request_budget: &current_budget,
                    input: &input,
                    request_inputs: &request_inputs,
                    tool_specs: tool_specs.clone(),
                    generation_config: generation_config.clone(),
                    primary_model: provider_config.model(),
                    request: &request,
                    resolved_media: &resolved_media,
                },
            )
            .await;
            let (replacement_outcome, target_dynamic_body_tokens) = match outcome {
                CompactionPhaseOutcome::Continue {
                    replacement,
                    target_dynamic_body_tokens,
                } => (replacement, target_dynamic_body_tokens),
                CompactionPhaseOutcome::Aborted => return,
            };
            let installed_replacement = replacement_outcome.is_some();

            let refreshed = {
                let mut session = inner.session.lock().await;
                if installed_replacement {
                    session.plan_state_mut().reset_after_compaction();
                }
                step_request_inputs_from_session(&session, inner.workspace_writable())
            };
            request_inputs = match refreshed {
                Ok(inputs) => inputs.with_memory_context(inner.memory.frozen_context.clone()),
                Err(error) => {
                    let diagnostic =
                        diagnostic_from_text("auto_compaction_projection", error.to_string());
                    trace_provider_step_failed(&diagnostic);
                    let _ = send_failed_event(inner, sender, token, diagnostic).await;
                    return;
                }
            };
            (request, resolved_media, used_provider_files) =
                match req_ctx.compile(&request_inputs, false).await {
                    Ok(res) => res,
                    Err(diagnostic) => {
                        trace_provider_step_failed(&diagnostic);
                        let _ = send_failed_event(inner, sender, token, diagnostic).await;
                        return;
                    }
                };
            token_estimate_scale = inner
                .session
                .lock()
                .await
                .token_estimate_scale(provider.name(), &request);
            request_budget = request_context_budget_with_threshold(
                provider.capabilities(),
                &request,
                context_window_override,
                provider_config.catalog_context_window(),
                token_estimate_scale,
                compaction_threshold_percent,
                first_step_ephemeral_tokens,
            );
            current_budget = match &request_budget {
                Ok(budget) => *budget,
                Err(error) => {
                    trace_provider_request_budget_unavailable(
                        inner.session_id.as_str(),
                        provider.name().as_str(),
                        &request,
                        error,
                    );
                    let diagnostic = diagnostic_from_text(
                        "auto_compaction",
                        format!(
                            "cannot confirm request budget after automatic context reduction: {error}"
                        ),
                    );
                    trace_provider_step_failed(&diagnostic);
                    let _ = send_failed_event(inner, sender, token, diagnostic).await;
                    return;
                }
            };

            let compaction_event_sent = match replacement_outcome {
                Some(outcome) => {
                    send_compaction_completed_event(
                        inner,
                        sender,
                        token,
                        outcome.checkpoint_id().as_str().to_owned(),
                        outcome.covered_history_item_count(),
                    )
                    .await
                }
                None => true,
            };
            if !compaction_event_sent {
                return;
            }

            match progress.observe(
                current_budget.dynamic_body_estimated_tokens,
                target_dynamic_body_tokens,
                current_budget.budget.body_budget_tokens(),
                installed_replacement,
            ) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => {
                    let diagnostic = diagnostic_from_text("auto_compaction", error.to_string());
                    trace_provider_step_failed(&diagnostic);
                    let _ = send_failed_event(inner, sender, token, diagnostic).await;
                    return;
                }
            }
        }
    }
    inner
        .trajectory
        .observe_model_request(&request, step_sequence);
    let usage_context_snapshot =
        step_usage_context_snapshot(request_budget.as_ref().ok(), automatic_compaction_enabled);
    let request_token_observation = crate::token_estimate::RequestTokenObservation::new(
        provider.name(),
        &request,
        crate::token_estimate::ReasoningTokenAccounting::from_capabilities(provider.capabilities()),
    );
    let sent_continuation_count = request.continuations().len();

    let turn_id = {
        let mut session = inner.session.lock().await;
        if token.is_cancelled() {
            drop(session);
            trace_provider_step_cancelled();
            let _ = send_cancelled_event(inner, sender).await;
            return;
        }
        match session.begin_model_turn_at_sequence(step_sequence) {
            Ok(turn_id) => turn_id,
            Err(error) => {
                drop(session);
                let diagnostic = diagnostic_from_text("model_turn_begin", error.to_string());
                trace_provider_step_failed(&diagnostic);
                let _ = send_failed_event(inner, sender, token, diagnostic).await;
                return;
            }
        }
    };
    let _model_turn_guard = InProgressModelTurnGuard::new(Arc::clone(inner), turn_id);

    let (first_user_turn, user_record_result) = {
        let mut session = inner.session.lock().await;
        if token.is_cancelled() {
            let _ = session.abort_model_turn(turn_id);
            drop(session);
            trace_provider_step_cancelled();
            let _ = send_cancelled_event(inner, sender).await;
            return;
        }
        let first_user_turn = session.user_message_count() == 0;
        let recorded = ingested_user_messages.iter().try_for_each(|(text, media)| {
            session.record_user_message_stored(turn_id, text, media.clone())
        });
        (first_user_turn, recorded)
    };
    if let Err(error) = user_record_result {
        let diagnostic = diagnostic_from_text("transcript_record", error.to_string());
        fail_model_turn(inner, sender, token, turn_id, diagnostic).await;
        return;
    }
    if first_user_turn {
        super::session_topic::schedule(inner).await;
    }

    let has_historical_media = request_inputs
        .transcript
        .iter()
        .any(|item| !transcript_item_media(item).is_empty());
    for attempt in 0..2 {
        let allow_404_retry = attempt == 0 && !used_provider_files.is_empty();
        let stream_context = ModelStreamContext::new(token.clone())
            .with_session_id(inner.session_id.clone())
            .with_prompt_cache_key(inner.models.prompt_cache_key.clone());
        let (retry_event_sender, mut retry_event_receiver) = mpsc::channel(8);
        trace_provider_request(
            inner.session_id.as_str(),
            provider.name().as_str(),
            &request,
            sent_continuation_count,
            request_budget.as_ref().ok(),
        );
        let stream_result = wait_for_retrying_stream_setup(
            inner,
            sender,
            token,
            stream_model_with_retry_policy(
                Arc::clone(&provider),
                provider_config.retry_policy(),
                request.clone(),
                stream_context,
                Some(retry_event_sender),
            ),
            &mut retry_event_receiver,
        )
        .await;

        let Some(stream_result) = stream_result else {
            cancel_model_turn(inner, sender, turn_id).await;
            return;
        };

        let retry_error = match stream_result {
            Ok(stream) => {
                consume::consume_model_stream(
                    inner,
                    sender,
                    rate_sender,
                    token,
                    consume::ModelStreamRun {
                        stream,
                        retry_event_receiver,
                        turn_id,
                        usage_context_snapshot: usage_context_snapshot.clone(),
                        request_token_observation: request_token_observation.clone(),
                        resolved_final_output: resolved_final_output.clone(),
                        allow_file_not_found_retry: allow_404_retry,
                    },
                )
                .await
            }
            Err(error) => Some(error),
        };
        let Some(error) = retry_error else {
            return;
        };
        let kind = error.kind();
        let retry_demote =
            kind == ProviderErrorKind::PayloadTooLarge && attempt == 0 && has_historical_media;
        if (allow_404_retry && kind == ProviderErrorKind::FileNotFound) || retry_demote {
            if !retry_demote {
                let _ = inner
                    .media
                    .file_cache
                    .invalidate_many(&used_provider_files)
                    .await;
                used_provider_files.clear();
            }
            match req_ctx.compile(&request_inputs, retry_demote).await {
                Ok((req, _, used)) => {
                    (request, used_provider_files) = (req, used);
                    continue;
                }
                Err(diag) => {
                    fail_model_turn_with_rollback(
                        inner,
                        sender,
                        token,
                        turn_id,
                        diag,
                        retry_demote,
                    )
                    .await;
                    return;
                }
            }
        }
        if is_cancelled_model_error(&error) {
            cancel_model_turn(inner, sender, turn_id).await;
        } else {
            let rollback = kind == ProviderErrorKind::PayloadTooLarge;
            let diag = diagnostic_from_model_error(error);
            fail_model_turn_with_rollback(inner, sender, token, turn_id, diag, rollback).await;
        }
        return;
    }
}

struct StepReqCtx<'a> {
    inner: &'a RuntimeInner,
    input: &'a StepInput,
    model: &'a merry_llm::ModelName,
    ingested: &'a [(String, Vec<StoredMediaRef>)],
    tool_specs: &'a [merry_core::ToolSpec],
    generation_config: &'a GenerationConfig,
    response_format: &'a Option<merry_llm::ModelResponseFormat>,
    caps: &'a merry_llm::MediaCapabilities,
    file_store: Option<&'a Arc<dyn ModelFileStore>>,
    token: &'a CancellationToken,
}

impl StepReqCtx<'_> {
    async fn compile(
        &self,
        inputs: &super::provider_request::StepRequestInputs,
        demote_historical: bool,
    ) -> Result<
        (
            merry_llm::ModelRequest,
            ResolvedStepMedia,
            Vec<(String, String)>,
        ),
        merry_core::ErrorInfo,
    > {
        let (resolved, used) = resolve_step_media(
            self.inner,
            &inputs.transcript,
            self.ingested,
            self.caps,
            self.file_store,
            self.token,
            demote_historical,
        )
        .await
        .map_err(|e| diagnostic_from_text("media_resolve", e.to_string()))?;
        let request = compile_step_request_from_inputs(
            self.input,
            self.model,
            inputs,
            self.tool_specs.to_vec(),
            self.generation_config.clone(),
            &self.inner.models,
            self.response_format.clone(),
            Some(&resolved),
        )
        .map_err(|e| step_request_compile_diagnostic(&e))?;
        Ok((request, resolved, used))
    }
}
