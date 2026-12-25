//! Projects child-loop results and exact tool evidence into manager-owned records.

use crate::{
    AgentLoopBlockedReason, AgentLoopStatus, AgentTurnResult, Runtime,
    subagent::{
        APPLY_PATCH_TOOL_NAME, SubagentCommandSummary, SubagentResultView, SubagentStatusLabel,
        child::error_info, manager::ManagedSubagent, receipt, spec::validate_scope_path,
    },
};
use merry_core::{
    RuntimeJournalEvent, RuntimeJournalPayload, ToolCallArguments, ToolCallResultStatus, ToolName,
    ToolOutput,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

#[derive(Debug, Default)]
pub(in crate::subagent) struct ChildLoopProjection {
    pub(super) result: Option<SubagentResultView>,
    pub(super) changed_paths: Vec<String>,
    pub(super) commands_run: Vec<SubagentCommandSummary>,
    pub(super) failed_tool_calls: u32,
    pub(super) tool_calls: u32,
    pub(super) turns_used: u32,
}

impl ChildLoopProjection {
    pub(super) async fn from_result(runtime: &Runtime, result: &AgentTurnResult) -> Self {
        let explicit_result = match result.status() {
            AgentLoopStatus::Completed | AgentLoopStatus::StoppedByHook { .. } => {
                let structured_output = result.final_output_json().and_then(|output| {
                    serde_json::from_str::<serde_json::Value>(output.json()).ok()
                });
                SubagentResultView::from_parts(result.final_output(), structured_output)
            }
            AgentLoopStatus::Failed { .. }
            | AgentLoopStatus::Cancelled { .. }
            | AgentLoopStatus::Blocked { .. } => None,
        };
        let evidence = collect_child_tool_evidence(runtime, result.events()).await;

        Self {
            result: explicit_result,
            changed_paths: evidence.changed_paths,
            commands_run: evidence.commands_run,
            failed_tool_calls: evidence.failed_tool_calls,
            tool_calls: evidence.tool_calls,
            turns_used: u32::try_from(result.model_turns_run()).unwrap_or(u32::MAX),
        }
    }
}

pub(super) fn merge_projection_stats(
    agent: &mut ManagedSubagent,
    projection: &ChildLoopProjection,
    fallback_turns: u32,
) {
    if !projection.changed_paths.is_empty() {
        let mut merged: BTreeSet<String> = agent.changed_paths.iter().cloned().collect();
        merged.extend(projection.changed_paths.iter().cloned());
        agent.changed_paths = merged.into_iter().collect();
    }
    if !projection.commands_run.is_empty() {
        agent
            .commands_run
            .extend(projection.commands_run.iter().cloned());
        receipt::finalize_commands_run(&mut agent.commands_run);
    }
    agent.failed_tool_calls = agent
        .failed_tool_calls
        .saturating_add(projection.failed_tool_calls);
    let turns_delta = if projection.turns_used > 0 {
        projection.turns_used
    } else {
        fallback_turns
    };
    agent.turns_used = agent.turns_used.saturating_add(turns_delta);
    agent.tool_calls = agent.tool_calls.saturating_add(projection.tool_calls);
}

pub(in crate::subagent) fn apply_loop_result(
    agent: &mut ManagedSubagent,
    result: &AgentTurnResult,
    projection: &ChildLoopProjection,
) {
    agent.result = projection.result.clone();
    merge_projection_stats(
        agent,
        projection,
        u32::try_from(result.model_turns_run()).unwrap_or(u32::MAX),
    );
    if let Some(session_usage) = result.session_usage() {
        agent.usage = Some(session_usage.total);
    }
    if agent.raw_output_bytes == 0 {
        let output_len = result
            .final_output()
            .filter(|text| !text.is_empty())
            .map(str::len)
            .or_else(|| result.final_output_json().map(|output| output.json().len()));
        if let Some(len) = output_len {
            agent.raw_output_bytes = u64::try_from(len).unwrap_or(u64::MAX);
        }
    }

    match result.status() {
        AgentLoopStatus::Completed => {
            agent.status = SubagentStatusLabel::Completed;
            agent.summary = "child completed".to_owned();
        }
        AgentLoopStatus::StoppedByHook { hook_point, reason } => {
            agent.status = SubagentStatusLabel::Completed;
            agent.summary = format!("child stopped by {hook_point} hook: {reason}");
        }
        AgentLoopStatus::Failed { diagnostic } => {
            agent.status = SubagentStatusLabel::Failed;
            agent.summary = format!("child failed: {}", diagnostic.message());
            agent.diagnostics = Some(diagnostic.clone());
        }
        AgentLoopStatus::Cancelled { diagnostic } => {
            agent.status = SubagentStatusLabel::Cancelled;
            agent.summary = format!("child cancelled: {}", diagnostic.message());
            agent.diagnostics = Some(diagnostic.clone());
        }
        AgentLoopStatus::Blocked { reason } => {
            agent.status = SubagentStatusLabel::Blocked;
            match reason {
                AgentLoopBlockedReason::MaxModelTurnsReached { max_model_turns } => {
                    agent.summary = format!(
                        "child blocked after {max_model_turns} model turns; resume with send_subagent_message(agent_id=\"{}\", message=...)",
                        agent.agent_id.as_str()
                    );
                    agent.diagnostics = Some(error_info(
                        "subagent_max_model_turns_reached",
                        format!(
                            "child used all {max_model_turns} model turns. This is recoverable: call send_subagent_message(agent_id=\"{}\", message=...) to wake this same subagent with its retained transcript and context.",
                            agent.agent_id.as_str()
                        ),
                    ));
                }
                AgentLoopBlockedReason::ActiveTimeout {
                    timeout_secs,
                    elapsed_wall_secs,
                } => {
                    agent.summary = format!(
                        "child hit active timeout after {timeout_secs}s active ({elapsed_wall_secs}s wall); resume with send_subagent_message(agent_id=\"{}\", message=...)",
                        agent.agent_id.as_str()
                    );
                    agent.diagnostics = Some(error_info(
                        "subagent_active_timeout",
                        format!(
                            "child exceeded active execution timeout of {timeout_secs}s ({elapsed_wall_secs}s wall). Call send_subagent_message(agent_id=\"{}\", message=...) to continue with its retained transcript.",
                            agent.agent_id.as_str()
                        ),
                    ));
                }
                AgentLoopBlockedReason::WaitTimeout { wall_timeout_secs } => {
                    agent.summary = format!(
                        "child hit wall-clock timeout after {wall_timeout_secs}s; resume with send_subagent_message(agent_id=\"{}\", message=...)",
                        agent.agent_id.as_str()
                    );
                    agent.diagnostics = Some(error_info(
                        "subagent_wait_timeout",
                        format!(
                            "child exceeded hard wall-clock timeout of {wall_timeout_secs}s. Call send_subagent_message(agent_id=\"{}\", message=...) to continue with its retained transcript.",
                            agent.agent_id.as_str()
                        ),
                    ));
                }
                AgentLoopBlockedReason::TokenBudgetExceeded {
                    used_tokens,
                    max_total_tokens,
                } => {
                    agent.summary = format!(
                        "child exceeded max_total_tokens budget ({used_tokens}/{max_total_tokens}); inspect partial progress before continuing"
                    );
                    agent.diagnostics = Some(error_info(
                        "subagent_token_budget_exceeded",
                        format!(
                            "child exceeded configured max_total_tokens budget ({used_tokens}/{max_total_tokens}). Inspect partial progress or call send_subagent_message(agent_id=\"{}\", message=...) with a narrower focus.",
                            agent.agent_id.as_str()
                        ),
                    ));
                }
                AgentLoopBlockedReason::Interrupted { reason } => {
                    agent.summary = format!(
                        "child interrupted ({reason}); resume with send_subagent_message(agent_id=\"{}\", message=...)",
                        agent.agent_id.as_str()
                    );
                    agent.diagnostics = Some(error_info(
                        "subagent_interrupted",
                        format!(
                            "child was interrupted ({reason}) with its transcript intact. Call send_subagent_message(agent_id=\"{}\", message=...) to resume.",
                            agent.agent_id.as_str()
                        ),
                    ));
                }
                AgentLoopBlockedReason::FinalOutputToolNotCalled => {
                    agent.summary = format!(
                        "child finished without calling `{}` for required structured output; resume with send_subagent_message(agent_id=\"{}\", message=...)",
                        crate::FINAL_OUTPUT_TOOL_NAME,
                        agent.agent_id.as_str()
                    );
                    agent.diagnostics = Some(error_info(
                        "subagent_final_output_missing",
                        format!(
                            "child did not submit the required structured final output via `{}`. This is recoverable: call send_subagent_message(agent_id=\"{}\", message=...) to ask this subagent to submit its structured output.",
                            crate::FINAL_OUTPUT_TOOL_NAME,
                            agent.agent_id.as_str()
                        ),
                    ));
                }
                AgentLoopBlockedReason::QuotaExceeded { diagnostic } => {
                    agent.summary = format!(
                        "child hit model quota limit ({}); resume with send_subagent_message(agent_id=\"{}\", message=...)",
                        diagnostic.message(),
                        agent.agent_id.as_str()
                    );
                    agent.diagnostics = Some(diagnostic.clone());
                }
                _ => {
                    agent.summary = format!("child blocked: {reason:?}");
                    agent.diagnostics = Some(error_info("subagent_blocked", format!("{reason:?}")));
                }
            }
        }
    }
}

struct ChildToolEvidence {
    changed_paths: Vec<String>,
    commands_run: Vec<SubagentCommandSummary>,
    failed_tool_calls: u32,
    tool_calls: u32,
}

async fn collect_child_tool_evidence(
    runtime: &Runtime,
    events: &[RuntimeJournalEvent],
) -> ChildToolEvidence {
    let mut pending_calls: BTreeMap<_, (ToolName, ToolCallArguments)> = BTreeMap::new();
    let mut paths = BTreeSet::new();
    let mut commands_run = Vec::new();
    let mut tool_calls: usize = 0;
    let mut failed_tool_calls: usize = 0;

    for event in events {
        match &event.payload {
            RuntimeJournalPayload::ToolCallPending { call } => {
                pending_calls.insert(
                    call.id().clone(),
                    (call.name().clone(), call.arguments().clone()),
                );
            }
            RuntimeJournalPayload::ToolCallBatchPending { batch } => {
                for call in batch.calls() {
                    pending_calls.insert(
                        call.id().clone(),
                        (call.name().clone(), call.arguments().clone()),
                    );
                }
            }
            RuntimeJournalPayload::ToolCallResolved { result } => {
                tool_calls = tool_calls.saturating_add(1);
                if result.status() == ToolCallResultStatus::Failed {
                    failed_tool_calls = failed_tool_calls.saturating_add(1);
                }
                let Ok(Some(content)) = runtime.read_tool_output(result.call_id()).await else {
                    continue;
                };
                let pending_info = pending_calls.get(result.call_id());
                if result.status() == ToolCallResultStatus::Succeeded
                    && pending_info
                        .is_some_and(|(tool_name, _)| tool_name.as_str() == APPLY_PATCH_TOOL_NAME)
                {
                    collect_apply_patch_changed_paths(&content, &mut paths);
                }
                if let Some(cmd) = receipt::command_summary_from_tool_output(
                    &content,
                    pending_info.map(|(_, args)| args),
                ) {
                    commands_run.push(cmd);
                }
            }
            _ => {}
        }
    }

    receipt::finalize_commands_run(&mut commands_run);
    ChildToolEvidence {
        changed_paths: paths.into_iter().collect(),
        commands_run,
        failed_tool_calls: u32::try_from(failed_tool_calls).unwrap_or(u32::MAX),
        tool_calls: u32::try_from(tool_calls).unwrap_or(u32::MAX),
    }
}

pub(super) fn collect_apply_patch_changed_paths(
    content: &ToolOutput,
    paths: &mut BTreeSet<String>,
) {
    let text = content.as_str();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    if value.get("ok").and_then(serde_json::Value::as_bool) != Some(true)
        || value.get("tool").and_then(serde_json::Value::as_str) != Some(APPLY_PATCH_TOOL_NAME)
    {
        return;
    }

    let Some(changes) = value.get("changes").and_then(serde_json::Value::as_array) else {
        return;
    };
    for change in changes {
        let Some(path) = change.get("path").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if validate_scope_path(PathBuf::from(path)).is_ok() {
            paths.insert(path.to_owned());
        }
    }
}
