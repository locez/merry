//! Pure step-classification, tool-wave partitioning, ephemeral context, and diagnostic helpers.

use super::AgentLoopBlockedReason;
use crate::{
    EphemeralContextScope, EphemeralTurnContext, FinalOutput, FinalOutputContract, PromptBlock,
    Runtime, RuntimeError, StepContext, StepInput,
    events::ActiveStepPermit,
    final_output::{ResolvedFinalOutputContract, ResolvedStructuredOutputMode},
    subagent::completion_notification_text,
};
use merry_core::{
    ErrorInfo, PendingToolCall, RuntimeJournalEvent, RuntimeJournalPayload, ToolCallBatchId,
    ToolCallId,
};
use merry_llm::GenerationConfig;
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;

/// Tracks `AllSteps`-scoped ephemeral prompt blocks across continuation steps of one user turn.
#[derive(Debug, Default)]
pub(crate) struct TurnEphemeralState {
    active_all_steps: Option<Vec<PromptBlock>>,
}

impl TurnEphemeralState {
    pub(crate) fn prepare_step_input(&mut self, input: &mut StepInput) {
        if !input.user_messages_for_history().is_empty() {
            self.active_all_steps = input.ephemeral_context().and_then(|ctx| {
                (ctx.scope() == EphemeralContextScope::AllSteps && !ctx.is_empty())
                    .then(|| ctx.blocks().to_vec())
            });
        } else if let Some(blocks) = self.active_all_steps.as_ref()
            && input.ephemeral_context().is_none()
            && let Ok(ctx) =
                EphemeralTurnContext::new(blocks.clone(), EphemeralContextScope::AllSteps)
        {
            input.set_ephemeral_context(ctx);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.active_all_steps = None;
    }
}

/// Classification of the journal events emitted by one model step.
pub(crate) enum StepOutcome {
    Completed,
    Failed(ErrorInfo),
    Cancelled(ErrorInfo),
    ToolResultRecorded,
    Pending(PendingLoopToolCall),
    PendingBatch(Vec<PendingLoopToolCall>),
    Blocked(AgentLoopBlockedReason),
}

/// Pending tool call tagged by execution boundary.
#[derive(Clone)]
pub(crate) enum PendingLoopToolCall {
    Runtime(PendingToolCall),
    Bridge(PendingToolCall),
    FinalOutput(PendingToolCall),
}

/// Contiguous wave of same-boundary pending tool calls in model order.
pub(crate) enum PendingLoopToolWave {
    Runtime(Vec<PendingToolCall>),
    Bridge(Vec<PendingToolCall>),
}

/// Groups ordered pending runtime and bridge tool calls into contiguous
/// execution waves while preserving model call order.
pub(crate) fn partition_tool_waves(calls: Vec<PendingLoopToolCall>) -> Vec<PendingLoopToolWave> {
    let mut waves = Vec::new();
    for call in calls {
        match call {
            PendingLoopToolCall::Runtime(call) => match waves.last_mut() {
                Some(PendingLoopToolWave::Runtime(wave)) => wave.push(call),
                _ => waves.push(PendingLoopToolWave::Runtime(vec![call])),
            },
            PendingLoopToolCall::Bridge(call) => match waves.last_mut() {
                Some(PendingLoopToolWave::Bridge(wave)) => wave.push(call),
                _ => waves.push(PendingLoopToolWave::Bridge(vec![call])),
            },
            PendingLoopToolCall::FinalOutput(_) => {
                unreachable!("mixed final-output batches are rejected before wave partitioning")
            }
        }
    }
    waves
}

/// Classifies the durable journal events produced by one model step.
pub(crate) fn classify_step_events(
    events: &[RuntimeJournalEvent],
    resolved_final_output: Option<&ResolvedFinalOutputContract>,
) -> StepOutcome {
    let bridge_call_ids = events
        .iter()
        .filter_map(|event| match &event.payload {
            RuntimeJournalPayload::BridgeToolCallRequested { call } => Some(call.id().clone()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();

    let resolved_call_ids = events
        .iter()
        .filter_map(|event| match &event.payload {
            RuntimeJournalPayload::ToolCallResolved { result } => Some(result.call_id().clone()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let resolved_tool_result_recorded = !resolved_call_ids.is_empty();

    let mut pending = events
        .iter()
        .flat_map(|event| match &event.payload {
            RuntimeJournalPayload::ToolCallPending { call }
                if !resolved_call_ids.contains(call.id()) =>
            {
                vec![call.clone()]
            }
            RuntimeJournalPayload::ToolCallBatchPending { batch } => batch
                .calls()
                .iter()
                .filter(|call| !resolved_call_ids.contains(call.id()))
                .cloned()
                .collect(),
            _ => Vec::new(),
        })
        .collect::<Vec<_>>();

    if let Some(diagnostic) = events.iter().rev().find_map(|event| match &event.payload {
        RuntimeJournalPayload::Failed { diagnostic } => Some(diagnostic.clone()),
        _ => None,
    }) {
        return StepOutcome::Failed(diagnostic);
    }

    if let Some(diagnostic) = events.iter().rev().find_map(|event| match &event.payload {
        RuntimeJournalPayload::Cancelled { diagnostic } => Some(diagnostic.clone()),
        _ => None,
    }) {
        return StepOutcome::Cancelled(diagnostic);
    }

    let completed = events
        .iter()
        .any(|event| matches!(event.payload, RuntimeJournalPayload::StepCompleted));

    if completed {
        if pending.is_empty() {
            if resolved_final_output
                .is_some_and(|resolved| resolved.mode() == ResolvedStructuredOutputMode::Tool)
            {
                return StepOutcome::Blocked(AgentLoopBlockedReason::FinalOutputToolNotCalled);
            }
            return StepOutcome::Completed;
        }

        return StepOutcome::Blocked(AgentLoopBlockedReason::StepCompletedWithPendingToolCall {
            pending_count: pending.len(),
        });
    }

    match pending.len() {
        0 if resolved_tool_result_recorded => StepOutcome::ToolResultRecorded,
        0 => StepOutcome::Blocked(AgentLoopBlockedReason::StepEndedWithoutTerminalEvent),
        1 => {
            let call = pending.pop().expect("one pending call is present");
            StepOutcome::Pending(classify_pending_tool_call(
                call,
                &bridge_call_ids,
                resolved_final_output,
            ))
        }
        _ => StepOutcome::PendingBatch(
            pending
                .into_iter()
                .map(|call| {
                    classify_pending_tool_call(call, &bridge_call_ids, resolved_final_output)
                })
                .collect(),
        ),
    }
}

fn classify_pending_tool_call(
    call: PendingToolCall,
    bridge_call_ids: &BTreeSet<ToolCallId>,
    resolved_final_output: Option<&ResolvedFinalOutputContract>,
) -> PendingLoopToolCall {
    if resolved_final_output.is_some_and(|resolved| {
        resolved.mode() == ResolvedStructuredOutputMode::Tool
            && call.name() == resolved.contract().tool_name()
    }) {
        PendingLoopToolCall::FinalOutput(call)
    } else if bridge_call_ids.contains(call.id()) {
        PendingLoopToolCall::Bridge(call)
    } else {
        PendingLoopToolCall::Runtime(call)
    }
}

pub(crate) fn build_step_context(
    token: CancellationToken,
    generation_config: GenerationConfig,
    resolved_final_output: Option<&ResolvedFinalOutputContract>,
    compaction_user_context: Option<String>,
) -> StepContext {
    let mut step_context = StepContext::new(token)
        .with_generation_config(generation_config)
        .with_compaction_user_context(compaction_user_context);
    if let Some(resolved) = resolved_final_output.cloned() {
        step_context = step_context.with_resolved_final_output(resolved);
    }
    step_context
}

pub(crate) fn final_assistant_output_from_step(events: &[RuntimeJournalEvent]) -> Option<String> {
    for event in events.iter().rev() {
        let RuntimeJournalPayload::AssistantOutputRecorded { text } = &event.payload else {
            continue;
        };
        return Some(text.clone());
    }
    None
}

/// Outcome of validating and recording a structured final-output tool call.
pub(crate) enum FinalOutputStepDecision {
    Recorded {
        final_output: FinalOutput,
        events: Vec<RuntimeJournalEvent>,
    },
    ValidationFailed {
        events: Vec<RuntimeJournalEvent>,
        error_message: String,
    },
}

/// Shared structured final-output validation and recording pipeline.
pub(crate) async fn evaluate_and_record_final_output_call(
    runtime: &Runtime,
    contract: Option<&FinalOutputContract>,
    call: PendingToolCall,
    loop_permit: &ActiveStepPermit,
) -> Result<FinalOutputStepDecision, RuntimeError> {
    if let Some(Err(error)) = contract.map(|contract| contract.validate_call(&call)) {
        let error_message = error.message();
        let events = runtime
            .submit_tool_input_validation_failure_with_active_permit(&call, error, loop_permit)
            .await?;
        return Ok(FinalOutputStepDecision::ValidationFailed {
            events,
            error_message,
        });
    }

    if let Some(contract) = contract
        && let Err(error_message) = validate_final_output(contract, &call)
    {
        let events = runtime
            .submit_structured_output_failure_with_active_permit(
                call.id(),
                &error_message,
                loop_permit,
            )
            .await?;
        return Ok(FinalOutputStepDecision::ValidationFailed {
            events,
            error_message,
        });
    }

    let (final_output, events) = runtime.record_final_output_tool_call(call).await?;
    Ok(FinalOutputStepDecision::Recorded {
        final_output,
        events,
    })
}

fn validate_final_output(
    contract: &FinalOutputContract,
    call: &PendingToolCall,
) -> Result<(), String> {
    let json = serde_json::to_string(call.arguments().as_object())
        .map_err(|source| format!("structured output could not be serialized: {source}"))?;
    contract.validate_output(&json)
}

pub(crate) async fn take_subagent_notification(runtime: &Runtime) -> Option<(StepInput, String)> {
    let statuses = runtime.take_subagent_completion_notifications().await;
    if statuses.is_empty() {
        return None;
    }
    let text = completion_notification_text(&statuses);
    let input = match StepInput::loop_control_text(&text) {
        Ok(input) => input,
        Err(error) => {
            tracing::warn!(%error, "discarding invalid subagent completion notification");
            return None;
        }
    };
    Some((input, text))
}

pub(crate) async fn take_subagent_notification_input(runtime: &Runtime) -> Option<StepInput> {
    take_subagent_notification(runtime)
        .await
        .map(|(input, _)| input)
}

pub(crate) fn next_agent_run_batch_id(sequence: &mut u64) -> Result<ToolCallBatchId, RuntimeError> {
    let batch_id =
        ToolCallBatchId::new(&format!("agent-run-batch-{sequence}")).map_err(RuntimeError::from)?;
    *sequence = (*sequence).saturating_add(1);
    Ok(batch_id)
}

pub(crate) fn agent_loop_cancelled_diagnostic() -> ErrorInfo {
    ErrorInfo::new(
        "agent_loop_cancelled",
        "agent loop cancellation was requested",
    )
    .expect("static agent loop cancellation diagnostic must be valid")
}

pub(crate) fn tool_execution_cancelled_diagnostic(call_id: &ToolCallId) -> ErrorInfo {
    ErrorInfo::new(
        "tool_execution_cancelled",
        &format!("tool call {call_id} execution was cancelled"),
    )
    .expect("static code and runtime-owned tool call id form a valid diagnostic")
}
