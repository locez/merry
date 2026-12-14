//! Shared model-step hook orchestration for synchronous and streaming agent loops.

use super::{
    AgentLoopBlockedReason, AgentLoopError, AgentLoopResult, AgentLoopStatus, AgentRunMessage,
    PendingLoopToolCall, StepOutcome, agent_loop_cancelled_diagnostic,
    agent_loop_stream_error_with_source, finish_agent_loop_result, publish_journal_event,
    tool_execution_cancelled_diagnostic, tool_flow::ToolWaveOutcome, trace_loop_error,
};
use crate::{
    AfterModelDecision, AfterModelStepContext, BeforeModelDecision, BeforeModelStepContext,
    HookPoint, Runtime, RuntimeError, StepInput,
    events::{ActiveStepPermit, RuntimeEventProjector},
    hooks::{
        bridge::{
            StreamHookBridge, evaluate_after_model_step, evaluate_before_model_step,
            has_after_model_hook, has_before_model_hook,
        },
        wave::{
            HookWaveContext, PostRuntimeToolOutcome, PreToolWaveOutcome, run_pre_tool_wave_hooks,
        },
    },
};
use merry_core::{RuntimeJournalEvent, ToolName};
use merry_llm::GenerationConfig;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Shared runtime/loop metadata passed to step-level hook helpers.
pub(crate) struct StepHookContext<'a> {
    pub(crate) runtime: &'a Runtime,
    pub(crate) model_turn: usize,
    pub(crate) max_model_turns: usize,
    pub(crate) loop_token: &'a CancellationToken,
    pub(crate) loop_permit: &'a ActiveStepPermit,
}

/// Outcome of evaluating `before_model_step` hooks for one model step.
pub(crate) enum BeforeStepHookAction {
    /// Proceed with the model step using the (possibly updated) generation
    /// config, optional dynamic compaction focus context, and whether a hook
    /// requested pre-step compaction.
    Proceed {
        generation_config: GenerationConfig,
        compaction_user_context: Option<String>,
        force_compact: bool,
    },
    /// Terminate the loop cleanly (`StoppedByHook` or `Cancelled`).
    Finish {
        status: AgentLoopStatus,
        final_output: Option<String>,
    },
}

/// Live stream sink for publishing compaction journal events during `force_compact`.
pub(crate) struct StreamCompactionSink<'a> {
    pub(crate) projector: &'a mut RuntimeEventProjector,
    pub(crate) sender: &'a mpsc::Sender<AgentRunMessage>,
}

