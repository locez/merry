mod consume;

use super::auto_compaction::{
    CompactionPhase, CompactionPhaseOutcome, CompactionProgress, CompactionRequestBudget,
    compaction_preparation_for_budget, reduce_context_over_threshold,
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
    FixedDynamicTokenInput, RequestContextBudget, compile_step_request_from_inputs,
    estimate_compaction_fixed_dynamic_tokens, estimate_first_step_ephemeral_tokens,
    request_context_budget_with_threshold, step_request_compile_diagnostic,
    step_request_inputs_from_session, step_usage_context_snapshot, trace_provider_request,
    trace_provider_request_budget_unavailable,
};
use super::provider_stream::{stream_model_with_retry_policy, wait_for_retrying_stream_setup};

use super::{DIAGNOSTIC_TOOL_CALL_RESULT_REQUIRED, RuntimeInner, diagnostic_from_text};

use crate::{
    CheckpointDecision, CitationCompactionPolicy, ContextBudget, StoredMediaRef,
    context::resolve_context_window,
    events::{ActiveStepPermit, RuntimeJournalEventBatch, RuntimeRateUpdateSender},
    media::{ingest_user_messages, resolve_step_media, transcript_item_media},
    model_config::ModelProviderConfig,
    session::{ModelTurnId, ModelTurnStatus},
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

pub(crate) type LengthTruncationNotice = (Option<merry_llm::FinishDetail>, bool);
pub(crate) type LengthRecoveryTx = tokio::sync::oneshot::Sender<LengthTruncationNotice>;

pub(super) struct ProviderStepControl<'a> {
    token: &'a CancellationToken,
    active_permit: &'a ActiveStepPermit,
    rate_sender: &'a RuntimeRateUpdateSender,
    step_sequence: u64,
    compaction_user_context: Option<String>,
    length_recovery: Option<LengthRecoveryTx>,
}

impl<'a> ProviderStepControl<'a> {
    pub(super) fn new(
        token: &'a CancellationToken,
        active_permit: &'a ActiveStepPermit,
        rate_sender: &'a RuntimeRateUpdateSender,
        step_sequence: u64,
        compaction_user_context: Option<String>,
        length_recovery: Option<LengthRecoveryTx>,
    ) -> Self {
        Self {
            token,
            active_permit,
            rate_sender,
            step_sequence,
            compaction_user_context,
            length_recovery,
        }
    }
}

