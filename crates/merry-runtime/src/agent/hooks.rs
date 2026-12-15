//! Model-step hook orchestration, shared hook select driver, and `FailClosed` diagnostics.

use super::{
    AgentError, BridgePolicy, actor::AgentActor, actor_helpers::PendingSettlementKind,
    clock::ActiveBudgetClock, commands::CommandMode,
};
use crate::{
    AgentLoopStatus, HookInvocationId, HookPoint, Runtime, StepInput,
    agent_loop::{
        AfterStepHookAction, BeforeStepHookAction, StepHookContext, StepOutcome,
        outcome_allows_after_model_hook, run_after_model_step_hook, run_before_model_step_hook,
    },
    hooks::bridge::{HookDecisionCommand, StreamHookBridge},
};
use merry_core::{ErrorInfo, PendingToolCall, RuntimeJournalEvent, ToolCallBatchId};
use merry_llm::GenerationConfig;
use std::{future::Future, sync::atomic::AtomicU64};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Diagnostic code emitted when `BridgePolicy::FailClosed` encounters a host-bridged tool.
pub(crate) const SUBAGENT_BRIDGE_UNAVAILABLE_CODE: &str = "subagent_bridge_unavailable";

/// Diagnostic code emitted when `BridgePolicy::FailClosed` encounters a host-bridged hook.
pub(crate) const SUBAGENT_HOOK_BRIDGE_UNAVAILABLE_CODE: &str = "subagent_hook_bridge_unavailable";

/// Atomic `(epoch, Option<id>)` watch slots tracking currently live bridge tool and hook handoffs.
#[derive(Clone)]
pub(crate) struct ActiveHandoffs {
    pub(crate) bridge_batch: watch::Sender<(u64, Option<ToolCallBatchId>)>,
    pub(crate) hook_invocation: watch::Sender<(u64, Option<HookInvocationId>)>,
}

impl Default for ActiveHandoffs {
    fn default() -> Self {
        Self::new()
    }
}

impl ActiveHandoffs {
    pub(crate) fn new() -> Self {
        let (bridge_batch, _) = watch::channel((0, None));
        let (hook_invocation, _) = watch::channel((0, None));
        Self {
            bridge_batch,
            hook_invocation,
        }
    }

    pub(crate) fn subscribe_bridge(&self) -> watch::Receiver<(u64, Option<ToolCallBatchId>)> {
        self.bridge_batch.subscribe()
    }

    pub(crate) fn subscribe_hook(&self) -> watch::Receiver<(u64, Option<HookInvocationId>)> {
        self.hook_invocation.subscribe()
    }

    pub(crate) fn set_bridge_batch(&self, id: ToolCallBatchId) {
        self.bridge_batch.send_modify(|(_, slot)| *slot = Some(id));
    }

    pub(crate) fn clear_bridge_batch_if(&self, id: &ToolCallBatchId) {
        self.bridge_batch.send_modify(|(epoch, slot)| {
            if slot.as_ref() == Some(id) {
                *slot = None;
                *epoch = epoch.saturating_add(1);
            }
        });
    }

    pub(crate) fn invalidate_bridge_batch(&self) {
        self.bridge_batch.send_modify(|(epoch, slot)| {
            if slot.take().is_some() {
                *epoch = epoch.saturating_add(1);
            }
        });
    }

    pub(crate) fn invalidate_hook_invocation(&self) {
        self.hook_invocation.send_modify(|(epoch, slot)| {
            if slot.take().is_some() {
                *epoch = epoch.saturating_add(1);
            }
        });
    }
}

/// Owned hook-bridge channel state moved into hook futures so `AgentActor` can poll commands concurrently.
pub(crate) struct HookBridgeState {
    pub(crate) receiver: mpsc::Receiver<HookDecisionCommand>,
    pub(crate) resolution_epoch: AtomicU64,
    pub(crate) active_invocation: watch::Sender<(u64, Option<HookInvocationId>)>,
    pub(crate) sequence: u64,
}

