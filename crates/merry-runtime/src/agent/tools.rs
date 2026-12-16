//! Unified parallel runtime tool-wave executor with live output deltas and level-triggered steering.

use super::{
    AgentError, AgentLoopStatus, BridgePolicy, InputDelivery, ToolFailurePolicy,
    actor::AgentActor,
    actor_helpers::PendingSettlementKind,
    bridge_tools::run_bridge_tool_wave,
    clock::ActiveBudgetClock,
    commands::CommandMode,
    helpers::{
        PendingLoopToolCall, PendingLoopToolWave, partition_tool_waves,
        tool_execution_cancelled_diagnostic,
    },
    hooks::fail_closed_tool_hook_violation,
    tool_hooks::{PreWaveResult, run_post_runtime_hooks, run_pre_tool_hooks},
};
use crate::{HookPoint, RuntimeError, ToolExecutionContext, hooks::bridge::has_after_tool_hook};
use merry_core::{
    InteractiveRunState, PendingToolCall, RuntimeEvent, RuntimeEventSource, ToolCallId,
};
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;

pub(crate) enum ToolWaveStatus {
    Continue,
    Finish {
        status: AgentLoopStatus,
        final_output: Option<String>,
    },
}

/// Executes all pending runtime and bridge tool waves from one model step in model order.
pub(crate) async fn execute_pending_tool_calls(
    actor: &mut AgentActor,
    calls: Vec<PendingLoopToolCall>,
    clock: &mut ActiveBudgetClock,
) -> Result<ToolWaveStatus, AgentError> {
    if calls
        .iter()
        .any(|call| matches!(call, PendingLoopToolCall::FinalOutput(_)))
    {
        reject_mixed_final_output_batch(actor, calls).await?;
        return Ok(ToolWaveStatus::Continue);
    }

    for wave in partition_tool_waves(calls) {
        let status = match wave {
            PendingLoopToolWave::Runtime(wave_calls) => {
                run_runtime_tool_wave(actor, wave_calls, clock).await?
            }
            PendingLoopToolWave::Bridge(wave_calls) => {
                run_bridge_tool_wave(actor, wave_calls, clock).await?
            }
        };
        if !matches!(status, ToolWaveStatus::Continue) {
            return Ok(status);
        }
        if actor.has_stop_signal() {
            actor
                .settle_all_pending_tool_calls(actor.stop_settlement_kind())
                .await?;
            return Ok(ToolWaveStatus::Continue);
        }
    }
    Ok(ToolWaveStatus::Continue)
}

