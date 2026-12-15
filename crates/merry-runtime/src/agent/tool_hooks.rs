//! Pre-tool and post-tool hook orchestration with live command/clock polling and complete settlement.

use super::{
    AgentError, BridgePolicy,
    actor::AgentActor,
    actor_helpers::PendingSettlementKind,
    clock::ActiveBudgetClock,
    hooks::{drive_hook_future, fail_closed_tool_hook_violation},
    tools::ToolWaveStatus,
};
use crate::{
    AgentLoopStatus, HookPoint, RuntimeError,
    agent_loop::agent_loop_cancelled_diagnostic,
    hooks::{
        bridge::StreamHookBridge,
        wave::{
            HookWaveContext, PostBridgeWaveOutcome, PostRuntimeToolOutcome, PreToolWaveOutcome,
            run_post_bridge_tool_hooks, run_post_runtime_tool_hooks, run_pre_tool_wave_hooks,
        },
    },
};
use merry_core::{PendingToolCall, RuntimeJournalEvent, ToolCallId};

pub(crate) enum PreWaveResult {
    Proceed(Vec<PendingToolCall>),
    Finish(ToolWaveStatus),
}

pub(crate) async fn run_pre_tool_hooks(
    actor: &mut AgentActor,
    calls: Vec<PendingToolCall>,
    is_bridge_tool: bool,
    clock: &mut ActiveBudgetClock,
) -> Result<PreWaveResult, AgentError> {
    if let Some(diagnostic) = fail_closed_tool_hook_violation(
        &actor.runtime,
        actor.config.capabilities.bridge_policy,
        HookPoint::BeforeToolCall,
        &calls,
    ) {
        actor
            .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(diagnostic.message()))
            .await?;
        return Ok(PreWaveResult::Finish(ToolWaveStatus::Finish {
            status: AgentLoopStatus::Failed { diagnostic },
            final_output: None,
        }));
    }

    let Some(mut bridge_state) = actor.hook_bridge.take() else {
        return Err(AgentError::RunClosed);
    };
    let runtime = actor.runtime.clone();
    let loop_permit = actor.loop_permit.clone();
    let sender = actor.message_sender.clone();
    let model_turn = actor.model_turns_run;
    let phase_token = actor.loop_token.child_token();
    let hook_token = phase_token.clone();
    let bridge_enabled = actor.config.capabilities.bridge_policy == BridgePolicy::HostDriven;

    let (outcome, bridge_state) = drive_hook_future(actor, &phase_token, clock, async move {
        let wave = HookWaveContext {
            runtime: &runtime,
            model_turn,
            token: &hook_token,
            loop_permit: &loop_permit,
        };
        let mut hook_bridge = StreamHookBridge {
            sender: &sender,
            receiver: &mut bridge_state.receiver,
            resolution_epoch: &bridge_state.resolution_epoch,
            sequence: &mut bridge_state.sequence,
            active_invocation: Some(&bridge_state.active_invocation),
        };
        let bridge = bridge_enabled.then_some(&mut hook_bridge);
        let res = run_pre_tool_wave_hooks(&wave, calls, is_bridge_tool, bridge).await;
        (res, bridge_state)
    })
    .await?;
    actor.hook_bridge = Some(bridge_state);

    match outcome {
        Ok(PreToolWaveOutcome::Proceed {
            pre_events,
            allowed_calls,
        }) => {
            actor.send_journal_events(pre_events).await?;
            Ok(PreWaveResult::Proceed(allowed_calls))
        }
        Ok(PreToolWaveOutcome::StoppedByHook {
            pre_events,
            reason,
            final_output,
        }) => {
            actor.send_journal_events(pre_events).await?;
            actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(&reason))
                .await?;
            Ok(PreWaveResult::Finish(ToolWaveStatus::Finish {
                status: AgentLoopStatus::StoppedByHook {
                    hook_point: HookPoint::BeforeToolCall,
                    reason,
                },
                final_output,
            }))
        }
        Err(RuntimeError::HookCancelled { .. }) => {
            actor
                .settle_all_pending_tool_calls(actor.stop_settlement_kind())
                .await?;
            if actor.has_stop_signal() {
                return Ok(PreWaveResult::Finish(ToolWaveStatus::Continue));
            }
            Ok(PreWaveResult::Finish(ToolWaveStatus::Finish {
                status: AgentLoopStatus::Cancelled {
                    diagnostic: agent_loop_cancelled_diagnostic(),
                },
                final_output: None,
            }))
        }
        Err(source) => {
            let _ = actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                    "aborted after before_tool_call hook failure",
                ))
                .await;
            Err(AgentError::Runtime { source })
        }
    }
}