pub(crate) fn bridge_tool_unavailable_diagnostic(tool_name: &str) -> ErrorInfo {
    ErrorInfo::new(
        SUBAGENT_BRIDGE_UNAVAILABLE_CODE,
        &format!("host tool bridge is unavailable for tool `{tool_name}` under FailClosed policy"),
    )
    .expect("static bridge unavailable diagnostic code is valid")
}

pub(crate) fn bridge_hook_unavailable_diagnostic(hook_point: HookPoint) -> ErrorInfo {
    ErrorInfo::new(
        SUBAGENT_HOOK_BRIDGE_UNAVAILABLE_CODE,
        &format!("host hook bridge is unavailable for `{hook_point:?}` under FailClosed policy"),
    )
    .expect("static hook bridge unavailable diagnostic code is valid")
}

/// Checks whether a host-bridged tool hook is subscribed for any call in `calls` under `FailClosed`.
pub(crate) fn fail_closed_tool_hook_violation(
    runtime: &Runtime,
    bridge_policy: BridgePolicy,
    hook_point: HookPoint,
    calls: &[PendingToolCall],
) -> Option<ErrorInfo> {
    if bridge_policy != BridgePolicy::FailClosed {
        return None;
    }
    let subs = runtime.bridge_hook_subscriptions();
    let matched = match hook_point {
        HookPoint::BeforeToolCall => calls
            .iter()
            .any(|call| subs.matches_before_tool_call(call.name())),
        HookPoint::AfterToolCall => calls
            .iter()
            .any(|call| subs.matches_after_tool_call(call.name())),
        _ => false,
    };
    matched.then(|| bridge_hook_unavailable_diagnostic(hook_point))
}

/// Drives any hook future while concurrently polling the budget clock, live commands, and subagent events.
pub(crate) async fn drive_hook_future<T, F>(
    actor: &mut AgentActor,
    phase_token: &CancellationToken,
    clock: &mut ActiveBudgetClock,
    fut: F,
) -> Result<T, AgentError>
where
    F: Future<Output = T>,
{
    actor.phase_token = Some(phase_token.clone());
    let mut fut = Box::pin(fut);
    let mut commands_open = true;
    let mut subagent_events_open = true;
    let output = loop {
        let clock_armed = actor.budget_trip.is_none();
        tokio::select! {
            biased;
            trip = clock.wait_for_trip(), if clock_armed => {
                actor.budget_trip = Some(trip);
                actor.invalidate_active_handoffs();
                phase_token.cancel();
            }
            output = &mut fut => break output,
            command = actor.command_receiver.recv(), if commands_open => {
                let Some(command) = command else {
                    commands_open = false;
                    continue;
                };
                if let Err(err) = actor.handle_command(command, CommandMode::Running).await {
                    actor.phase_token = None;
                    return Err(err);
                }
            }
            subagent_event = actor.subagent_event_receiver.recv(), if subagent_events_open => {
                match actor.forward_subagent_event(subagent_event).await {
                    Ok(open) => subagent_events_open = open,
                    Err(err) => {
                        actor.phase_token = None;
                        return Err(err);
                    }
                }
            }
        }
    };
    actor.phase_token = None;
    Ok(output)
}

pub(crate) enum BeforeStepOutcome {
    Proceed {
        input: StepInput,
        generation_config: GenerationConfig,
        compaction_user_context: Option<String>,
        force_compact: bool,
    },
    Finish {
        status: AgentLoopStatus,
        final_output: Option<String>,
    },
}