/// Evaluates `before_model_step` hooks and applies steering notes, ephemeral
/// blocks, and generation overrides in place.
pub(crate) async fn run_before_model_step_hook(
    ctx: &StepHookContext<'_>,
    input: &mut StepInput,
    step_generation_config: GenerationConfig,
    bridge: Option<&mut StreamHookBridge<'_>>,
) -> Result<BeforeStepHookAction, RuntimeError> {
    let runtime = ctx.runtime;
    if !has_before_model_hook(runtime, bridge.is_some()) {
        return Ok(BeforeStepHookAction::Proceed {
            generation_config: step_generation_config,
            compaction_user_context: None,
            force_compact: false,
        });
    }

    let context = BeforeModelStepContext {
        session_id: runtime.session_id().clone(),
        model_turn: ctx.model_turn,
        max_model_turns: ctx.max_model_turns,
        session_usage: runtime.usage().await,
        generation_config: step_generation_config.clone(),
    };
    let decision = match evaluate_before_model_step(runtime, context, ctx.loop_token, bridge).await
    {
        Ok(decision) => decision,
        Err(RuntimeError::HookCancelled { .. }) => {
            return Ok(BeforeStepHookAction::Finish {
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
            let effective_gen = generation_override.unwrap_or(step_generation_config);
            if let Some(note) = dynamic_steering_note
                && !note.trim().is_empty()
            {
                input.append_steering_note(&note)?;
            }
            if !ephemeral_blocks.is_empty() {
                input.append_hook_ephemeral_blocks(ephemeral_blocks);
            }
            Ok(BeforeStepHookAction::Proceed {
                generation_config: effective_gen,
                compaction_user_context,
                force_compact,
            })
        }
        BeforeModelDecision::StopTurn {
            reason,
            final_output,
        } => Ok(BeforeStepHookAction::Finish {
            status: AgentLoopStatus::StoppedByHook {
                hook_point: HookPoint::BeforeModelStep,
                reason,
            },
            final_output,
        }),
    }
}

/// Runs hook-requested `force_compact`, recording and emitting
/// `CompactionStarted` live once compaction begins and `CompactionCompleted`
/// only after durable checkpoint installation succeeds.
pub(crate) async fn run_hook_force_compaction(
    ctx: &StepHookContext<'_>,
    user_context: Option<String>,
    events: &mut Vec<RuntimeJournalEvent>,
    mut stream: Option<StreamCompactionSink<'_>>,
) -> Result<(), RuntimeError> {
    let (started_tx, mut started_rx) = tokio::sync::oneshot::channel();
    let (retry_tx, mut retry_rx) = tokio::sync::mpsc::channel(8);
    let compact_fut = ctx.runtime.compact_context_with_active_permit(
        None,
        user_context,
        ctx.loop_token.clone(),
        ctx.loop_permit.clone(),
        started_tx,
        Some(retry_tx),
    );
    tokio::pin!(compact_fut);

    let mut started_emitted = false;
    let result = loop {
        tokio::select! {
            biased;
            started = &mut started_rx, if !started_emitted => {
                started_emitted = true;
                if started.is_ok() && !ctx.loop_token.is_cancelled() {
                    let event = ctx.runtime.record_compaction_started().await;
                    emit_compaction_event(ctx.runtime, events, stream.as_mut(), event).await?;
                }
            }
            Some(retry_event) = retry_rx.recv() => {
                if !ctx.loop_token.is_cancelled() {
                    let event = ctx.runtime.record_model_retry_event(retry_event).await;
                    emit_compaction_event(ctx.runtime, events, stream.as_mut(), event).await?;
                }
            }
            result = &mut compact_fut => break result,
        }
    };

    if !started_emitted && !ctx.loop_token.is_cancelled() && started_rx.try_recv().is_ok() {
        let event = ctx.runtime.record_compaction_started().await;
        emit_compaction_event(ctx.runtime, events, stream.as_mut(), event).await?;
    }
    while !ctx.loop_token.is_cancelled()
        && let Ok(retry_event) = retry_rx.try_recv()
    {
        let event = ctx.runtime.record_model_retry_event(retry_event).await;
        emit_compaction_event(ctx.runtime, events, stream.as_mut(), event).await?;
    }

    if let Some(outcome) = result? {
        let event = ctx.runtime.record_compaction_completed(&outcome).await;
        emit_compaction_event(ctx.runtime, events, stream.as_mut(), event).await?;
    }
    Ok(())
}

async fn emit_compaction_event(
    runtime: &Runtime,
    events: &mut Vec<RuntimeJournalEvent>,
    stream: Option<&mut StreamCompactionSink<'_>>,
    event: RuntimeJournalEvent,
) -> Result<(), RuntimeError> {
    if let Some(sink) = stream {
        publish_journal_event(runtime, sink.projector, sink.sender, events, event).await?;
    } else {
        events.push(event);
    }
    Ok(())
}

/// Outcome of evaluating `after_model_step` hooks for one model step.
pub(crate) enum AfterStepHookAction {
    /// Continue normal runtime control flow for this step outcome.
    Accept,
    /// Continue the loop with a dynamic control message after publishing `settled_events`.
    ContinueWithInput {
        settled_events: Vec<RuntimeJournalEvent>,
        input: StepInput,
    },
    /// Terminate the loop cleanly after publishing `settled_events`.
    Finish {
        settled_events: Vec<RuntimeJournalEvent>,
        status: AgentLoopStatus,
        final_output: Option<String>,
    },
}

/// Returns whether `outcome` is eligible for `after_model_step` hook inspection.
pub(crate) fn outcome_allows_after_model_hook(outcome: &StepOutcome) -> bool {
    matches!(
        outcome,
        StepOutcome::Completed
            | StepOutcome::Pending(
                PendingLoopToolCall::Runtime(_) | PendingLoopToolCall::Bridge(_)
            )
            | StepOutcome::PendingBatch(_)
    )
}

/// Extracts ordered pending tool names from a classified step outcome.
pub(crate) fn pending_tool_names_for_outcome(outcome: &StepOutcome) -> Vec<ToolName> {
    match outcome {
        StepOutcome::Pending(
            PendingLoopToolCall::Runtime(call) | PendingLoopToolCall::Bridge(call),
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

/// Evaluates `after_model_step` hooks and settles pending tool calls on continuation,
/// stop, cancellation, or hook failure.
pub(crate) async fn run_after_model_step_hook(
    ctx: &StepHookContext<'_>,
    outcome: &StepOutcome,
    step_final_output: &Option<String>,
    bridge: Option<&mut StreamHookBridge<'_>>,
) -> Result<AfterStepHookAction, RuntimeError> {
    let runtime = ctx.runtime;
    if !has_after_model_hook(runtime, bridge.is_some()) || !outcome_allows_after_model_hook(outcome)
    {
        return Ok(AfterStepHookAction::Accept);
    }

    let context = AfterModelStepContext {
        session_id: runtime.session_id().clone(),
        model_turn: ctx.model_turn,
        max_model_turns: ctx.max_model_turns,
        assistant_text: step_final_output.clone(),
        pending_tool_names: pending_tool_names_for_outcome(outcome),
        is_final_turn: matches!(outcome, StepOutcome::Completed),
        session_usage: runtime.usage().await,
    };

    let decision = match evaluate_after_model_step(runtime, context, ctx.loop_token, bridge).await {
        Ok(decision) => decision,
        Err(RuntimeError::HookCancelled { .. }) => {
            let settled_events = runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    "cancelled during after_model_step hook",
                    ctx.loop_permit,
                )
                .await?;
            return Ok(AfterStepHookAction::Finish {
                settled_events,
                status: AgentLoopStatus::Cancelled {
                    diagnostic: agent_loop_cancelled_diagnostic(),
                },
                final_output: None,
            });
        }
        Err(source) => {
            let _ = runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    "failed during after_model_step hook",
                    ctx.loop_permit,
                )
                .await;
            return Err(source);
        }
    };

    match decision {
        AfterModelDecision::Accept => Ok(AfterStepHookAction::Accept),
        AfterModelDecision::ContinueWithInput { text } => {
            let settled_events = runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    "skipped by after_model_step hook continuation",
                    ctx.loop_permit,
                )
                .await?;
            if ctx.model_turn >= ctx.max_model_turns {
                return Ok(AfterStepHookAction::Finish {
                    settled_events,
                    status: AgentLoopStatus::Blocked {
                        reason: AgentLoopBlockedReason::MaxModelTurnsReached {
                            max_model_turns: ctx.max_model_turns,
                        },
                    },
                    final_output: None,
                });
            }
            let input = StepInput::loop_control_text(&text)?;
            Ok(AfterStepHookAction::ContinueWithInput {
                settled_events,
                input,
            })
        }
        AfterModelDecision::StopTurn {
            reason,
            final_output,
        } => {
            let settled_events = runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    &reason,
                    ctx.loop_permit,
                )
                .await?;
            Ok(AfterStepHookAction::Finish {
                settled_events,
                status: AgentLoopStatus::StoppedByHook {
                    hook_point: HookPoint::AfterModelStep,
                    reason,
                },
                final_output: final_output.or_else(|| step_final_output.clone()),
            })
        }
    }
}

/// Publishes a batch of settled journal events on a streaming agent loop.
pub(crate) async fn publish_stream_events(
    runtime: &Runtime,
    projector: &mut RuntimeEventProjector,
    sender: &mpsc::Sender<AgentRunMessage>,
    events: &mut Vec<RuntimeJournalEvent>,
    new_events: Vec<RuntimeJournalEvent>,
    model_turns_run: usize,
) -> Result<(), AgentLoopError> {
    for event in new_events {
        publish_journal_event(runtime, projector, sender, events, event)
            .await
            .map_err(|source| {
                agent_loop_stream_error_with_source(runtime, model_turns_run, events, source)
            })?;
    }
    Ok(())
}

/// Handles a streaming tool-wave outcome, settling pending calls on hook stops/failures.
pub(crate) async fn handle_stream_wave_outcome(
    runtime: &Runtime,
    loop_permit: &ActiveStepPermit,
    projector: &mut RuntimeEventProjector,
    sender: &mpsc::Sender<AgentRunMessage>,
    events: &mut Vec<RuntimeJournalEvent>,
    model_turns_run: usize,
    wave_outcome: Result<ToolWaveOutcome, RuntimeError>,
) -> Option<Result<AgentLoopResult, AgentLoopError>> {
    match wave_outcome {
        Ok(ToolWaveOutcome::Continue) => None,
        Ok(ToolWaveOutcome::StoppedByHook(stop)) => {
            let settled = match runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    &stop.reason,
                    loop_permit,
                )
                .await
            {
                Ok(settled) => settled,
                Err(source) => {
                    return Some(Err(agent_loop_stream_error_with_source(
                        runtime,
                        model_turns_run,
                        events,
                        source,
                    )));
                }
            };
            if let Err(err) =
                publish_stream_events(runtime, projector, sender, events, settled, model_turns_run)
                    .await
            {
                return Some(Err(err));
            }
            let taken_events = std::mem::take(events);
            Some(Ok(finish_agent_loop_result(
                runtime,
                AgentLoopStatus::StoppedByHook {
                    hook_point: stop.hook_point,
                    reason: stop.reason,
                },
                taken_events,
                model_turns_run,
                stop.final_output,
            )
            .await))
        }
        Ok(ToolWaveOutcome::RuntimeError(RuntimeError::ToolExecutionCancelled {
            call_id, ..
        }))
        | Err(RuntimeError::ToolExecutionCancelled { call_id, .. }) => {
            let taken_events = std::mem::take(events);
            Some(Ok(finish_agent_loop_result(
                runtime,
                AgentLoopStatus::Cancelled {
                    diagnostic: tool_execution_cancelled_diagnostic(&call_id),
                },
                taken_events,
                model_turns_run,
                None,
            )
            .await))
        }
        Err(RuntimeError::HookCancelled { .. }) => {
            let _ = runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    "cancelled during tool hook",
                    loop_permit,
                )
                .await;
            let taken_events = std::mem::take(events);
            Some(Ok(finish_agent_loop_result(
                runtime,
                AgentLoopStatus::Cancelled {
                    diagnostic: agent_loop_cancelled_diagnostic(),
                },
                taken_events,
                model_turns_run,
                None,
            )
            .await))
        }
        Ok(ToolWaveOutcome::RuntimeError(error)) => Some(Err(agent_loop_stream_error_with_source(
            runtime,
            model_turns_run,
            events,
            error,
        ))),
        Err(error) => {
            if matches!(error, RuntimeError::HookFailed { .. }) {
                let _ = runtime
                    .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                        "aborted after hook failure",
                        loop_permit,
                    )
                    .await;
            }
            Some(Err(agent_loop_stream_error_with_source(
                runtime,
                model_turns_run,
                events,
                error,
            )))
        }
    }
}

