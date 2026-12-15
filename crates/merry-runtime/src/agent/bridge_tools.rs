//! Host-bridged tool wave execution and `BridgePolicy` handling.

use super::{
    AgentError, BridgePolicy,
    actor::AgentActor,
    actor_helpers::PendingSettlementKind,
    clock::ActiveBudgetClock,
    commands::CommandMode,
    hooks::{ActiveHandoffs, bridge_tool_unavailable_diagnostic},
    tool_hooks::{PreWaveResult, run_post_bridge_hooks, run_pre_tool_hooks},
    tools::{ToolWaveStatus, settle_wave_failures},
};
use crate::{
    AgentLoopBlockedReason, AgentLoopStatus, AgentRunMessage, HookPoint, RuntimeError,
    agent_loop::{
        agent_loop_cancelled_diagnostic, next_agent_run_batch_id,
        tool_execution_cancelled_diagnostic,
    },
    bridge::validate_bridge_tool_result_command,
    hooks::wave::PostBridgeWaveOutcome,
};
use merry_core::{
    InteractiveRunState, PendingToolCall, PendingToolCallBatch, ToolCallBatchId, ToolCallId,
};
use std::collections::BTreeSet;
use tokio::sync::{mpsc, oneshot, watch};

struct ActiveBridgeBatchGuard {
    handoffs: ActiveHandoffs,
    batch_id: ToolCallBatchId,
}

impl ActiveBridgeBatchGuard {
    fn enter(handoffs: &ActiveHandoffs, batch_id: ToolCallBatchId) -> Self {
        handoffs.set_bridge_batch(batch_id.clone());
        Self {
            handoffs: handoffs.clone(),
            batch_id,
        }
    }
}

impl Drop for ActiveBridgeBatchGuard {
    fn drop(&mut self) {
        self.handoffs.clear_bridge_batch_if(&self.batch_id);
    }
}