pub(crate) async fn run_before_model_hook(
    actor: &mut AgentActor,
    mut input: StepInput,
    phase_token: &CancellationToken,
    clock: &mut ActiveBudgetClock,
) -> Result<BeforeStepOutcome, AgentError> {
    let bridge_policy = actor.config.capabilities.bridge_policy;
    if bridge_policy == BridgePolicy::FailClosed
        && actor
            .runtime
            .bridge_hook_subscriptions()
            .matches_before_model_step()
    {
        return Ok(BeforeStepOutcome::Finish {
            status: AgentLoopStatus::Failed {
                diagnostic: bridge_hook_unavailable_diagnostic(HookPoint::BeforeModelStep),
            },
            final_output: None,
        });
    }

    let Some(mut bridge_state) = actor.hook_bridge.take() else {
        return Err(AgentError::RunClosed);
    };
    let runtime = actor.runtime.clone();
    let loop_permit = actor.loop_permit.clone();
    let sender = actor.message_sender.clone();
    let model_turn = actor.model_turns_run.saturating_add(1);
    let max_model_turns = actor.effective_max_model_turns.unwrap_or(usize::MAX);
    let generation_config = actor.generation_config.clone();
    let hook_token = phase_token.clone();
    let bridge_enabled = bridge_policy == BridgePolicy::HostDriven;

    let (result, updated_input, bridge_state) =
        drive_hook_future(actor, phase_token, clock, async move {
            let ctx = StepHookContext {
                runtime: &runtime,
                model_turn,
                max_model_turns,
                loop_token: &hook_token,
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
            let res = run_before_model_step_hook(&ctx, &mut input, generation_config, bridge).await;
            (res, input, bridge_state)
        })
        .await?;
    actor.hook_bridge = Some(bridge_state);

    match result? {
        BeforeStepHookAction::Proceed {
            generation_config,
            compaction_user_context,
            force_compact,
        } => Ok(BeforeStepOutcome::Proceed {
            input: updated_input,
            generation_config,
            compaction_user_context,
            force_compact,
        }),
        BeforeStepHookAction::Finish {
            status,
            final_output,
        } => Ok(BeforeStepOutcome::Finish {
            status,
            final_output,
        }),
    }
}

pub(crate) enum AfterStepOutcome {
    Accept,
    ContinueWithInput {
        settled_events: Vec<RuntimeJournalEvent>,
        input: StepInput,
    },
    Finish {
        settled_events: Vec<RuntimeJournalEvent>,
        status: AgentLoopStatus,
        final_output: Option<String>,
    },
}

pub(crate) async fn run_after_model_hook(
    actor: &mut AgentActor,
    outcome: &StepOutcome,
    assistant_text: &Option<String>,
    clock: &mut ActiveBudgetClock,
) -> Result<AfterStepOutcome, AgentError> {
    let bridge_policy = actor.config.capabilities.bridge_policy;
    if bridge_policy == BridgePolicy::FailClosed
        && outcome_allows_after_model_hook(outcome)
        && actor
            .runtime
            .bridge_hook_subscriptions()
            .matches_after_model_step()
    {
        actor
            .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                "host hook bridge is unavailable under FailClosed policy",
            ))
            .await?;
        return Ok(AfterStepOutcome::Finish {
            settled_events: Vec::new(),
            status: AgentLoopStatus::Failed {
                diagnostic: bridge_hook_unavailable_diagnostic(HookPoint::AfterModelStep),
            },
            final_output: None,
        });
    }

    let Some(mut bridge_state) = actor.hook_bridge.take() else {
        return Err(AgentError::RunClosed);
    };
    let runtime = actor.runtime.clone();
    let loop_permit = actor.loop_permit.clone();
    let sender = actor.message_sender.clone();
    let model_turn = actor.model_turns_run;
    // Pass `usize::MAX` so live `ExtendBudget` updates are enforced uniformly by `check_pre_step_stop`.
    let max_model_turns = usize::MAX;
    let phase_token = actor.loop_token.child_token();
    let hook_token = phase_token.clone();
    let bridge_enabled = bridge_policy == BridgePolicy::HostDriven;

    let (result, bridge_state) = drive_hook_future(actor, &phase_token, clock, async move {
        let ctx = StepHookContext {
            runtime: &runtime,
            model_turn,
            max_model_turns,
            loop_token: &hook_token,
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
        let res = run_after_model_step_hook(&ctx, outcome, assistant_text, bridge).await;
        (res, bridge_state)
    })
    .await?;
    actor.hook_bridge = Some(bridge_state);

    match result? {
        AfterStepHookAction::Accept => Ok(AfterStepOutcome::Accept),
        AfterStepHookAction::ContinueWithInput {
            settled_events,
            input,
        } => Ok(AfterStepOutcome::ContinueWithInput {
            settled_events,
            input,
        }),
        AfterStepHookAction::Finish {
            settled_events,
            status,
            final_output,
        } => Ok(AfterStepOutcome::Finish {
            settled_events,
            status,
            final_output,
        }),
    }
}
