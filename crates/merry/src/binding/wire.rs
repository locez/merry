//! Provider-neutral JSON wire codecs and configuration builders shared across
//! foreign-language bindings (`merry-py`, `merry-uniffi`).

mod providers;

pub(crate) use providers::build_compaction_policy;
pub use providers::{
    BindingProviderBuildError, GeminiProviderInput, build_anthropic_provider,
    build_chatgpt_plan_provider, build_gemini_provider, build_openai_compatible_provider,
    parse_compaction_config, parse_compaction_policy, parse_interactive_settings_update,
    parse_provider_extra_body_json, parse_provider_headers_json,
};

use crate::{
    AgentInputItem, AgentInputSnapshot, AgentLoopBlockedReason, AgentLoopStatus, CompactionOutcome,
    EphemeralTurnContext, HookDecision, HookInvocation, HookInvocationId, HookPoint,
    HookSubscriptions, RunResult, RuntimeEvent, ToolHookFilter,
    binding::{
        OwnedAgentRunMessage, OwnedToolInvocationBatch, ToolInvocation, ToolInvocationContent,
        ToolInvocationResult, ToolInvocationSubmission,
    },
};
use merry_core::{
    ErrorInfo, SessionUsage, ToolCallArguments, ToolCallBatchId, ToolCallId, ToolInputSchema,
    ToolName,
};
use schemars::Schema;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum NativeRunMessage<'a> {
    Event {
        event: &'a RuntimeEvent,
    },
    ToolInvocations {
        #[serde(flatten)]
        batch: NativeToolInvocationBatch<'a>,
    },
    HookInvocation {
        #[serde(flatten)]
        invocation: &'a HookInvocation,
    },
}

#[derive(Serialize)]
struct NativeToolInvocationBatch<'a> {
    id: &'a ToolCallBatchId,
    invocations: Vec<NativeToolInvocation<'a>>,
}

#[derive(Serialize)]
struct NativeToolInvocation<'a> {
    id: &'a ToolCallId,
    name: &'a ToolName,
    arguments: &'a ToolCallArguments,
}

/// Serializes an [`OwnedAgentRunMessage`] into the tagged JSON envelope used by `merry-py`.
pub fn message_to_json(message: &OwnedAgentRunMessage) -> Result<String, serde_json::Error> {
    let wire = match message {
        OwnedAgentRunMessage::Event(event) => NativeRunMessage::Event {
            event: event.as_ref(),
        },
        OwnedAgentRunMessage::ToolInvocations { batch } => NativeRunMessage::ToolInvocations {
            batch: tool_invocation_batch(batch),
        },
        OwnedAgentRunMessage::HookInvocation { invocation } => NativeRunMessage::HookInvocation {
            invocation: invocation.as_ref(),
        },
    };
    serde_json::to_string(&wire)
}

fn tool_invocation_batch(batch: &OwnedToolInvocationBatch) -> NativeToolInvocationBatch<'_> {
    NativeToolInvocationBatch {
        id: batch.id(),
        invocations: batch.invocations().iter().map(tool_invocation).collect(),
    }
}

fn tool_invocation(invocation: &ToolInvocation) -> NativeToolInvocation<'_> {
    NativeToolInvocation {
        id: invocation.id(),
        name: invocation.name(),
        arguments: invocation.arguments(),
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum NativeRunStatus<'a> {
    Completed,
    Failed {
        diagnostic: &'a ErrorInfo,
    },
    Cancelled {
        diagnostic: &'a ErrorInfo,
    },
    Blocked {
        reason: NativeBlockedReason,
    },
    StoppedByHook {
        hook_point: HookPoint,
        reason: &'a str,
    },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum NativeBlockedReason {
    MaxModelTurnsReached {
        max_model_turns: usize,
    },
    StepCompletedWithPendingToolCall {
        pending_count: usize,
    },
    StepEndedWithoutTerminalEvent,
    FinalOutputToolNotCalled,
    BridgeToolCallRequested {
        call_id: String,
        tool_name: String,
    },
    ActiveTimeout {
        timeout_secs: u64,
        elapsed_wall_secs: u64,
    },
    WaitTimeout {
        wall_timeout_secs: u64,
    },
    TokenBudgetExceeded {
        used_tokens: u64,
        max_total_tokens: u64,
    },
    Interrupted {
        reason: &'static str,
    },
    QuotaExceeded {
        diagnostic: ErrorInfo,
    },
}

#[derive(Serialize)]
struct NativeRunResult<'a> {
    status: NativeRunStatus<'a>,
    events: &'a [RuntimeEvent],
    model_turns_run: usize,
    final_output: Option<&'a str>,
    final_output_json: Option<NativeFinalOutput<'a>>,
    session_usage: Option<&'a SessionUsage>,
}