async fn run_runtime_tool_wave(
    actor: &mut AgentActor,
    calls: Vec<PendingToolCall>,
    clock: &mut ActiveBudgetClock,
) -> Result<ToolWaveStatus, AgentError> {
    let allowed_calls = match run_pre_tool_hooks(actor, calls, false, clock).await? {
        PreWaveResult::Proceed(allowed) => allowed,
        PreWaveResult::Finish(status) => return Ok(status),
    };
    if allowed_calls.is_empty() || actor.has_stop_signal() {
        return Ok(ToolWaveStatus::Continue);
    }

    actor.send_state(InteractiveRunState::RunningTool).await?;

    let phase_token = actor.loop_token.child_token();
    actor.phase_token = Some(phase_token.clone());
    let steer_token = CancellationToken::new();
    if actor.queue.has_delivery(InputDelivery::NextBoundary) {
        steer_token.cancel();
    }
    actor.active_steer_token = Some(steer_token.clone());

    let bridge_enabled = actor.config.capabilities.bridge_policy == BridgePolicy::HostDriven;
    let fail_closed_post = fail_closed_tool_hook_violation(
        &actor.runtime,
        actor.config.capabilities.bridge_policy,
        HookPoint::AfterToolCall,
        &allowed_calls,
    );
    let needs_post_hooks = fail_closed_post.is_some()
        || allowed_calls
            .iter()
            .any(|call| has_after_tool_hook(&actor.runtime, call.name(), bridge_enabled));

    let calls_for_post = allowed_calls.clone();
    let call_ids: BTreeSet<_> = allowed_calls.iter().map(|c| c.id().clone()).collect();
    let (output_tx, mut output_rx) = tokio::sync::mpsc::channel(64);
    let (batch_events_tx, mut batch_events_rx) = tokio::sync::mpsc::channel(64);

    for call in &allowed_calls {
        tracing::info!(
            event = "runtime.tool.pending",
            session_id = actor.runtime.session_id().as_str(),
            step_index = actor.model_turns_run,
            tool_call_id = call.id().as_str(),
            tool_name = call.name().as_str(),
            "runtime loop saw pending tool"
        );
        tracing::info!(
            event = "runtime.tool.execute.start",
            session_id = actor.runtime.session_id().as_str(),
            step_index = actor.model_turns_run,
            tool_call_id = call.id().as_str(),
            tool_name = call.name().as_str(),
            "runtime loop tool execution start"
        );
    }
    let runtime = actor.runtime.clone();
    let loop_permit = actor.loop_permit.clone();
    let exec_context = ToolExecutionContext::new(phase_token.clone())
        .with_output_sender(output_tx)
        .with_steer_notify(steer_token);
    let execution = async move {
        runtime
            .execute_tool_call_batch_streaming_with_active_permit(
                allowed_calls,
                exec_context,
                batch_events_tx,
                &loop_permit,
            )
            .await
    };
    tokio::pin!(execution);

    let mut commands_open = true;
    let mut output_open = true;
    let mut batch_events_open = true;
    let mut subagent_events_open = true;
    let mut buffered_events = Vec::new();

    let error = loop {
        let clock_armed = actor.budget_trip.is_none();
        tokio::select! {
            biased;
            trip = clock.wait_for_trip(), if clock_armed => {
                actor.budget_trip = Some(trip);
                phase_token.cancel();
            }
            error = &mut execution => break error,
            call_events = batch_events_rx.recv(), if batch_events_open => {
                let Some(call_events) = call_events else {
                    batch_events_open = false;
                    continue;
                };
                trace_resolved_tool_events(actor, &call_events);
                if needs_post_hooks {
                    buffered_events.extend(call_events);
                } else {
                    actor.send_journal_events(call_events).await?;
                }
            }
            chunk = output_rx.recv(), if output_open => {
                let Some(chunk) = chunk else {
                    output_open = false;
                    continue;
                };
                emit_output_delta(actor, chunk).await?;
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
    };

    actor.active_steer_token = None;
    actor.phase_token = None;

    while let Ok(chunk) = output_rx.try_recv() {
        let _ = emit_output_delta(actor, chunk).await;
    }
    while let Ok(call_events) = batch_events_rx.try_recv() {
        trace_resolved_tool_events(actor, &call_events);
        if needs_post_hooks {
            buffered_events.extend(call_events);
        } else {
            actor.send_journal_events_best_effort(call_events).await;
        }
    }

    if actor.has_stop_signal() {
        if !buffered_events.is_empty() {
            actor.send_journal_events_best_effort(buffered_events).await;
        }
        actor
            .settle_all_pending_tool_calls(actor.stop_settlement_kind())
            .await?;
        return Ok(ToolWaveStatus::Continue);
    }

    if needs_post_hooks && !buffered_events.is_empty() {
        if let Some(diagnostic) = fail_closed_post {
            actor.send_journal_events_best_effort(buffered_events).await;
            actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                    diagnostic.message(),
                ))
                .await?;
            return Ok(ToolWaveStatus::Finish {
                status: AgentLoopStatus::Failed { diagnostic },
                final_output: None,
            });
        }
        if let Some(early) =
            run_post_runtime_hooks(actor, &calls_for_post, buffered_events, clock).await?
        {
            return Ok(early);
        }
    }

    handle_runtime_wave_error(actor, &call_ids, error).await
}

async fn emit_output_delta(
    actor: &mut AgentActor,
    chunk: crate::ProcessOutputChunk,
) -> Result<(), AgentError> {
    actor
        .send_event(RuntimeEvent::ToolCallOutputDelta {
            call_id: chunk.call_id,
            stream: chunk.stream,
            delta: chunk.delta,
            source: RuntimeEventSource::new(actor.runtime.session_id().clone(), 0),
        })
        .await
}