pub(super) async fn run_provider_step(
    inner: &Arc<RuntimeInner>,
    sender: &mpsc::Sender<RuntimeJournalEventBatch>,
    mut control: ProviderStepControl<'_>,
    input: StepInput,
    generation_config: GenerationConfig,
    resolved_final_output: Option<crate::final_output::ResolvedFinalOutputContract>,
    provider_config: ModelProviderConfig,
) {
    let mut length_recovery = control.length_recovery.take();
    let ProviderStepControl {
        token,
        step_sequence,
        ..
    } = control;
    if has_unresolved_pending_tool_calls(inner).await {
        tracing::debug!(
            category = "unresolved_pending_tool_gate",
            diagnostic_code = DIAGNOSTIC_TOOL_CALL_RESULT_REQUIRED,
            "runtime provider step gated by unresolved pending tool call"
        );
        return fail_step(
            inner,
            sender,
            token,
            DIAGNOSTIC_TOOL_CALL_RESULT_REQUIRED,
            "a pending tool call must be resolved before the next provider step",
        )
        .await;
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
        let inputs = match step_request_inputs_from_session(&session, inner.workspace_writable()) {
            Ok(inputs) => inputs,
            Err(e) => {
                drop(session);
                return fail_step(
                    inner,
                    sender,
                    token,
                    "transcript_artifact",
                    format!("transcript artifact could not be read: {e}"),
                )
                .await;
            }
        };
        session.plan_state_mut().record_prompt_delivered();
        inputs
    };
    let request_inputs = request_inputs.with_memory_context(inner.memory.frozen_context.clone());
    let provider = provider_config.provider();
    let generation_config =
        match generation_config.resolve_parallel_tool_calls(provider.capabilities()) {
            Ok(cfg) => cfg,
            Err(e) => {
                return fail_step(
                    inner,
                    sender,
                    token,
                    "provider_parallel_tool_calls_unsupported",
                    e.to_string(),
                )
                .await;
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
            Err(e) => return fail_step(inner, sender, token, "model_request", e.to_string()).await,
        },
        None => None,
    };
    if !tool_specs.is_empty() && !provider.capabilities().supports_tool_calls() {
        let msg = format!(
            "provider {} does not support tool calls required by runtime tools",
            provider.name()
        );
        return fail_step(inner, sender, token, "provider_tool_calls_unsupported", msg).await;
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
            Err(e) => return fail_step(inner, sender, token, "media_ingest", e.to_string()).await,
        };

    // Read the compaction policy once for this step instead of re-locking per compaction attempt.
    let compaction_config = inner.models.automatic_compaction.read().await.clone();
    let automatic_compaction_enabled = compaction_config.is_enabled();
    let context_window_override = inner
        .models
        .context_window_tokens
        .read()
        .await
        .map(std::num::NonZeroU64::get);
    let file_store = provider.file_store();
    let req_ctx = StepReqCtx {
        inner,
        sender,
        control: &control,
        input: &input,
        provider_config: &provider_config,
        ingested: &ingested_user_messages,
        tool_specs: &tool_specs,
        generation_config: &generation_config,
        response_format: &response_format,
        file_store: file_store.as_ref(),
        compaction: &compaction_config,
        context_window_override,
        first_step_ephemeral_tokens: estimate_first_step_ephemeral_tokens(&input),
    };
    let (request, resolved_media, used_provider_files) =
        match req_ctx.compile(&request_inputs, false).await {
            Ok(res) => {
                tracing::debug!(
                    category = "model_request_compiled",
                    "runtime model request compiled"
                );
                res
            }
            Err(diagnostic) => return req_ctx.emit_failed(diagnostic).await,
        };

    let request_budget = req_ctx.compute_budget(&request).await;
    if let Err(error) = &request_budget {
        trace_provider_request_budget_unavailable(
            inner.session_id.as_str(),
            provider.name().as_str(),
            &request,
            error,
        );
        if automatic_compaction_enabled {
            let msg = format!(
                "cannot confirm request budget before automatic context reduction: {error}"
            );
            return req_ctx.fail("auto_compaction", msg).await;
        }
    }
    let mut state = CompiledStepState {
        request_inputs,
        request,
        resolved_media,
        used_provider_files,
        request_budget,
    };
    if automatic_compaction_enabled
        && let Ok(initial_budget) = &state.request_budget
        && matches!(initial_budget.decision, CheckpointDecision::Compact)
    {
        let mut current_budget = *initial_budget;
        let mut progress = CompactionProgress::new(current_budget.dynamic_body_estimated_tokens);
        loop {
            let Some((new_budget, target_tokens, installed)) = req_ctx
                .run_compaction_pass(compaction_config.policy(), &current_budget, &mut state)
                .await
            else {
                return;
            };
            current_budget = new_budget;
            match progress.observe(
                current_budget.dynamic_body_estimated_tokens,
                target_tokens,
                current_budget.budget.body_budget_tokens(),
                installed,
            ) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => return req_ctx.fail("auto_compaction", error.to_string()).await,
            }
        }
    }

    let Some((mut turn_id, guard)) = req_ctx.open_turn().await else {
        return;
    };
    let mut turn_guard = Some(guard);

    for attempt in 0..2 {
        inner
            .trajectory
            .observe_model_request(&state.request, step_sequence);
        let usage_context_snapshot = step_usage_context_snapshot(
            state.request_budget.as_ref().ok(),
            automatic_compaction_enabled,
        );
        let request_token_observation = crate::token_estimate::RequestTokenObservation::new(
            provider.name(),
            &state.request,
            crate::token_estimate::ReasoningTokenAccounting::from_capabilities(
                provider.capabilities(),
            ),
        );
        let has_historical_media = state
            .request_inputs
            .transcript
            .iter()
            .any(|item| !transcript_item_media(item).is_empty());
        let allow_404_retry = attempt == 0 && !state.used_provider_files.is_empty();
        let stream_context = ModelStreamContext::new(token.clone())
            .with_session_id(inner.session_id.clone())
            .with_prompt_cache_key(inner.models.prompt_cache_key.clone());
        let (retry_event_sender, mut retry_event_receiver) = mpsc::channel(8);
        trace_provider_request(
            inner.session_id.as_str(),
            provider.name().as_str(),
            &state.request,
            state.request.continuations().len(),
            state.request_budget.as_ref().ok(),
        );
        let stream_result = wait_for_retrying_stream_setup(
            inner,
            sender,
            token,
            stream_model_with_retry_policy(
                Arc::clone(&provider),
                provider_config.retry_policy(),
                state.request.clone(),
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
                    control.rate_sender,
                    token,
                    consume::ModelStreamRun {
                        stream,
                        retry_event_receiver,
                        turn_id,
                        usage_context_snapshot,
                        request_token_observation,
                        resolved_final_output: resolved_final_output.clone(),
                        allow_file_not_found_retry: allow_404_retry,
                        length_recovery: &mut length_recovery,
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
        if attempt == 0
            && kind == ProviderErrorKind::ContextLengthExceeded
            && automatic_compaction_enabled
        {
            match req_ctx
                .try_emergency_compaction(&mut state, turn_id, &mut turn_guard)
                .await
            {
                Some(true) => match req_ctx.open_turn().await {
                    Some((id, guard)) => {
                        (turn_id, turn_guard) = (id, Some(guard));
                        continue;
                    }
                    None => return,
                },
                Some(false) => {
                    return req_ctx
                        .emit_failed(diagnostic_from_model_error(error))
                        .await;
                }
                None => return,
            }
        }
        let retry_demote =
            kind == ProviderErrorKind::PayloadTooLarge && attempt == 0 && has_historical_media;
        if (allow_404_retry && kind == ProviderErrorKind::FileNotFound) || retry_demote {
            if !retry_demote {
                let _ = inner
                    .media
                    .file_cache
                    .invalidate_many(&state.used_provider_files)
                    .await;
                state.used_provider_files.clear();
            }
            match req_ctx.compile(&state.request_inputs, retry_demote).await {
                Ok((req, _, used)) => {
                    (state.request, state.used_provider_files) = (req, used);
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
            let rollback = matches!(
                kind,
                ProviderErrorKind::PayloadTooLarge | ProviderErrorKind::ContextLengthExceeded
            );
            let diag = diagnostic_from_model_error(error);
            fail_model_turn_with_rollback(inner, sender, token, turn_id, diag, rollback).await;
        }
        return;
    }
}

async fn emit_step_failed(
    inner: &RuntimeInner,
    sender: &mpsc::Sender<RuntimeJournalEventBatch>,
    token: &CancellationToken,
    diagnostic: merry_core::ErrorInfo,
) {
    trace_provider_step_failed(&diagnostic);
    let _ = send_failed_event(inner, sender, token, diagnostic).await;
}

async fn fail_step(
    inner: &RuntimeInner,
    sender: &mpsc::Sender<RuntimeJournalEventBatch>,
    token: &CancellationToken,
    code: &'static str,
    msg: impl AsRef<str>,
) {
    emit_step_failed(inner, sender, token, diagnostic_from_text(code, msg)).await;
}

type CompiledRequest = (
    merry_llm::ModelRequest,
    ResolvedStepMedia,
    Vec<(String, String)>,
);

struct CompiledStepState {
    request_inputs: super::provider_request::StepRequestInputs,
    request: merry_llm::ModelRequest,
    resolved_media: ResolvedStepMedia,
    used_provider_files: Vec<(String, String)>,
    request_budget: Result<RequestContextBudget, crate::ContextError>,
}

struct StepReqCtx<'a> {
    inner: &'a Arc<RuntimeInner>,
    sender: &'a mpsc::Sender<RuntimeJournalEventBatch>,
    control: &'a ProviderStepControl<'a>,
    input: &'a StepInput,
    provider_config: &'a ModelProviderConfig,
    ingested: &'a [(String, Vec<StoredMediaRef>)],
    tool_specs: &'a [merry_core::ToolSpec],
    generation_config: &'a GenerationConfig,
    response_format: &'a Option<merry_llm::ModelResponseFormat>,
    file_store: Option<&'a Arc<dyn ModelFileStore>>,
    compaction: &'a crate::CompactionConfig,
    context_window_override: Option<u64>,
    first_step_ephemeral_tokens: u64,
}

impl StepReqCtx<'_> {
    async fn emit_failed(&self, diagnostic: merry_core::ErrorInfo) {
        emit_step_failed(self.inner, self.sender, self.control.token, diagnostic).await;
    }

    async fn fail(&self, code: &'static str, msg: impl AsRef<str>) {
        fail_step(self.inner, self.sender, self.control.token, code, msg).await;
    }

    async fn compute_budget(
        &self,
        request: &merry_llm::ModelRequest,
    ) -> Result<RequestContextBudget, crate::ContextError> {
        let provider = self.provider_config.provider();
        let scale = self
            .inner
            .session
            .lock()
            .await
            .token_estimate_scale(provider.name(), request);
        request_context_budget_with_threshold(
            provider.capabilities(),
            request,
            self.context_window_override,
            self.provider_config.catalog_context_window(),
            scale,
            self.compaction.trigger_threshold_percent(),
            self.first_step_ephemeral_tokens,
        )
    }

    async fn open_turn(&self) -> Option<(ModelTurnId, InProgressModelTurnGuard)> {
        let token = self.control.token;
        let (turn_id, first_user_turn, recorded) = {
            let mut s = self.inner.session.lock().await;
            if token.is_cancelled() {
                drop(s);
                trace_provider_step_cancelled();
                let _ = send_cancelled_event(self.inner, self.sender).await;
                return None;
            }
            let first = s.user_message_count() == 0;
            let id = match s.begin_model_turn_at_sequence(self.control.step_sequence) {
                Ok(id) => id,
                Err(e) => {
                    drop(s);
                    self.fail("model_turn_begin", e.to_string()).await;
                    return None;
                }
            };
            let rec = self.ingested.iter().try_for_each(|(text, media)| {
                s.record_user_message_stored(id, text, media.clone())
            });
            (id, first, rec)
        };
        let guard = InProgressModelTurnGuard::new(Arc::clone(self.inner), turn_id);
        if let Err(e) = recorded {
            let diag = diagnostic_from_text("transcript_record", e.to_string());
            fail_model_turn(self.inner, self.sender, token, turn_id, diag).await;
            return None;
        }
        if first_user_turn {
            super::session_topic::schedule(self.inner).await;
        }
        Some((turn_id, guard))
    }

    async fn run_compaction_pass(
        &self,
        policy: CitationCompactionPolicy,
        current_budget: &RequestContextBudget,
        state: &mut CompiledStepState,
    ) -> Option<(RequestContextBudget, u64, bool)> {
        let phase = CompactionPhase {
            policy,
            reasoning_effort: self.compaction.reasoning_effort(),
            prompt: self.compaction.prompt(),
            user_context: self.control.compaction_user_context.as_deref(),
            request_budget: current_budget,
            input: self.input,
            request_inputs: &state.request_inputs,
            tool_specs: self.tool_specs.to_vec(),
            generation_config: self.generation_config.clone(),
            primary_model: self.provider_config.model(),
            request: &state.request,
            resolved_media: &state.resolved_media,
        };
        let CompactionPhaseOutcome::Continue {
            replacement,
            target_dynamic_body_tokens,
        } = reduce_context_over_threshold(
            self.inner,
            self.sender,
            self.control.rate_sender,
            self.control.token,
            self.control.active_permit,
            phase,
        )
        .await
        else {
            return None;
        };
        let installed = replacement.is_some();
        let refreshed = {
            let mut s = self.inner.session.lock().await;
            if installed {
                s.plan_state_mut().reset_after_compaction();
            }
            step_request_inputs_from_session(&s, self.inner.workspace_writable())
        };
        state.request_inputs = match refreshed {
            Ok(inputs) => inputs.with_memory_context(self.inner.memory.frozen_context.clone()),
            Err(e) => {
                self.fail("auto_compaction_projection", e.to_string()).await;
                return None;
            }
        };
        let compiled = match self.compile(&state.request_inputs, false).await {
            Ok(res) => res,
            Err(diag) => {
                self.emit_failed(diag).await;
                return None;
            }
        };
        (
            state.request,
            state.resolved_media,
            state.used_provider_files,
        ) = compiled;
        state.request_budget = self.compute_budget(&state.request).await;
        let new_budget = match &state.request_budget {
            Ok(budget) => *budget,
            Err(e) => {
                trace_provider_request_budget_unavailable(
                    self.inner.session_id.as_str(),
                    self.provider_config.provider().name().as_str(),
                    &state.request,
                    e,
                );
                let msg =
                    format!("cannot confirm request budget after automatic context reduction: {e}");
                self.fail("auto_compaction", msg).await;
                return None;
            }
        };
        if let Some(outcome) = replacement
            && !send_compaction_completed_event(
                self.inner,
                self.sender,
                self.control.token,
                outcome.checkpoint_id().as_str().to_owned(),
                outcome.covered_history_item_count(),
            )
            .await
        {
            return None;
        }
        Some((new_budget, target_dynamic_body_tokens, installed))
    }

    async fn try_emergency_compaction(
        &self,
        state: &mut CompiledStepState,
        turn_id: ModelTurnId,
        turn_guard: &mut Option<InProgressModelTurnGuard>,
    ) -> Option<bool> {
        let cancel_topic = {
            let mut s = self.inner.session.lock().await;
            if s.model_turn_status(turn_id) == Some(ModelTurnStatus::InProgress) {
                let _ = s.rollback_in_progress_model_turn(turn_id);
            }
            (s.user_message_count() == 0)
                .then(|| s.clear_topic())
                .is_some()
        };
        drop(turn_guard.take());
        if cancel_topic {
            super::session_topic::cancel(self.inner).await;
        }
        let Ok(cur) = state.request_budget else {
            return Some(false);
        };
        let policy = self
            .compaction
            .policy()
            .with_retained_model_turns(1)
            .unwrap_or(self.compaction.policy());
        let Ok(fixed) = estimate_compaction_fixed_dynamic_tokens(FixedDynamicTokenInput {
            input: self.input,
            model: self.provider_config.model(),
            inputs: &state.request_inputs,
            tool_specs: self.tool_specs.to_vec(),
            generation_config: self.generation_config.clone(),
            prompt_profile: &self.inner.models.prompt_profile,
            progress_commentary: self.inner.models.progress_commentary,
            resolved_media: Some(&state.resolved_media),
        }) else {
            return Some(false);
        };
        let history_ids = self
            .inner
            .session
            .lock()
            .await
            .provider_transcript_history_ids();
        let (sp, or) = (
            cur.budget.stable_prefix_tokens(),
            cur.budget.output_reserve_tokens(),
        );
        let body = (cur
            .dynamic_body_estimated_tokens
            .min(cur.budget.body_budget_tokens())
            * 60
            / 100)
            .max(1);
        let win = sp.saturating_add(or).saturating_add(body);
        let tightened = resolve_context_window(Some(win), None, None, win)
            .ok()
            .and_then(|window| {
                let budget = ContextBudget::from_window_with_compaction_threshold(
                    window.tokens(),
                    100,
                    sp,
                    or,
                    self.compaction.trigger_threshold_percent(),
                )
                .ok()?;
                Some(RequestContextBudget {
                    window,
                    budget,
                    decision: CheckpointDecision::Compact,
                    ..cur
                })
            });
        for cand in tightened.into_iter().chain(std::iter::once(cur)) {
            let Ok(src) = crate::compaction::CompactionRequestSource::new(
                state.request.clone(),
                &history_ids,
                self.input.user_messages_for_history().len(),
            ) else {
                return Some(false);
            };
            let Ok(cb) = CompactionRequestBudget::new(src, policy, &cand, fixed) else {
                continue;
            };
            if matches!(
                compaction_preparation_for_budget(self.inner, &cb).await,
                Ok(Some(_))
            ) {
                let (new_budget, _, installed) =
                    self.run_compaction_pass(policy, &cand, state).await?;
                return Some(
                    installed
                        || new_budget.dynamic_body_estimated_tokens
                            < cur.dynamic_body_estimated_tokens,
                );
            }
        }
        Some(false)
    }

    async fn compile(
        &self,
        inputs: &super::provider_request::StepRequestInputs,
        demote_historical: bool,
    ) -> Result<CompiledRequest, merry_core::ErrorInfo> {
        let (resolved, used) = resolve_step_media(
            self.inner,
            &inputs.transcript,
            self.ingested,
            self.provider_config.provider().capabilities().media(),
            self.file_store,
            self.control.token,
            demote_historical,
        )
        .await
        .map_err(|e| diagnostic_from_text("media_resolve", e.to_string()))?;
        let request = compile_step_request_from_inputs(
            self.input,
            self.provider_config.model(),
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