pub(crate) enum DriverPreHookOutcome {
    Proceed(Vec<merry_core::PendingToolCall>),
    Finish(Box<Result<AgentLoopResult, AgentLoopError>>),
}

pub(crate) async fn run_driver_pre_tool_hooks(
    wave: &HookWaveContext<'_>,
    calls: Vec<merry_core::PendingToolCall>,
    events: &mut Vec<merry_core::RuntimeJournalEvent>,
) -> DriverPreHookOutcome {
    match run_pre_tool_wave_hooks(wave, calls, false, None).await {
        Ok(PreToolWaveOutcome::Proceed {
            pre_events,
            allowed_calls,
        }) => {
            events.extend(pre_events);
            DriverPreHookOutcome::Proceed(allowed_calls)
        }
        Ok(PreToolWaveOutcome::StoppedByHook {
            pre_events,
            reason,
            final_output,
        }) => {
            events.extend(pre_events);
            let settled = match wave
                .runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    &reason,
                    wave.loop_permit,
                )
                .await
            {
                Ok(settled) => settled,
                Err(source) => {
                    return DriverPreHookOutcome::Finish(Box::new(Err(AgentLoopError::new(
                        std::mem::take(events),
                        source,
                    ))));
                }
            };
            events.extend(settled);
            DriverPreHookOutcome::Finish(Box::new(Ok(finish_agent_loop_result(
                wave.runtime,
                AgentLoopStatus::StoppedByHook {
                    hook_point: HookPoint::BeforeToolCall,
                    reason,
                },
                std::mem::take(events),
                wave.model_turn,
                final_output,
            )
            .await)))
        }
        Err(RuntimeError::HookCancelled { .. }) => {
            let _ = wave
                .runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    "cancelled during before_tool_call hook",
                    wave.loop_permit,
                )
                .await;
            DriverPreHookOutcome::Finish(Box::new(Ok(finish_agent_loop_result(
                wave.runtime,
                AgentLoopStatus::Cancelled {
                    diagnostic: agent_loop_cancelled_diagnostic(),
                },
                std::mem::take(events),
                wave.model_turn,
                None,
            )
            .await)))
        }
        Err(source) => {
            let _ = wave
                .runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    "failed during before_tool_call hook",
                    wave.loop_permit,
                )
                .await;
            trace_loop_error(wave.runtime.session_id().as_str(), wave.model_turn, &source);
            DriverPreHookOutcome::Finish(Box::new(Err(AgentLoopError::new(
                std::mem::take(events),
                source,
            ))))
        }
    }
}