fn trace_resolved_tool_events(actor: &AgentActor, events: &[merry_core::RuntimeJournalEvent]) {
    for event in events {
        if let merry_core::RuntimeJournalPayload::ToolCallResolved { result } = &event.payload {
            let diagnostic_code = result
                .diagnostic()
                .map(merry_core::ErrorInfo::code)
                .unwrap_or("");
            if matches!(
                diagnostic_code,
                "action_policy_denied" | "permission_request_denied" | "permission_review_failed"
            ) {
                continue;
            }
            let status = match result.status() {
                merry_core::ToolCallResultStatus::Succeeded => "succeeded",
                merry_core::ToolCallResultStatus::Failed => "failed",
            };
            tracing::info!(
                event = "runtime.tool.execute.finish",
                session_id = actor.runtime.session_id().as_str(),
                step_index = actor.model_turns_run,
                tool_call_id = result.call_id().as_str(),
                status,
                diagnostic_code,
                "runtime loop tool execution finish"
            );
        }
    }
}

async fn handle_runtime_wave_error(
    actor: &mut AgentActor,
    call_ids: &BTreeSet<ToolCallId>,
    error: Option<RuntimeError>,
) -> Result<ToolWaveStatus, AgentError> {
    match error {
        None => Ok(ToolWaveStatus::Continue),
        Some(RuntimeError::ToolExecutionCancelled { call_id, .. }) => {
            actor
                .settle_all_pending_tool_calls(actor.stop_settlement_kind())
                .await?;
            if actor.has_stop_signal() {
                return Ok(ToolWaveStatus::Continue);
            }
            Ok(ToolWaveStatus::Finish {
                status: AgentLoopStatus::Cancelled {
                    diagnostic: tool_execution_cancelled_diagnostic(&call_id),
                },
                final_output: None,
            })
        }
        Some(err) => {
            let message = err.to_string();
            match actor.config.capabilities.tool_failure_policy {
                ToolFailurePolicy::RecoverAsToolResult => {
                    settle_wave_failures(actor, call_ids, &message).await?;
                    Ok(ToolWaveStatus::Continue)
                }
                ToolFailurePolicy::AbortOnInfrastructure => {
                    actor
                        .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(&message))
                        .await?;
                    Err(AgentError::Runtime { source: err })
                }
            }
        }
    }
}

pub(crate) async fn settle_wave_failures(
    actor: &mut AgentActor,
    call_ids: &BTreeSet<ToolCallId>,
    message: &str,
) -> Result<(), AgentError> {
    let pending = actor.runtime.pending_tool_calls().await;
    for call in pending.into_iter().filter(|c| call_ids.contains(c.id())) {
        let events = actor
            .runtime
            .submit_tool_execution_failure_with_active_permit(
                call.id(),
                message,
                &actor.loop_permit,
            )
            .await?;
        actor.send_journal_events_best_effort(events).await;
    }
    Ok(())
}

async fn reject_mixed_final_output_batch(
    actor: &mut AgentActor,
    calls: Vec<PendingLoopToolCall>,
) -> Result<(), AgentError> {
    const MESSAGE: &str = "final-output tool calls must be the only call in their model batch";
    for call in calls {
        let events = match call {
            PendingLoopToolCall::FinalOutput(call) => {
                actor
                    .runtime
                    .submit_structured_output_failure_with_active_permit(
                        call.id(),
                        MESSAGE,
                        &actor.loop_permit,
                    )
                    .await?
            }
            PendingLoopToolCall::Runtime(call) | PendingLoopToolCall::Bridge(call) => {
                actor
                    .runtime
                    .submit_tool_execution_failure_with_active_permit(
                        call.id(),
                        MESSAGE,
                        &actor.loop_permit,
                    )
                    .await?
            }
        };
        actor.send_journal_events_best_effort(events).await;
    }
    Ok(())
}
