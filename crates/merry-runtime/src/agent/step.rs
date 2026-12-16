//! Single model-step execution, compaction retry tracking, and structured final-output evaluation.

use super::{
    AgentError, AgentLoopBlockedReason, AgentLoopStatus, InputDelivery,
    actor::AgentActor,
    actor_helpers::PendingSettlementKind,
    clock::ActiveBudgetClock,
    commands::CommandMode,
    helpers::{
        FinalOutputStepDecision, build_step_context, evaluate_and_record_final_output_call,
        take_subagent_notification,
    },
    hooks::{BeforeStepOutcome, run_before_model_hook},
};
use crate::{
    CitationCompactionPolicy, CompactionOutcome, FinalOutput, RuntimeError, StepInput,
    final_output::{ResolvedStructuredOutputMode, parse_and_validate_native_final_output},
    runtime::sync_retry_wait_guard,
};
use futures_util::StreamExt;
use merry_core::{ErrorInfo, InteractiveRunState, PendingToolCall, RuntimeJournalEvent};
use tokio_util::sync::CancellationToken;

pub(crate) enum ModelPhaseOutcome {
    StepEvents(Vec<RuntimeJournalEvent>),
    EarlyFinish {
        status: AgentLoopStatus,
        final_output: Option<String>,
    },
}

pub(crate) enum FinalOutputPhaseOutcome {
    Recorded(FinalOutput),
    Retry(StepInput),
    SteerRejected,
    SubagentPreempted(StepInput),
    BudgetBlocked(AgentLoopBlockedReason),
    Failed(ErrorInfo),
}

/// Runs compaction while synchronizing `ExternalWaitTracker` on 429 retry backoff events.
pub(crate) async fn execute_compaction_phase(
    actor: &mut AgentActor,
    policy: Option<CitationCompactionPolicy>,
    focus: Option<String>,
    phase_token: &CancellationToken,
    mut clock: Option<&mut ActiveBudgetClock>,
) -> Result<Result<Option<CompactionOutcome>, RuntimeError>, AgentError> {
    let (started_tx, mut started_rx) = tokio::sync::oneshot::channel();
    let (retry_tx, mut retry_rx) = tokio::sync::mpsc::channel(8);
    let runtime = actor.runtime.clone();
    let wait_tracker = runtime.wait_tracker();
    let compact_fut = runtime.compact_context_with_active_permit(
        policy,
        focus,
        phase_token.clone(),
        actor.loop_permit.clone(),
        started_tx,
        Some(retry_tx),
    );
    tokio::pin!(compact_fut);

    let mut started_emitted = false;
    let mut commands_open = true;
    let mut subagent_events_open = true;
    let mut retry_open = true;
    let mut retry_wait_guard = None;
    let result = loop {
        let clock_armed = clock.is_some() && actor.budget_trip.is_none();
        tokio::select! {
            biased;
            started = &mut started_rx, if !started_emitted => {
                started_emitted = true;
                if started.is_ok() && !phase_token.is_cancelled() {
                    let event = actor.runtime.record_compaction_started().await;
                    actor.send_journal_events(vec![event]).await?;
                }
            }
            retry_event = retry_rx.recv(), if retry_open => {
                let Some(retry_event) = retry_event else {
                    retry_open = false;
                    continue;
                };
                sync_retry_wait_guard(&wait_tracker, &mut retry_wait_guard, &retry_event);
                if !phase_token.is_cancelled() {
                    let event = actor.runtime.record_model_retry_event(retry_event).await;
                    actor.send_journal_events(vec![event]).await?;
                }
            }
            trip = wait_clock_opt(&mut clock), if clock_armed => {
                actor.budget_trip = Some(trip);
                phase_token.cancel();
            }
            result = &mut compact_fut => break result,
            command = actor.command_receiver.recv(), if commands_open => {
                let Some(command) = command else {
                    commands_open = false;
                    continue;
                };
                actor.handle_command(command, CommandMode::Running).await?;
            }
            subagent_event = actor.subagent_event_receiver.recv(), if subagent_events_open => {
                subagent_events_open = actor.forward_subagent_event(subagent_event).await?;
            }
        }
    };
    drop(retry_wait_guard);

    if !started_emitted && !phase_token.is_cancelled() && started_rx.try_recv().is_ok() {
        let event = actor.runtime.record_compaction_started().await;
        actor.send_journal_events(vec![event]).await?;
    }
    while !phase_token.is_cancelled()
        && let Ok(retry_event) = retry_rx.try_recv()
    {
        let event = actor.runtime.record_model_retry_event(retry_event).await;
        actor.send_journal_events(vec![event]).await?;
    }
    if let Ok(Some(ref outcome)) = result {
        let event = actor.runtime.record_compaction_completed(outcome).await;
        actor.send_journal_events(vec![event]).await?;
    }
    Ok(result)
}