pub(crate) async fn handle_driver_post_tool_outcome(
    wave: &HookWaveContext<'_>,
    post_outcome: Result<PostRuntimeToolOutcome, RuntimeError>,
    events: &mut Vec<merry_core::RuntimeJournalEvent>,
) -> Option<Result<AgentLoopResult, AgentLoopError>> {
    match post_outcome {
        Ok(PostRuntimeToolOutcome::Continue) => None,
        Ok(PostRuntimeToolOutcome::StoppedByHook {
            reason,
            final_output,
        }) => {
            let settled = match wave
                .runtime
                .settle_pending_tool_calls_stopped_by_hook_with_active_permit(
                    &reason,
                    wave.loop_permit,
                )
                .await
            {
                Ok(settled) => settled,
                Err(source) => {
                    return Some(Err(AgentLoopError::new(std::mem::take(events), source)));
                }
            };
            events.extend(settled);
            Some(Ok(finish_agent_loop_result(
                wave.runtime,
                AgentLoopStatus::StoppedByHook {
                    hook_point: HookPoint::AfterToolCall,
                    reason,
                },
                std::mem::take(events),
                wave.model_turn,
                final_output,
            )
            .await))
        }
        Err(RuntimeError::HookCancelled { .. }) => Some(Ok(finish_agent_loop_result(
            wave.runtime,
            AgentLoopStatus::Cancelled {
                diagnostic: agent_loop_cancelled_diagnostic(),
            },
            std::mem::take(events),
            wave.model_turn,
            None,
        )
        .await)),
        Err(source) => {
            trace_loop_error(wave.runtime.session_id().as_str(), wave.model_turn, &source);
            Some(Err(AgentLoopError::new(std::mem::take(events), source)))
        }
    }
}