#[derive(Serialize)]
struct NativeFinalOutput<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<&'a ToolCallId>,
    json: &'a str,
}

/// Serializes a terminal [`RunResult`] into the shared provider-neutral wire JSON format.
pub fn run_result_to_json(result: &RunResult) -> Result<String, serde_json::Error> {
    let final_output_json = result.final_output_json().map(|output| NativeFinalOutput {
        call_id: output.call_id(),
        json: output.json(),
    });
    let wire = NativeRunResult {
        status: status_to_wire(result.status())?,
        events: result.events(),
        model_turns_run: result.model_turns_run(),
        final_output: result.final_output(),
        final_output_json,
        session_usage: result.session_usage(),
    };
    serde_json::to_string(&wire)
}

fn status_to_wire(status: &AgentLoopStatus) -> Result<NativeRunStatus<'_>, serde_json::Error> {
    match status {
        AgentLoopStatus::Completed => Ok(NativeRunStatus::Completed),
        AgentLoopStatus::Failed { diagnostic } => Ok(NativeRunStatus::Failed { diagnostic }),
        AgentLoopStatus::Cancelled { diagnostic } => Ok(NativeRunStatus::Cancelled { diagnostic }),
        AgentLoopStatus::Blocked { reason } => Ok(NativeRunStatus::Blocked {
            reason: blocked_reason_to_wire(reason)?,
        }),
        AgentLoopStatus::StoppedByHook { hook_point, reason } => {
            Ok(NativeRunStatus::StoppedByHook {
                hook_point: *hook_point,
                reason: reason.as_str(),
            })
        }
        _ => Err(unsupported_protocol_variant("agent loop status")),
    }
}

