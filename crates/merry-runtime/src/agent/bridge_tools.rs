//! Host-bridged tool wave execution and `BridgePolicy` handling.

use super::{
    AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentRunMessage, BridgePolicy,
    actor::AgentActor,
    clock::ActiveBudgetClock,
    helpers::tool_execution_cancelled_diagnostic,
    hooks::{
        ActiveHandoffs, PreWaveResult, bridge_tool_unavailable_diagnostic,
        finish_stopped_by_tool_hook, handle_tool_hook_error, run_post_bridge_hooks,
        run_pre_tool_hooks, settle_cancelled_wave,
    },
    output::PendingSettlementKind,
    tools::ToolWaveStatus,
};
use crate::{
    HookPoint, RuntimeError, bridge::validate_bridge_tool_result_command,
    hooks::wave::PostBridgeWaveOutcome,
};
use merry_core::{
    AgentRunState, PendingToolCall, PendingToolCallBatch, ToolCallBatchId, ToolCallId,
};
use std::collections::BTreeSet;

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

    actor.send_state(AgentRunState::RunningTool).await?;
    let batch_id =
        ToolCallBatchId::new(&format!("agent-run-batch-{}", actor.bridge_batch_sequence))
            .map_err(RuntimeError::from)?;
    actor.bridge_batch_sequence = actor.bridge_batch_sequence.saturating_add(1);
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
    let send_permit = loop {
        let clock_armed = actor.budget_trip.is_none();
        tokio::select! {
            biased;
            trip = clock.wait_for_trip(), if clock_armed => {
                actor.budget_trip = Some(trip);
                actor.invalidate_active_handoffs();
                phase_token.cancel();
            }
            () = phase_token.cancelled() => break Err(cancelled()),
            permit = message_sender.reserve() => match permit {
                Ok(permit) => break Ok(permit),
                Err(_) => break Err(RuntimeError::AgentRunClosed {
                    session_id: session_id.clone(),
                    message: "agent run output stream closed before bridge batch could be delivered",
                }),
            },
            bg = actor.background.next_running(), if actor.background.is_open() => {
                if let Some(bg) = bg {
                    actor.handle_background_running(bg).await?;
                }
            }
        }
    };

    let bridge_result = match send_permit {
        Err(error) => Err(error),
        Ok(permit) => {
            permit.send(AgentRunMessage::ToolInvocations {
                batch: batch.clone(),
            });
            loop {
                let clock_armed = actor.budget_trip.is_none();
                tokio::select! {
                    biased;
                    trip = clock.wait_for_trip(), if clock_armed => {
                        actor.budget_trip = Some(trip);
                        actor.invalidate_active_handoffs();
                        phase_token.cancel();
                    }
                    () = phase_token.cancelled() => break Err(cancelled()),
                    command = actor.bridge_receiver.recv() => {
                        let Some(command) = command else {
                            break Err(RuntimeError::AgentRunClosed {
                                session_id: session_id.clone(),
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
                                    session_id: session_id.clone(),
                                    message: message.clone(),
                                }));
                                break Err(RuntimeError::BridgeToolResultRejected {
                                    session_id: session_id.clone(),
                                    message,
                                });
                            }
                        }
                    }
                    bg = actor.background.next_running(), if actor.background.is_open() => {
                        if let Some(bg) = bg {
                            actor.handle_background_running(bg).await?;
                        }
                    }
                }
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
            match run_post_bridge_hooks(actor, batch.calls(), outcomes, clock).await? {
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
                    finish_stopped_by_tool_hook(
                        actor,
                        HookPoint::AfterToolCall,
                        reason,
                        final_output,
                    )
                    .await
                }
                Err(source) => {
                    handle_tool_hook_error(
                        actor,
                        source,
                        "aborted after post-bridge after_tool_call hook failure",
                    )
                    .await
                }
            }
        }
        Err(RuntimeError::ToolExecutionCancelled { call_id, .. }) => {
            settle_cancelled_wave(actor, tool_execution_cancelled_diagnostic(&call_id)).await
        }
        Err(RuntimeError::AgentRunClosed { message, .. }) => {
            let _ = actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(message))
                .await;
            Err(AgentError::RunClosed)
        }
        Err(err) => {
            let call_ids: BTreeSet<_> = allowed_calls.iter().map(|c| c.id().clone()).collect();
            actor
                .settle_pending_tool_calls(
                    PendingSettlementKind::ExecutionFailure(&err.to_string()),
                    Some(&call_ids),
                )
                .await?;
            Ok(ToolWaveStatus::Continue)
        }
    }
}