/// Runs `before_model_step` hooks, optional forced compaction, and one streaming model step.
pub(crate) async fn run_model_step_phase(
    actor: &mut AgentActor,
    mut input: StepInput,
    clock: &mut ActiveBudgetClock,
) -> Result<ModelPhaseOutcome, AgentError> {
    if !input.user_messages_for_history().is_empty()
        && let Some(event) = actor.runtime.activate_pending_plan_mode_for_prompt().await
    {
        actor.send_journal_events(vec![event]).await?;
    }
    actor.turn_ephemeral.prepare_step_input(&mut input);
    let phase_token = actor.loop_token.child_token();

    let (input, step_generation_config, compaction_user_context, force_compact) =
        match Box::pin(run_before_model_hook(actor, input, &phase_token, clock)).await? {
            BeforeStepOutcome::Proceed {
                input,
                generation_config,
                compaction_user_context,
                force_compact,
            } => (
                input,
                generation_config,
                compaction_user_context,
                force_compact,
            ),
            BeforeStepOutcome::Finish {
                status,
                final_output,
            } => {
                if actor.has_stop_signal() {
                    return Ok(ModelPhaseOutcome::StepEvents(Vec::new()));
                }
                return Ok(ModelPhaseOutcome::EarlyFinish {
                    status,
                    final_output,
                });
            }
        };

    if actor.has_stop_signal() {
        return Ok(ModelPhaseOutcome::StepEvents(Vec::new()));
    }

    actor.phase_token = Some(phase_token.clone());
    tracing::info!(
        event = "runtime.step.start",
        session_id = actor.runtime.session_id().as_str(),
        step_index = actor.model_turns_run + 1,
        "runtime loop step start"
    );
    actor.send_state(InteractiveRunState::RunningModel).await?;

    if force_compact {
        let compaction = Box::pin(execute_compaction_phase(
            actor,
            None,
            compaction_user_context.clone(),
            &phase_token,
            Some(clock),
        ))
        .await?;
        if actor.has_stop_signal() {
            actor.phase_token = None;
            return Ok(ModelPhaseOutcome::StepEvents(Vec::new()));
        }
        if let Err(source) = compaction {
            actor.phase_token = None;
            return Err(AgentError::Runtime { source });
        }
    }

    let step_context = build_step_context(
        phase_token.clone(),
        step_generation_config,
        actor.resolved_final_output.as_ref(),
        compaction_user_context,
    );
    let stream = actor
        .runtime
        .step_with_active_permit(input, step_context, actor.loop_permit.clone())
        .map_err(|source| {
            actor.phase_token = None;
            AgentError::Runtime { source }
        })?;
    actor.model_turns_run = actor.model_turns_run.saturating_add(1);

    let mut step_events = Vec::new();
    let mut commands_open = true;
    let mut subagent_events_open = true;
    tokio::pin!(stream);
    loop {
        let clock_armed = actor.budget_trip.is_none();
        tokio::select! {
            biased;
            trip = clock.wait_for_trip(), if clock_armed => {
                actor.budget_trip = Some(trip);
                phase_token.cancel();
            }
            event = stream.next() => {
                let Some(event) = event else {
                    break;
                };
                if !event.payload.is_transient() {
                    step_events.push(event.clone());
                }
                actor.project_and_send_event(event).await?;
            }
            command = actor.command_receiver.recv(), if commands_open => {
                let Some(command) = command else {
                    commands_open = false;
                    continue;
                };
                actor.handle_command(command, CommandMode::Running).await?;
            }
            subagent_event = actor.subagent_event_receiver.recv(), if subagent_events_open => {
                subagent_events_open = actor.forward_subagent_event(subagent_event).await?;
            }
        }
    }
    actor.phase_token = None;
    Ok(ModelPhaseOutcome::StepEvents(step_events))
}

