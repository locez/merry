//! Model-step and tool-wave hook orchestration, shared hook select driver, and `FailClosed` diagnostics.

use super::{
    AgentError, AgentLoopStatus, AgentRunMessage, BridgePolicy,
    actor::AgentActor,
    clock::ActiveBudgetClock,
    helpers::{PendingLoopToolCall, StepOutcome, agent_loop_cancelled_diagnostic},
    output::PendingSettlementKind,
    tools::ToolWaveStatus,
};
use crate::{
    AfterModelDecision, AfterModelStepContext, BeforeModelDecision, BeforeModelStepContext,
    HookInvocationId, HookPoint, Runtime, RuntimeError, StepInput,
    events::ActiveStepPermit,
    hooks::{
        bridge::{
            HookDecisionCommand, StreamHookBridge, evaluate_after_model_step,
            evaluate_before_model_step, has_after_model_hook, has_before_model_hook,
        },
        wave::{
            HookWaveContext, PostBridgeWaveOutcome, PostRuntimeToolOutcome, PreToolWaveOutcome,
            run_post_bridge_tool_hooks, run_post_runtime_tool_hooks, run_pre_tool_wave_hooks,
        },
    },
};
use merry_core::{
    ErrorInfo, PendingToolCall, RuntimeJournalEvent, ToolCallBatchId, ToolCallId, ToolName,
};
use merry_llm::GenerationConfig;
use std::future::Future;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Diagnostic code emitted when `BridgePolicy::FailClosed` encounters a host-bridged tool.
pub(crate) const SUBAGENT_BRIDGE_UNAVAILABLE_CODE: &str = "subagent_bridge_unavailable";

/// Diagnostic code emitted when `BridgePolicy::FailClosed` encounters a host-bridged hook.
pub(crate) const SUBAGENT_HOOK_BRIDGE_UNAVAILABLE_CODE: &str = "subagent_hook_bridge_unavailable";

/// Atomic `(epoch, Option<id>)` watch slots tracking currently live bridge tool and hook handoffs.
#[derive(Clone)]
pub(crate) struct ActiveHandoffs {
    bridge_batch: watch::Sender<(u64, Option<ToolCallBatchId>)>,
    pub(crate) hook_invocation: watch::Sender<(u64, Option<HookInvocationId>)>,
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

    pub(crate) fn invalidate_all(&self) {
        invalidate_slot(&self.bridge_batch);
        invalidate_slot(&self.hook_invocation);
    }
}

fn invalidate_slot<Id>(tx: &watch::Sender<(u64, Option<Id>)>) {
    tx.send_modify(|(epoch, slot)| {
        if slot.take().is_some() {
            *epoch = epoch.saturating_add(1);
        }
    });
}

/// Owned hook-bridge channel state moved into hook futures so `AgentActor` can poll commands concurrently.
pub(crate) struct HookBridgeState {
    pub(crate) receiver: mpsc::Receiver<HookDecisionCommand>,
    pub(crate) active_invocation: watch::Sender<(u64, Option<HookInvocationId>)>,
    pub(crate) sequence: u64,
}

struct OwnedHookContext {
    runtime: Runtime,
    model_turn: usize,
    max_model_turns: usize,
    token: CancellationToken,
    loop_permit: ActiveStepPermit,
    sender: mpsc::Sender<AgentRunMessage>,
    bridge_state: HookBridgeState,
    bridge_enabled: bool,
}

impl OwnedHookContext {
    fn bridge(&mut self) -> Option<StreamHookBridge<'_>> {
        self.bridge_enabled.then_some(StreamHookBridge {
            sender: &self.sender,
            receiver: &mut self.bridge_state.receiver,
            sequence: &mut self.bridge_state.sequence,
            active_invocation: &self.bridge_state.active_invocation,
        })
    }

    fn wave_and_bridge(&mut self) -> (HookWaveContext<'_>, Option<StreamHookBridge<'_>>) {
        let wave = HookWaveContext {
            runtime: &self.runtime,
            model_turn: self.model_turn,
            token: &self.token,
            loop_permit: &self.loop_permit,
        };
        let bridge = self.bridge_enabled.then_some(StreamHookBridge {
            sender: &self.sender,
            receiver: &mut self.bridge_state.receiver,
            sequence: &mut self.bridge_state.sequence,
            active_invocation: &self.bridge_state.active_invocation,
        });
        (wave, bridge)
    }

    async fn settle_hook_stop(
        &self,
        reason: &str,
    ) -> Result<Vec<RuntimeJournalEvent>, RuntimeError> {
        self.runtime
            .settle_pending_tool_calls_stopped_by_hook_with_active_permit(reason, &self.loop_permit)
            .await
    }
}

