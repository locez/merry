//! Model-step hook evaluation helpers (`before_model_step` and `after_model_step`).

use super::{
    AgentLoopStatus,
    helpers::{PendingLoopToolCall, StepOutcome, agent_loop_cancelled_diagnostic},
};
use crate::{
    AfterModelDecision, AfterModelStepContext, BeforeModelDecision, BeforeModelStepContext,
    HookPoint, Runtime, RuntimeError, StepInput,
    events::ActiveStepPermit,
    hooks::bridge::{
        StreamHookBridge, evaluate_after_model_step, evaluate_before_model_step,
        has_after_model_hook, has_before_model_hook,
    },
};
use merry_core::{RuntimeJournalEvent, ToolName};
use merry_llm::GenerationConfig;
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
    Proceed {
        generation_config: GenerationConfig,
        compaction_user_context: Option<String>,
        force_compact: bool,
    },
    Finish {
        status: AgentLoopStatus,
        final_output: Option<String>,
    },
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

/// Outcome of evaluating `after_model_step` hooks for one model step.
pub(crate) enum AfterStepHookAction {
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

fn pending_tool_names_for_outcome(outcome: &StepOutcome) -> Vec<ToolName> {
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