/// Validates and records a `merry_final_output` tool call, checking continuation budget before dequeueing.
pub(crate) async fn evaluate_final_output_tool_phase(
    actor: &mut AgentActor,
    call: PendingToolCall,
) -> Result<FinalOutputPhaseOutcome, AgentError> {
    if actor.queue.has_delivery(InputDelivery::NextBoundary) {
        if let Some(reason) = actor.continuation_budget_blocked().await {
            actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                    "turn budget reached before handling steering input",
                ))
                .await?;
            return Ok(FinalOutputPhaseOutcome::BudgetBlocked(reason));
        }
        let events = actor
            .runtime
            .submit_tool_execution_failure_with_active_permit(
                call.id(),
                "Final output deferred: a user steering message arrived before completion. Incorporate the new steering instruction and respond again.",
                &actor.loop_permit,
            )
            .await?;
        actor.send_journal_events(events).await?;
        return Ok(FinalOutputPhaseOutcome::SteerRejected);
    }

    if actor.runtime.has_subagent_completion_notifications().await {
        if let Some(reason) = actor.continuation_budget_blocked().await {
            actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                    "turn budget reached before handling subagent notification",
                ))
                .await?;
            return Ok(FinalOutputPhaseOutcome::BudgetBlocked(reason));
        }
        if let Some((notification_input, notification_text)) =
            take_subagent_notification(&actor.runtime).await
        {
            let events = actor
                .runtime
                .submit_tool_execution_failure_with_active_permit(
                    call.id(),
                    &notification_text,
                    &actor.loop_permit,
                )
                .await?;
            actor.send_journal_events(events).await?;
            return Ok(FinalOutputPhaseOutcome::SubagentPreempted(
                notification_input,
            ));
        }
    }

    if actor.deferred_user_input.is_some() {
        if let Some(reason) = actor.continuation_budget_blocked().await {
            actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                    "turn budget reached before handling deferred user input",
                ))
                .await?;
            return Ok(FinalOutputPhaseOutcome::BudgetBlocked(reason));
        }
        if let Some(deferred) = actor.deferred_user_input.take() {
            let events = actor
                .runtime
                .submit_tool_execution_failure_with_active_permit(
                    call.id(),
                    "Final output deferred: the original user request has not been processed yet because an earlier subagent completion notification was delivered first. Process the pending user request and submit final output afterward.",
                    &actor.loop_permit,
                )
                .await?;
            actor.send_journal_events(events).await?;
            return Ok(FinalOutputPhaseOutcome::SubagentPreempted(deferred));
        }
    }

    let contract = actor
        .resolved_final_output
        .as_ref()
        .map(|resolved| resolved.contract());
    match evaluate_and_record_final_output_call(&actor.runtime, contract, call, &actor.loop_permit)
        .await?
    {
        FinalOutputStepDecision::Recorded {
            final_output,
            events,
        } => {
            actor.send_journal_events(events).await?;
            Ok(FinalOutputPhaseOutcome::Recorded(final_output))
        }
        FinalOutputStepDecision::ValidationFailed {
            events,
            error_message,
        } => {
            actor.send_journal_events(events).await?;
            actor.structured_output_retries = actor.structured_output_retries.saturating_add(1);
            if actor.can_retry_structured_output() {
                Ok(FinalOutputPhaseOutcome::Retry(
                    StepInput::no_new_user_input(),
                ))
            } else {
                Ok(FinalOutputPhaseOutcome::Failed(structured_output_error(
                    &error_message,
                )))
            }
        }
    }
}

/// Validates and records native (`NativeSchema` / `JsonObject`) final output when active.
pub(crate) async fn evaluate_native_final_output_phase(
    actor: &mut AgentActor,
    assistant_text: Option<&str>,
) -> Result<Option<FinalOutputPhaseOutcome>, AgentError> {
    let Some(resolved) = actor.resolved_final_output.as_ref() else {
        return Ok(None);
    };
    if resolved.mode() == ResolvedStructuredOutputMode::Tool {
        return Ok(None);
    }

    match parse_and_validate_native_final_output(resolved.contract(), assistant_text.unwrap_or(""))
    {
        Ok(parsed) => {
            let (final_output, events) = actor
                .runtime
                .record_native_final_output(parsed.normalized_json)
                .await?;
            actor.send_journal_events(events).await?;
            Ok(Some(FinalOutputPhaseOutcome::Recorded(final_output)))
        }
        Err(error_message) => {
            actor.structured_output_retries = actor.structured_output_retries.saturating_add(1);
            if actor.can_retry_structured_output() {
                let prompt = format!(
                    "Your previous response did not match the required structured JSON output schema ({error_message}). Respond again with only a valid JSON object matching the required schema."
                );
                let retry_input = StepInput::loop_control_text(&prompt)?;
                Ok(Some(FinalOutputPhaseOutcome::Retry(retry_input)))
            } else {
                Ok(Some(FinalOutputPhaseOutcome::Failed(
                    structured_output_error(&error_message),
                )))
            }
        }
    }
}

pub(crate) async fn wait_clock_opt(
    clock: &mut Option<&mut ActiveBudgetClock>,
) -> super::clock::BudgetTrip {
    match clock.as_mut() {
        Some(clock) => clock.wait_for_trip().await,
        None => std::future::pending().await,
    }
}

fn structured_output_error(detail: &str) -> ErrorInfo {
    tracing::debug!(error = %detail, "structured output retry policy exhausted");
    ErrorInfo::new(
        "structured_output_invalid",
        "structured final output could not be decoded as the requested type",
    )
    .expect("static structured output diagnostic code is valid")
}