fn blocked_reason_to_wire(
    reason: &AgentLoopBlockedReason,
) -> Result<NativeBlockedReason, serde_json::Error> {
    match reason {
        AgentLoopBlockedReason::MaxModelTurnsReached { max_model_turns } => {
            Ok(NativeBlockedReason::MaxModelTurnsReached {
                max_model_turns: *max_model_turns,
            })
        }
        AgentLoopBlockedReason::StepCompletedWithPendingToolCall { pending_count } => {
            Ok(NativeBlockedReason::StepCompletedWithPendingToolCall {
                pending_count: *pending_count,
            })
        }
        AgentLoopBlockedReason::StepEndedWithoutTerminalEvent => {
            Ok(NativeBlockedReason::StepEndedWithoutTerminalEvent)
        }
        AgentLoopBlockedReason::FinalOutputToolNotCalled => {
            Ok(NativeBlockedReason::FinalOutputToolNotCalled)
        }
        AgentLoopBlockedReason::BridgeToolCallRequested { call_id, tool_name } => {
            Ok(NativeBlockedReason::BridgeToolCallRequested {
                call_id: call_id.to_string(),
                tool_name: tool_name.to_string(),
            })
        }
        AgentLoopBlockedReason::ActiveTimeout {
            timeout_secs,
            elapsed_wall_secs,
        } => Ok(NativeBlockedReason::ActiveTimeout {
            timeout_secs: *timeout_secs,
            elapsed_wall_secs: *elapsed_wall_secs,
        }),
        AgentLoopBlockedReason::WaitTimeout { wall_timeout_secs } => {
            Ok(NativeBlockedReason::WaitTimeout {
                wall_timeout_secs: *wall_timeout_secs,
            })
        }
        AgentLoopBlockedReason::TokenBudgetExceeded {
            used_tokens,
            max_total_tokens,
        } => Ok(NativeBlockedReason::TokenBudgetExceeded {
            used_tokens: *used_tokens,
            max_total_tokens: *max_total_tokens,
        }),
        AgentLoopBlockedReason::Interrupted { reason } => Ok(NativeBlockedReason::Interrupted {
            reason: reason.as_str(),
        }),
        AgentLoopBlockedReason::QuotaExceeded { diagnostic } => {
            Ok(NativeBlockedReason::QuotaExceeded {
                diagnostic: diagnostic.clone(),
            })
        }
        _ => Err(unsupported_protocol_variant("agent loop blocked reason")),
    }
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum NativeToolResult {
    Succeeded {
        call_id: String,
        content: NativeToolContent,
    },
    Failed {
        call_id: String,
        content: NativeToolContent,
        diagnostic: ErrorInfo,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum NativeToolContent {
    Text { text: String },
    Json { json: String },
}

/// Parses a JSON array of tool invocation results submitted across FFI.
pub fn parse_tool_results(payload: &str) -> Result<Vec<ToolInvocationResult>, String> {
    let values = serde_json::from_str::<Vec<NativeToolResult>>(payload)
        .map_err(|error| format!("tool result payload is invalid: {error}"))?;
    values
        .into_iter()
        .map(tool_result)
        .collect::<Result<Vec<_>, _>>()
}

fn tool_result(value: NativeToolResult) -> Result<ToolInvocationResult, String> {
    match value {
        NativeToolResult::Succeeded { call_id, content } => Ok(ToolInvocationResult::succeeded(
            parse_call_id(&call_id)?,
            parse_content(content)?,
        )),
        NativeToolResult::Failed {
            call_id,
            content,
            diagnostic,
        } => Ok(ToolInvocationResult::failed(
            parse_call_id(&call_id)?,
            parse_content(content)?,
            diagnostic,
        )),
    }
}

fn parse_call_id(value: &str) -> Result<ToolCallId, String> {
    ToolCallId::new(value).map_err(|error| format!("tool call id is invalid: {error}"))
}

fn parse_content(content: NativeToolContent) -> Result<ToolInvocationContent, String> {
    match content {
        NativeToolContent::Text { text } => Ok(ToolInvocationContent::text(text)),
        NativeToolContent::Json { json } => {
            ToolInvocationContent::json(json).map_err(|error| error.to_string())
        }
    }
}

/// Validates and parses a [`ToolCallBatchId`] from FFI input.
pub fn parse_batch_id(value: &str) -> Result<ToolCallBatchId, String> {
    ToolCallBatchId::new(value)
        .map_err(|error| format!("tool invocation batch id is invalid: {error}"))
}

/// Validates and parses a JSON Schema string into a [`ToolInputSchema`].
pub fn parse_input_schema(value: &str) -> Result<ToolInputSchema, String> {
    let schema = serde_json::from_str::<Schema>(value)
        .map_err(|error| format!("tool input schema is invalid JSON: {error}"))?;
    ToolInputSchema::new(schema).map_err(|error| format!("tool input schema is invalid: {error}"))
}

/// Parses and validates a JSON [`EphemeralTurnContext`] payload from FFI input.
pub fn parse_ephemeral_turn_context(payload: &str) -> Result<EphemeralTurnContext, String> {
    serde_json::from_str::<EphemeralTurnContext>(payload)
        .map_err(|error| format!("ephemeral context payload is invalid: {error}"))
}

/// Parses and validates a JSON [`crate::StructuredOutputConfig`] payload from FFI input.
pub fn parse_structured_output_config(
    payload: &str,
) -> Result<crate::StructuredOutputConfig, String> {
    serde_json::from_str::<crate::StructuredOutputConfig>(payload)
        .map_err(|error| format!("structured output options payload is invalid: {error}"))
}

#[derive(Serialize)]
struct NativeSubmission<'a> {
    status: &'a str,
}

/// Serializes a [`ToolInvocationSubmission`] into JSON.
pub fn submission_to_json(
    submission: ToolInvocationSubmission,
) -> Result<String, serde_json::Error> {
    let status = match submission {
        ToolInvocationSubmission::Accepted => "accepted",
        ToolInvocationSubmission::RejectedAndRecorded => "rejected_and_recorded",
    };
    serde_json::to_string(&NativeSubmission { status })
}

#[derive(Serialize)]
struct NativeInteractiveInputItem<'a> {
    id: u64,
    text: &'a str,
}

#[derive(Serialize)]
struct NativeQueuedInput<'a> {
    id: u64,
    text: &'a str,
    position: usize,
}