pub(crate) async fn run_bridge_tool_wave(
    actor: &mut AgentActor,
    calls: Vec<PendingToolCall>,
    clock: &mut ActiveBudgetClock,
) -> Result<ToolWaveStatus, AgentError> {
    let Some(first_call) = calls.first().cloned() else {
        return Ok(ToolWaveStatus::Continue);
    };
    match actor.config.capabilities.bridge_policy {
        BridgePolicy::FailClosed => {
            let diagnostic = bridge_tool_unavailable_diagnostic(first_call.name().as_str());
            actor
                .settle_all_pending_tool_calls(PendingSettlementKind::ExecutionFailure(
                    diagnostic.message(),
                ))
                .await?;
            return Ok(ToolWaveStatus::Finish {
                status: AgentLoopStatus::Failed { diagnostic },
                final_output: None,
            });
        }
        BridgePolicy::BlockOnBridge => {
            return Ok(ToolWaveStatus::Finish {
                status: AgentLoopStatus::Blocked {
                    reason: AgentLoopBlockedReason::BridgeToolCallRequested {
                        call_id: first_call.id().clone(),
                        tool_name: first_call.name().clone(),
                    },
                },
                final_output: None,
            });
        }
        BridgePolicy::HostDriven => {}
    }

    let allowed_calls = match run_pre_tool_hooks(actor, calls, true, clock).await? {
        PreWaveResult::Proceed(allowed) => allowed,
        PreWaveResult::Finish(status) => return Ok(status),
    };
    if allowed_calls.is_empty() || actor.has_stop_signal() {
        return Ok(ToolWaveStatus::Continue);
    }

    actor.send_state(InteractiveRunState::RunningTool).await?;
    let batch_id = next_agent_run_batch_id(&mut actor.bridge_batch_sequence)?;
    let batch =
        PendingToolCallBatch::new(batch_id, allowed_calls.clone()).map_err(RuntimeError::from)?;
    let phase_token = actor.loop_token.child_token();
    let session_id = actor.runtime.session_id().clone();
    let cancelled = || RuntimeError::ToolExecutionCancelled {
        session_id: session_id.clone(),
        call_id: first_call.id().clone(),
    };
    if phase_token.is_cancelled() {
        return finish_bridge_wave(actor, &batch, &allowed_calls, Err(cancelled()), clock).await;
    }
    actor.phase_token = Some(phase_token.clone());
    let active_batch_guard =
        ActiveBridgeBatchGuard::enter(&actor.active_handoffs, batch.id().clone());

    let message_sender = actor.message_sender.clone();
    let mut commands_open = true;
    let mut subagent_events_open = true;
    let send_permit = loop {
        let clock_armed = actor.budget_trip.is_none();
        tokio::select! {
            biased;
            trip = clock.wait_for_trip(), if clock_armed => {
                actor.budget_trip = Some(trip);
                actor.invalidate_active_handoffs();
                phase_token.cancel();
            }
            () = phase_token.cancelled() => {
                drop(active_batch_guard);
                actor.phase_token = None;
                actor.drain_stale_handoff_commands();
                return finish_bridge_wave(actor, &batch, &allowed_calls, Err(cancelled()), clock)
                    .await;
            }
            permit = message_sender.reserve() => match permit {
                Ok(permit) => break permit,
                Err(_) => {
                    drop(active_batch_guard);
                    actor.phase_token = None;
                    actor.drain_stale_handoff_commands();
                    actor
                        .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                            "agent run output stream closed before bridge batch could be delivered",
                        ))
                        .await?;
                    return Err(AgentError::RunClosed);
                }
            },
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
    send_permit.send(AgentRunMessage::ToolInvocations {
        batch: batch.clone(),
    });

    let bridge_result = loop {
        let clock_armed = actor.budget_trip.is_none();
        tokio::select! {
            biased;
            trip = clock.wait_for_trip(), if clock_armed => {
                actor.budget_trip = Some(trip);
                actor.invalidate_active_handoffs();
                phase_token.cancel();
            }
            () = phase_token.cancelled() => {
                break Err(cancelled());
            }
            command = actor.bridge_receiver.recv() => {
                let Some(command) = command else {
                    break Err(RuntimeError::AgentRunClosed {
                        session_id: actor.runtime.session_id().clone(),
                        message: "bridge tool result channel closed before invocations resolved",
                    });
                };
                let (ack_sender, result) = validate_bridge_tool_result_command(
                    &actor.runtime,
                    &batch,
                    command,
                    &actor.loop_permit,
                )
                .await;
                match result {
                    Ok(outcomes) => {
                        let _ = ack_sender.send(Ok(()));
                        actor.active_handoffs.clear_bridge_batch_if(batch.id());
                        break Ok(outcomes);
                    }
                    Err(err) if err.is_retryable_bridge_tool_result() => {
                        let _ = ack_sender.send(Err(err));
                    }
                    Err(err) => {
                        let message = err.to_string();
                        let _ = ack_sender.send(Err(RuntimeError::BridgeToolResultRejected {
                            session_id: actor.runtime.session_id().clone(),
                            message: message.clone(),
                        }));
                        break Err(RuntimeError::BridgeToolResultRejected {
                            session_id: actor.runtime.session_id().clone(),
                            message,
                        });
                    }
                }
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
    drop(active_batch_guard);
    actor.phase_token = None;
    actor.drain_stale_handoff_commands();

    finish_bridge_wave(actor, &batch, &allowed_calls, bridge_result, clock).await
}

async fn finish_bridge_wave(
    actor: &mut AgentActor,
    batch: &PendingToolCallBatch,
    allowed_calls: &[PendingToolCall],
    bridge_result: Result<Vec<(ToolCallId, crate::ToolExecutionOutcome)>, RuntimeError>,
    clock: &mut ActiveBudgetClock,
) -> Result<ToolWaveStatus, AgentError> {
    match bridge_result {
        Ok(outcomes) => {
            if actor.has_stop_signal() {
                actor
                    .settle_all_pending_tool_calls(actor.stop_settlement_kind())
                    .await?;
                return Ok(ToolWaveStatus::Continue);
            }
            let post = run_post_bridge_hooks(actor, batch.calls(), outcomes, clock).await?;
            match post {
                Ok(PostBridgeWaveOutcome::Continue(final_outcomes)) => {
                    let events = actor
                        .runtime
                        .submit_tool_execution_outcomes_with_active_permit(
                            final_outcomes,
                            &actor.loop_permit,
                        )
                        .await?;
                    actor.send_journal_events(events).await?;
                    Ok(ToolWaveStatus::Continue)
                }
                Ok(PostBridgeWaveOutcome::StoppedByHook {
                    outcomes_to_commit,
                    reason,
                    final_output,
                }) => {
                    if !outcomes_to_commit.is_empty() {
                        let events = actor
                            .runtime
                            .submit_tool_execution_outcomes_with_active_permit(
                                outcomes_to_commit,
                                &actor.loop_permit,
                            )
                            .await?;
                        actor.send_journal_events(events).await?;
                    }
                    actor
                        .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(&reason))
                        .await?;
                    Ok(ToolWaveStatus::Finish {
                        status: AgentLoopStatus::StoppedByHook {
                            hook_point: HookPoint::AfterToolCall,
                            reason,
                        },
                        final_output,
                    })
                }
                Err(RuntimeError::HookCancelled { .. }) => {
                    actor
                        .settle_all_pending_tool_calls(actor.stop_settlement_kind())
                        .await?;
                    if actor.has_stop_signal() {
                        return Ok(ToolWaveStatus::Continue);
                    }
                    Ok(ToolWaveStatus::Finish {
                        status: AgentLoopStatus::Cancelled {
                            diagnostic: agent_loop_cancelled_diagnostic(),
                        },
                        final_output: None,
                    })
                }
                Err(source) => {
                    let _ = actor
                        .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                            "aborted after post-bridge after_tool_call hook failure",
                        ))
                        .await;
                    Err(AgentError::Runtime { source })
                }
            }
        }
        Err(RuntimeError::ToolExecutionCancelled { call_id, .. }) => {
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
        Err(RuntimeError::AgentRunClosed { .. }) => {
            let _ = actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                    "bridge tool result channel closed before invocations resolved",
                ))
                .await;
            Err(AgentError::RunClosed)
        }
        Err(err) => {
            let call_ids: BTreeSet<_> = allowed_calls.iter().map(|c| c.id().clone()).collect();
            settle_wave_failures(actor, &call_ids, &err.to_string()).await?;
            Ok(ToolWaveStatus::Continue)
        }
    }
}