pub(crate) async fn run_post_runtime_hooks(
    actor: &mut AgentActor,
    calls: &[PendingToolCall],
    events: Vec<RuntimeJournalEvent>,
    clock: &mut ActiveBudgetClock,
) -> Result<Option<ToolWaveStatus>, AgentError> {
    let Some(mut bridge_state) = actor.hook_bridge.take() else {
        return Err(AgentError::RunClosed);
    };
    let runtime = actor.runtime.clone();
    let loop_permit = actor.loop_permit.clone();
    let sender = actor.message_sender.clone();
    let model_turn = actor.model_turns_run;
    let phase_token = actor.loop_token.child_token();
    let hook_token = phase_token.clone();
    let bridge_enabled = actor.config.capabilities.bridge_policy == BridgePolicy::HostDriven;
    let calls_owned = calls.to_vec();

    let (outcome, events, bridge_state) =
        drive_hook_future(actor, &phase_token, clock, async move {
            let wave = HookWaveContext {
                runtime: &runtime,
                model_turn,
                token: &hook_token,
                loop_permit: &loop_permit,
            };
            let mut hook_bridge = StreamHookBridge {
                sender: &sender,
                receiver: &mut bridge_state.receiver,
                resolution_epoch: &bridge_state.resolution_epoch,
                sequence: &mut bridge_state.sequence,
                active_invocation: Some(&bridge_state.active_invocation),
            };
            let bridge = bridge_enabled.then_some(&mut hook_bridge);
            let res = run_post_runtime_tool_hooks(&wave, &calls_owned, &events, bridge).await;
            (res, events, bridge_state)
        })
        .await?;
    actor.hook_bridge = Some(bridge_state);

    actor.send_journal_events_best_effort(events).await;
    match outcome {
        Ok(PostRuntimeToolOutcome::Continue) => Ok(None),
        Ok(PostRuntimeToolOutcome::StoppedByHook {
            reason,
            final_output,
        }) => {
            actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(&reason))
                .await?;
            Ok(Some(ToolWaveStatus::Finish {
                status: AgentLoopStatus::StoppedByHook {
                    hook_point: HookPoint::AfterToolCall,
                    reason,
                },
                final_output,
            }))
        }
        Err(RuntimeError::HookCancelled { .. }) => {
            actor
                .settle_all_pending_tool_calls(actor.stop_settlement_kind())
                .await?;
            if actor.has_stop_signal() {
                return Ok(Some(ToolWaveStatus::Continue));
            }
            Ok(Some(ToolWaveStatus::Finish {
                status: AgentLoopStatus::Cancelled {
                    diagnostic: agent_loop_cancelled_diagnostic(),
                },
                final_output: None,
            }))
        }
        Err(source) => {
            let _ = actor
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                    "aborted after after_tool_call hook failure",
                ))
                .await;
            Err(AgentError::Runtime { source })
        }
    }
}

pub(crate) async fn run_post_bridge_hooks(
    actor: &mut AgentActor,
    calls: &[PendingToolCall],
    outcomes: Vec<(ToolCallId, crate::ToolExecutionOutcome)>,
    clock: &mut ActiveBudgetClock,
) -> Result<Result<PostBridgeWaveOutcome, RuntimeError>, AgentError> {
    let Some(mut bridge_state) = actor.hook_bridge.take() else {
        return Err(AgentError::RunClosed);
    };
    let runtime = actor.runtime.clone();
    let sender = actor.message_sender.clone();
    let model_turn = actor.model_turns_run;
    let phase_token = actor.loop_token.child_token();
    let hook_token = phase_token.clone();
    let calls_owned = calls.to_vec();

    let (result, bridge_state) = drive_hook_future(actor, &phase_token, clock, async move {
        let mut hook_bridge = StreamHookBridge {
            sender: &sender,
            receiver: &mut bridge_state.receiver,
            resolution_epoch: &bridge_state.resolution_epoch,
            sequence: &mut bridge_state.sequence,
            active_invocation: Some(&bridge_state.active_invocation),
        };
        let res = run_post_bridge_tool_hooks(
            &runtime,
            &calls_owned,
            outcomes,
            model_turn,
            &hook_token,
            Some(&mut hook_bridge),
        )
        .await;
        (res, bridge_state)
    })
    .await?;
    actor.hook_bridge = Some(bridge_state);
    Ok(result)
}