#[derive(Serialize)]
struct NativeInteractiveSnapshot<'a> {
    items: Vec<NativeQueuedInput<'a>>,
    paused: bool,
}

/// Serializes an [`AgentInputItem`] into JSON.
pub fn interactive_input_item_to_json(item: &AgentInputItem) -> Result<String, serde_json::Error> {
    serde_json::to_string(&NativeInteractiveInputItem {
        id: item.id().as_u64(),
        text: item.text(),
    })
}

/// Serializes an [`AgentInputSnapshot`] into JSON.
pub fn interactive_input_snapshot_to_json(
    snapshot: &AgentInputSnapshot,
) -> Result<String, serde_json::Error> {
    let items = snapshot
        .items
        .iter()
        .enumerate()
        .map(|(position, item)| NativeQueuedInput {
            id: item.id().as_u64(),
            text: item.text(),
            position,
        })
        .collect();
    serde_json::to_string(&NativeInteractiveSnapshot {
        items,
        paused: snapshot.paused,
    })
}

#[derive(Serialize)]
struct NativeCompactionOutcome<'a> {
    checkpoint_id: &'a str,
    covered_model_turn_count: usize,
    covered_history_item_count: usize,
    retained_history_item_count: usize,
}

/// Serializes a [`CompactionOutcome`] into JSON.
pub fn compaction_outcome_to_json(
    outcome: &CompactionOutcome,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&NativeCompactionOutcome {
        checkpoint_id: outcome.checkpoint_id().as_str(),
        covered_model_turn_count: outcome.covered_model_turn_count(),
        covered_history_item_count: outcome.covered_history_item_count(),
        retained_history_item_count: outcome.retained_history_item_count(),
    })
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum NativeToolHookFilter {
    None,
    All,
    Only { tools: Vec<String> },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeHookSubscriptions {
    #[serde(default)]
    before_model_step: bool,
    #[serde(default)]
    after_model_step: bool,
    before_tool_call: NativeToolHookFilter,
    after_tool_call: NativeToolHookFilter,
}

fn parse_tool_hook_filter(filter: NativeToolHookFilter) -> Result<ToolHookFilter, String> {
    match filter {
        NativeToolHookFilter::None => Ok(ToolHookFilter::None),
        NativeToolHookFilter::All => Ok(ToolHookFilter::All),
        NativeToolHookFilter::Only { tools } => {
            crate::binding::config::build_tool_hook_filter_only(&tools)
        }
    }
}

/// Parses a JSON [`HookSubscriptions`] payload.
pub fn parse_hook_subscriptions(payload: &str) -> Result<HookSubscriptions, String> {
    let wire = serde_json::from_str::<NativeHookSubscriptions>(payload)
        .map_err(|error| format!("hook subscriptions payload is invalid: {error}"))?;
    Ok(HookSubscriptions::none()
        .with_before_model_step(wire.before_model_step)
        .with_after_model_step(wire.after_model_step)
        .with_before_tool_call(parse_tool_hook_filter(wire.before_tool_call)?)
        .with_after_tool_call(parse_tool_hook_filter(wire.after_tool_call)?))
}

/// Parses a [`HookInvocationId`] from FFI input.
pub fn parse_hook_invocation_id(value: &str) -> Result<HookInvocationId, String> {
    HookInvocationId::new(value).map_err(|error| error.to_string())
}

/// Serializes one [`crate::media::MediaSummary`] into JSON.
pub fn media_summary_to_json(
    summary: &crate::media::MediaSummary,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(summary)
}

/// Serializes a slice of [`crate::media::MediaSummary`] records into JSON.
pub fn media_summaries_to_json(
    summaries: &[crate::media::MediaSummary],
) -> Result<String, serde_json::Error> {
    serde_json::to_string(summaries)
}

/// Parses and validates a JSON [`HookDecision`] payload.
pub fn parse_hook_decision(payload: &str) -> Result<HookDecision, String> {
    let decision = serde_json::from_str::<HookDecision>(payload)
        .map_err(|error| format!("hook decision payload is invalid: {error}"))?;
    decision.validate().map_err(|error| error.to_string())?;
    Ok(decision)
}

fn unsupported_protocol_variant(kind: &str) -> serde_json::Error {
    serde_json::Error::io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("unsupported provider-neutral {kind} variant"),
    ))
}

#[cfg(test)]
mod tests;