/// Sends a bridge tool or hook handoff command while watching for concurrent invalidation so
/// host callers never deadlock on interrupt/cancel/timeout and never drop a concurrent `Ok(())`.
pub(super) async fn submit_handoff_command<C, Id: PartialEq>(
    sender: &mpsc::Sender<C>,
    command: C,
    mut ack_receiver: oneshot::Receiver<Result<(), RuntimeError>>,
    watch_rx: &mut watch::Receiver<(u64, Option<Id>)>,
    expected_epoch: u64,
    expected_id: &Id,
    no_pending_error: AgentError,
) -> Result<Result<(), RuntimeError>, AgentError> {
    let stale = |(epoch, slot): &(u64, Option<Id>)| {
        *epoch != expected_epoch || slot.as_ref() != Some(expected_id)
    };
    let sent = tokio::select! {
        biased;
        watch_res = watch_rx.wait_for(stale) => {
            return Err(match watch_res {
                Ok(_) => no_pending_error,
                Err(_) => AgentError::RunClosed,
            });
        }
        res = sender.send(command) => res,
    };
    if sent.is_err() {
        return Err(AgentError::RunClosed);
    }
    let acked = tokio::select! {
        biased;
        res = &mut ack_receiver => res,
        watch_res = watch_rx.wait_for(stale) => {
            if let Ok(result) = ack_receiver.try_recv() {
                Ok(result)
            } else {
                return Err(match watch_res {
                    Ok(_) => no_pending_error,
                    Err(_) => AgentError::RunClosed,
                });
            }
        }
    };
    match acked {
        Ok(Err(
            RuntimeError::HookInvocationIdMismatch { .. }
            | RuntimeError::BridgeToolResultBatchIdMismatch { .. },
        )) if stale(&watch_rx.borrow()) => Err(no_pending_error),
        Ok(result) => Ok(result),
        Err(_) if stale(&watch_rx.borrow()) => Err(no_pending_error),
        Err(_) => Err(AgentError::RunClosed),
    }
}