pub(crate) fn bridge_tool_unavailable_diagnostic(tool_name: &str) -> ErrorInfo {
    ErrorInfo::new(
        SUBAGENT_BRIDGE_UNAVAILABLE_CODE,
        &format!("host tool bridge is unavailable for tool `{tool_name}` under FailClosed policy"),
    )
    .expect("static bridge unavailable diagnostic code is valid")
}

fn bridge_hook_unavailable_diagnostic(hook_point: HookPoint) -> ErrorInfo {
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

async fn drive_bridged_hook<T, Fut>(
    actor: &mut AgentActor,
    phase_token: &CancellationToken,
    model_turn: usize,
    clock: &mut ActiveBudgetClock,
    run: impl FnOnce(OwnedHookContext) -> Fut,
) -> Result<T, AgentError>
where
    Fut: Future<Output = (T, OwnedHookContext)>,
{
    let Some(bridge_state) = actor.hook_bridge.take() else {
        return Err(AgentError::RunClosed);
    };
    let owned = OwnedHookContext {
        runtime: actor.runtime.clone(),
        model_turn,
        max_model_turns: actor.effective_max_model_turns.unwrap_or(usize::MAX),
        token: phase_token.clone(),
        loop_permit: actor.loop_permit.clone(),
        sender: actor.message_sender.clone(),
        bridge_state,
        bridge_enabled: actor.config.capabilities.bridge_policy == BridgePolicy::HostDriven,
    };

    actor.phase_token = Some(phase_token.clone());
    let mut fut = Box::pin(run(owned));
    let result = loop {
        let clock_armed = actor.budget_trip.is_none();
        tokio::select! {
            biased;
            trip = clock.wait_for_trip(), if clock_armed => {
                actor.budget_trip = Some(trip);
                actor.invalidate_active_handoffs();
                phase_token.cancel();
            }
            output = &mut fut => break Ok(output),
            bg = actor.background.next_running(), if actor.background.is_open() => {
                if let Some(bg) = bg
                    && let Err(err) = actor.handle_background_running(bg).await
                {
                    phase_token.cancel();
                    break Err(err);
                }
            }
        }
    };
    actor.phase_token = None;
    let (result, owned) = result?;
    actor.hook_bridge = Some(owned.bridge_state);
    Ok(result)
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
    if actor.config.capabilities.bridge_policy == BridgePolicy::FailClosed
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

    let model_turn = actor.model_turns_run.saturating_add(1);
    let step_generation_config = actor.generation_config.clone();
    let outcome = drive_bridged_hook(
        actor,
        phase_token,
        model_turn,
        clock,
        |mut owned| async move {
            let res = async {
                if !has_before_model_hook(&owned.runtime, owned.bridge_enabled) {
                    return Ok(BeforeStepOutcome::Proceed {
                        input,
                        generation_config: step_generation_config,
                        compaction_user_context: None,
                        force_compact: false,
                    });
                }
                let context = BeforeModelStepContext {
                    session_id: owned.runtime.session_id().clone(),
                    model_turn: owned.model_turn,
                    max_model_turns: owned.max_model_turns,
                    session_usage: owned.runtime.usage().await,
                    generation_config: step_generation_config.clone(),
                };
                let (runtime, token) = (owned.runtime.clone(), owned.token.clone());
                let mut bridge = owned.bridge();
                let decision =
                    match evaluate_before_model_step(&runtime, context, &token, bridge.as_mut())
                        .await
                    {
                        Ok(decision) => decision,
                        Err(RuntimeError::HookCancelled { .. }) => {
                            return Ok(BeforeStepOutcome::Finish {
                                status: AgentLoopStatus::Cancelled {
                                    diagnostic: agent_loop_cancelled_diagnostic(),
                                },
                                final_output: None,
                            });
                        }
                        Err(source) => return Err(source),
                    };
                match decision {
                    BeforeModelDecision::Continue {
                        generation_override,
                        dynamic_steering_note,
                        force_compact,
                        ephemeral_blocks,
                        compaction_user_context,
                    } => {
                        if let Some(note) = dynamic_steering_note
                            && !note.trim().is_empty()
                        {
                            input.append_steering_note(&note)?;
                        }
                        if !ephemeral_blocks.is_empty() {
                            input.append_hook_ephemeral_blocks(ephemeral_blocks);
                        }
                        Ok(BeforeStepOutcome::Proceed {
                            input,
                            generation_config: generation_override
                                .unwrap_or(step_generation_config),
                            compaction_user_context,
                            force_compact,
                        })
                    }
                    BeforeModelDecision::StopTurn {
                        reason,
                        final_output,
                    } => Ok(BeforeStepOutcome::Finish {
                        status: AgentLoopStatus::StoppedByHook {
                            hook_point: HookPoint::BeforeModelStep,
                            reason,
                        },
                        final_output,
                    }),
                }
            }
            .await;
            (res, owned)
        },
    )
    .await?;
    Ok(outcome?)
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

fn outcome_allows_after_model_hook(outcome: &StepOutcome) -> bool {
    matches!(
        outcome,
        StepOutcome::Completed
            | StepOutcome::Pending(
                PendingLoopToolCall::Runtime(_)
                    | PendingLoopToolCall::Bridge(_)
                    | PendingLoopToolCall::FinalOutput(_)
            )
            | StepOutcome::PendingBatch(_)
    )
}

fn pending_tool_names_for_outcome(outcome: &StepOutcome) -> Vec<ToolName> {
    match outcome {
        StepOutcome::Pending(
            PendingLoopToolCall::Runtime(call)
            | PendingLoopToolCall::Bridge(call)
            | PendingLoopToolCall::FinalOutput(call),
        ) => vec![call.name().clone()],
        StepOutcome::PendingBatch(calls) => calls
            .iter()
            .map(|call| match call {
                PendingLoopToolCall::Runtime(c)
                | PendingLoopToolCall::Bridge(c)
                | PendingLoopToolCall::FinalOutput(c) => c.name().clone(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) async fn run_after_model_hook(
    actor: &mut AgentActor,
    outcome: &StepOutcome,
    assistant_text: &Option<String>,
    clock: &mut ActiveBudgetClock,
) -> Result<AfterStepOutcome, AgentError> {
    if !outcome_allows_after_model_hook(outcome) {
        return Ok(AfterStepOutcome::Accept);
    }
    if actor.config.capabilities.bridge_policy == BridgePolicy::FailClosed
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

    let model_turn = actor.model_turns_run;
    let phase_token = actor.loop_token.child_token();
    let result = drive_bridged_hook(
        actor,
        &phase_token,
        model_turn,
        clock,
        |mut owned| async move {
            let res = async {
                if !has_after_model_hook(&owned.runtime, owned.bridge_enabled) {
                    return Ok(AfterStepOutcome::Accept);
                }
                let context = AfterModelStepContext {
                    session_id: owned.runtime.session_id().clone(),
                    model_turn: owned.model_turn,
                    max_model_turns: owned.max_model_turns,
                    assistant_text: assistant_text.clone(),
                    pending_tool_names: pending_tool_names_for_outcome(outcome),
                    is_final_turn: matches!(
                        outcome,
                        StepOutcome::Completed
                            | StepOutcome::Pending(PendingLoopToolCall::FinalOutput(_))
                    ),
                    session_usage: owned.runtime.usage().await,
                    actor: owned.runtime.permission_actor(),
                    depth: owned.runtime.delegation_depth(),
                };
                let (runtime, token) = (owned.runtime.clone(), owned.token.clone());
                let decision = {
                    let mut bridge = owned.bridge();
                    evaluate_after_model_step(&runtime, context, &token, bridge.as_mut()).await
                };
                let decision = match decision {
                    Ok(decision) => decision,
                    Err(RuntimeError::HookCancelled { .. }) => {
                        let settled_events = owned
                            .settle_hook_stop("cancelled during after_model_step hook")
                            .await?;
                        return Ok(AfterStepOutcome::Finish {
                            settled_events,
                            status: AgentLoopStatus::Cancelled {
                                diagnostic: agent_loop_cancelled_diagnostic(),
                            },
                            final_output: None,
                        });
                    }
                    Err(source) => {
                        let _ = owned
                            .settle_hook_stop("failed during after_model_step hook")
                            .await;
                        return Err(source);
                    }
                };
                match decision {
                    AfterModelDecision::Accept => Ok(AfterStepOutcome::Accept),
                    AfterModelDecision::ContinueWithInput { text } => {
                        let settled_events = owned
                            .settle_hook_stop("skipped by after_model_step hook continuation")
                            .await?;
                        Ok(AfterStepOutcome::ContinueWithInput {
                            settled_events,
                            input: StepInput::loop_control_text(&text)?,
                        })
                    }
                    AfterModelDecision::StopTurn {
                        reason,
                        final_output,
                    } => {
                        let settled_events = owned.settle_hook_stop(&reason).await?;
                        Ok(AfterStepOutcome::Finish {
                            settled_events,
                            status: AgentLoopStatus::StoppedByHook {
                                hook_point: HookPoint::AfterModelStep,
                                reason,
                            },
                            final_output: final_output.or_else(|| assistant_text.clone()),
                        })
                    }
                }
            }
            .await;
            (res, owned)
        },
    )
    .await?;
    Ok(result?)
}

pub(crate) enum PreWaveResult {
    Proceed(Vec<PendingToolCall>),
    Finish(ToolWaveStatus),
}

pub(crate) async fn settle_cancelled_wave(
    actor: &mut AgentActor,
    diagnostic: ErrorInfo,
) -> Result<ToolWaveStatus, AgentError> {
    actor
        .settle_all_pending_tool_calls(actor.stop_settlement_kind())
        .await?;
    if actor.has_stop_signal() {
        return Ok(ToolWaveStatus::Continue);
    }
    Ok(ToolWaveStatus::Finish {
        status: AgentLoopStatus::Cancelled { diagnostic },
        final_output: None,
    })
}

pub(crate) async fn handle_tool_hook_error(
    actor: &mut AgentActor,
    source: RuntimeError,
    abandon_reason: &str,
) -> Result<ToolWaveStatus, AgentError> {
    if matches!(source, RuntimeError::HookCancelled { .. }) {
        return settle_cancelled_wave(actor, agent_loop_cancelled_diagnostic()).await;
    }
    let _ = actor
        .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(abandon_reason))
        .await;
    Err(AgentError::Runtime { source })
}

pub(crate) async fn finish_stopped_by_tool_hook(
    actor: &mut AgentActor,
    hook_point: HookPoint,
    reason: String,
    final_output: Option<String>,
) -> Result<ToolWaveStatus, AgentError> {
    actor
        .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(&reason))
        .await?;
    Ok(ToolWaveStatus::Finish {
        status: AgentLoopStatus::StoppedByHook { hook_point, reason },
        final_output,
    })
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

    let model_turn = actor.model_turns_run;
    let phase_token = actor.loop_token.child_token();
    let outcome = drive_bridged_hook(
        actor,
        &phase_token,
        model_turn,
        clock,
        |mut owned| async move {
            let res = {
                let (wave, mut bridge) = owned.wave_and_bridge();
                run_pre_tool_wave_hooks(&wave, calls, is_bridge_tool, bridge.as_mut()).await
            };
            (res, owned)
        },
    )
    .await?;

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
            Ok(PreWaveResult::Finish(
                finish_stopped_by_tool_hook(actor, HookPoint::BeforeToolCall, reason, final_output)
                    .await?,
            ))
        }
        Err(source) => Ok(PreWaveResult::Finish(
            handle_tool_hook_error(actor, source, "aborted after before_tool_call hook failure")
                .await?,
        )),
    }
}

pub(crate) async fn run_post_runtime_hooks(
    actor: &mut AgentActor,
    calls: &[PendingToolCall],
    events: Vec<RuntimeJournalEvent>,
    clock: &mut ActiveBudgetClock,
) -> Result<Option<ToolWaveStatus>, AgentError> {
    let model_turn = actor.model_turns_run;
    let phase_token = actor.loop_token.child_token();
    let events_ref = &events;
    let outcome = drive_bridged_hook(
        actor,
        &phase_token,
        model_turn,
        clock,
        |mut owned| async move {
            let res = {
                let (wave, mut bridge) = owned.wave_and_bridge();
                run_post_runtime_tool_hooks(&wave, calls, events_ref, bridge.as_mut()).await
            };
            (res, owned)
        },
    )
    .await?;

    actor.send_journal_events_best_effort(events).await;
    match outcome {
        Ok(PostRuntimeToolOutcome::Continue) => Ok(None),
        Ok(PostRuntimeToolOutcome::StoppedByHook {
            reason,
            final_output,
        }) => Ok(Some(
            finish_stopped_by_tool_hook(actor, HookPoint::AfterToolCall, reason, final_output)
                .await?,
        )),
        Err(source) => Ok(Some(
            handle_tool_hook_error(actor, source, "aborted after after_tool_call hook failure")
                .await?,
        )),
    }
}

pub(crate) async fn run_post_bridge_hooks(
    actor: &mut AgentActor,
    calls: &[PendingToolCall],
    outcomes: Vec<(ToolCallId, crate::ToolExecutionOutcome)>,
    clock: &mut ActiveBudgetClock,
) -> Result<Result<PostBridgeWaveOutcome, RuntimeError>, AgentError> {
    let model_turn = actor.model_turns_run;
    let phase_token = actor.loop_token.child_token();
    drive_bridged_hook(
        actor,
        &phase_token,
        model_turn,
        clock,
        |mut owned| async move {
            let res = {
                let (wave, mut bridge) = owned.wave_and_bridge();
                run_post_bridge_tool_hooks(
                    wave.runtime,
                    calls,
                    outcomes,
                    wave.model_turn,
                    wave.token,
                    bridge.as_mut(),
                )
                .await
            };
            (res, owned)
        },
    )
    .await
}
