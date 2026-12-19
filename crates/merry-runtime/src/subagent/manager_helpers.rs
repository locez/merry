//! Pure helper functions and status projections for [`super::manager::SubagentManager`].

use super::{
    manager::{
        ChildRunState, ManagedSubagent, SUBAGENT_EVENT_CHANNEL_CAPACITY, SubagentManagerState,
    },
    protocol::{SubagentStatusLabel, SubagentStatusView, WaitMode},
    spec::{SubagentError, SubagentTaskSpec},
};
use crate::TaskAnchor;
use merry_core::{SubagentActivityPhase, SubagentId, SubagentTaskId};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(super) struct ReservedChildStart {
    pub(super) agent_id: SubagentId,
    pub(super) task_id: SubagentTaskId,
    pub(super) run_epoch: u64,
    pub(super) task: SubagentTaskSpec,
    pub(super) task_anchor: TaskAnchor,
    pub(super) cancellation_token: CancellationToken,
}

pub(super) fn reserve_queued_starts_locked(
    state: &mut SubagentManagerState,
    max_threads: usize,
) -> Vec<ReservedChildStart> {
    let mut global_available = max_threads.saturating_sub(running_child_count(state));
    if global_available == 0 {
        return Vec::new();
    }

    let queued_ids = state
        .agents
        .values()
        .filter(|agent| {
            agent.status == SubagentStatusLabel::Queued
                && matches!(agent.run_state, super::manager::ChildRunState::PendingStart)
        })
        .map(|agent| agent.agent_id.clone())
        .collect::<Vec<_>>();
    let mut starts = Vec::new();

    for agent_id in queued_ids {
        if global_available == 0 {
            break;
        }
        let Some(agent) = state.agents.get(&agent_id) else {
            continue;
        };
        let batch_id = agent.batch_id;
        let batch_max_concurrency = state
            .batches
            .get(&batch_id)
            .map(|batch| batch.max_concurrency)
            .unwrap_or(0);
        if batch_running_child_count(state, batch_id) >= batch_max_concurrency {
            continue;
        }
        let Some(agent) = state.agents.get_mut(&agent_id) else {
            continue;
        };
        agent.status = SubagentStatusLabel::Running;
        agent.summary = initial_summary(SubagentStatusLabel::Running);
        starts.push(ReservedChildStart {
            agent_id: agent.agent_id.clone(),
            task_id: agent.task_id.clone(),
            run_epoch: agent.run_epoch,
            task: agent.task.clone(),
            task_anchor: agent.task_anchor.clone(),
            cancellation_token: agent.cancellation_token.clone(),
        });
        global_available -= 1;
    }

    starts
}

pub(super) fn running_child_count(state: &SubagentManagerState) -> usize {
    state
        .agents
        .values()
        .filter(|agent| agent.status == SubagentStatusLabel::Running)
        .count()
}

pub(super) fn batch_running_child_count(state: &SubagentManagerState, batch_id: u64) -> usize {
    state
        .agents
        .values()
        .filter(|agent| agent.batch_id == batch_id && agent.status == SubagentStatusLabel::Running)
        .count()
}

pub(super) fn terminal_activity_for_agent(
    agent: &ManagedSubagent,
) -> Option<(SubagentTaskId, u64, SubagentActivityPhase, String)> {
    let phase = match agent.status {
        SubagentStatusLabel::Completed => SubagentActivityPhase::Completed,
        SubagentStatusLabel::Failed => SubagentActivityPhase::Failed,
        SubagentStatusLabel::Blocked => SubagentActivityPhase::Blocked,
        SubagentStatusLabel::Cancelled => SubagentActivityPhase::Cancelled,
        SubagentStatusLabel::Queued | SubagentStatusLabel::Running => return None,
    };
    Some((
        agent.task_id.clone(),
        agent.run_epoch,
        phase,
        agent.summary.clone(),
    ))
}

pub(super) fn wait_mode_satisfied(mode: WaitMode, agents: &[SubagentStatusView]) -> bool {
    match mode {
        WaitMode::Any => agents.iter().any(SubagentStatusView::is_terminal),
        WaitMode::All => agents.iter().all(SubagentStatusView::is_terminal),
    }
}

impl ManagedSubagent {
    pub(super) fn new(
        batch_id: u64,
        agent_id: SubagentId,
        task_id: SubagentTaskId,
        task: SubagentTaskSpec,
        task_anchor: TaskAnchor,
        status: SubagentStatusLabel,
        cancellation_token: CancellationToken,
    ) -> Self {
        let (event_tx, _) = broadcast::channel(SUBAGENT_EVENT_CHANNEL_CAPACITY);
        let started_at = (status == SubagentStatusLabel::Running).then(tokio::time::Instant::now);
        let summary = initial_summary(status.clone());
        Self {
            batch_id,
            agent_id,
            task_id,
            task,
            task_anchor,
            status,
            summary,
            result: None,
            changed_paths: Vec::new(),
            diagnostics: None,
            cancellation_token,
            completion_notification_acknowledged: false,
            agent: None,
            run_state: ChildRunState::PendingStart,
            generation_config: None,
            resolved_model: None,
            context_window_tokens: None,
            inherits_parent_primary_model: true,
            pinned_reasoning_effort: None,
            synced_parent_settings_epoch: 0,
            event_tx,
            pending_queued_messages: VecDeque::new(),
            started_at,
            turns_used: 0,
            tool_calls: 0,
            elapsed_ms: 0,
            usage: None,
            last_output_rate: None,
            raw_output_bytes: 0,
            run_epoch: 1,
        }
    }

    pub(super) fn current_elapsed_ms(&self) -> u64 {
        self.started_at
            .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(self.elapsed_ms)
    }

    pub(super) fn emit_wake_input_accepted(&self, text: String) {
        let _ = self
            .event_tx
            .send(merry_core::RuntimeEvent::QueuedInputAccepted {
                inputs: vec![merry_core::QueuedInputView {
                    id: 0,
                    text,
                    position: 0,
                }],
            });
    }

    pub(super) fn status_view(&self) -> SubagentStatusView {
        let summary = if self.summary.is_empty() {
            fallback_summary(self.status.clone(), &self.task)
        } else {
            self.summary.clone()
        };
        let elapsed_ms = if self.status.is_terminal() {
            self.elapsed_ms
        } else {
            self.current_elapsed_ms()
        };

        let reasoning_effort = self
            .generation_config
            .as_ref()
            .and_then(|cfg| cfg.reasoning_effort().cloned())
            .or_else(|| self.pinned_reasoning_effort.clone())
            .or_else(|| self.task.reasoning_effort().cloned());

        SubagentStatusView {
            agent_id: self.agent_id.clone(),
            task_id: self.task_id.clone(),
            display_name: self.task.display_name().map(str::to_owned),
            role: self.task.role().map(str::to_owned),
            model: self.resolved_model.as_ref().map(|m| m.as_str().to_owned()),
            reasoning_effort,
            context_window_tokens: self.context_window_tokens,
            status: self.status.clone(),
            summary,
            result: self.result.clone(),
            changed_paths: self.changed_paths.clone(),
            diagnostics: self.diagnostics.clone(),
            turns_used: self.turns_used,
            tool_calls: self.tool_calls,
            elapsed_ms,
            usage: self.usage,
            last_output_rate: self.last_output_rate,
            raw_output_bytes: self.raw_output_bytes,
        }
    }
}

pub(super) fn selected_statuses(
    state: &SubagentManagerState,
    agent_ids: &[SubagentId],
) -> Vec<SubagentStatusView> {
    state
        .agents
        .values()
        .filter(|agent| agent_ids.contains(&agent.agent_id))
        .map(ManagedSubagent::status_view)
        .collect()
}

pub(super) fn default_wait_target_ids(state: &SubagentManagerState) -> Vec<SubagentId> {
    state
        .agents
        .values()
        .filter(|agent| !agent.status.is_terminal() || !agent.completion_notification_acknowledged)
        .map(|agent| agent.agent_id.clone())
        .collect()
}

pub(super) fn paths_to_strings(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect()
}

pub(super) fn ensure_scope_within_parent(
    field: &'static str,
    requested: &[PathBuf],
    parent: &[PathBuf],
) -> Result<(), SubagentError> {
    for path in requested {
        if !parent
            .iter()
            .any(|root| root == Path::new(".") || path == root || path.starts_with(root))
        {
            return Err(SubagentError::CapabilityExpansion {
                field,
                value: path.display().to_string(),
            });
        }
    }
    Ok(())
}

pub(super) fn intersect_scope_paths(child: &[PathBuf], parent: &[PathBuf]) -> Vec<PathBuf> {
    let mut result = std::collections::BTreeSet::new();
    for c in child {
        for p in parent {
            if p == Path::new(".") {
                result.insert(c.clone());
            } else if c == Path::new(".") || p.starts_with(c) {
                result.insert(p.clone());
            } else if c == p || c.starts_with(p) {
                result.insert(c.clone());
            }
        }
    }
    result.into_iter().collect()
}

pub(super) fn ensure_working_dir_not_forbidden(
    working_dir: Option<&Path>,
    forbidden_paths: &[PathBuf],
) -> Result<(), SubagentError> {
    let Some(working_dir) = working_dir else {
        return Ok(());
    };
    if forbidden_paths
        .iter()
        .any(|path| path == Path::new(".") || working_dir == path || working_dir.starts_with(path))
    {
        return Err(SubagentError::CapabilityExpansion {
            field: "working_dir",
            value: working_dir.display().to_string(),
        });
    }
    Ok(())
}

pub(super) fn initial_summary(status: SubagentStatusLabel) -> String {
    match status {
        SubagentStatusLabel::Queued => "child queued".to_owned(),
        SubagentStatusLabel::Running => "child running".to_owned(),
        SubagentStatusLabel::Completed => "child completed".to_owned(),
        SubagentStatusLabel::Failed => "child failed".to_owned(),
        SubagentStatusLabel::Blocked => "child blocked".to_owned(),
        SubagentStatusLabel::Cancelled => "child cancelled".to_owned(),
    }
}

pub(super) fn fallback_summary(status: SubagentStatusLabel, task: &SubagentTaskSpec) -> String {
    match task.display_name() {
        Some(display_name) => format!("{}: {display_name}", initial_summary(status)),
        None => initial_summary(status),
    }
}

pub(super) fn apply_built_task_overrides(
    mut task: SubagentTaskSpec,
    built: &super::BuiltChildAgent,
    fallback_max_model_turns: Option<u32>,
    fallback_timeout_secs: Option<u64>,
    fallback_max_total_tokens: Option<u64>,
) -> SubagentTaskSpec {
    let effective_max_turns = built
        .max_model_turns
        .filter(|turns| *turns > 0)
        .or_else(|| task.max_model_turns())
        .or(fallback_max_model_turns);
    task = task.with_max_model_turns_unchecked(effective_max_turns);
    let effective_timeout = built
        .timeout_secs
        .or_else(|| task.timeout_secs())
        .or(fallback_timeout_secs);
    if let Some(timeout) = effective_timeout
        && let Ok(updated) = task.clone().with_timeout_secs(Some(timeout))
    {
        task = updated;
    }
    let effective_max_tokens = built
        .max_total_tokens
        .or_else(|| task.max_total_tokens())
        .or(fallback_max_total_tokens);
    if let Some(max_tokens) = effective_max_tokens {
        task = task.with_max_total_tokens(Some(max_tokens));
    }
    if let Some(role) = built.resolved_role.as_deref()
        && let Ok(updated) = task.clone().with_role(Some(role.to_owned()))
    {
        task = updated;
    }
    task
}

pub(super) fn generation_config_for_child_task_with_parent(
    task: &SubagentTaskSpec,
    parent_generation: &merry_llm::GenerationConfig,
) -> merry_llm::GenerationConfig {
    match task.reasoning_effort() {
        Some(effort) => parent_generation
            .clone()
            .with_reasoning_effort(Some(effort.clone())),
        None => parent_generation.clone(),
    }
}

pub(super) fn error_info(code: &'static str, message: impl ToString) -> merry_core::ErrorInfo {
    merry_core::ErrorInfo::new(code, &sanitize_diagnostic_message(message.to_string()))
        .expect("static diagnostic code and sanitized message are valid")
}

pub(super) fn observed_event_output_bytes(event: &merry_core::RuntimeEvent) -> u64 {
    let bytes = match event {
        merry_core::RuntimeEvent::AssistantMessageDelta { delta, .. }
        | merry_core::RuntimeEvent::ReasoningDelta { delta, .. }
        | merry_core::RuntimeEvent::ToolCallOutputDelta { delta, .. } => delta.len(),
        merry_core::RuntimeEvent::ToolCallFinished { output, .. } => {
            output.as_ref().map_or(0, |value| value.as_str().len())
        }
        merry_core::RuntimeEvent::FinalOutputRecorded { json, .. } => json.len(),
        _ => 0,
    };
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

pub(super) fn sanitize_control_chars(input: &str) -> String {
    input
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

pub(super) fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(crate) fn sanitize_diagnostic_message(message: String) -> String {
    let sanitized = sanitize_control_chars(&message);
    let trimmed = sanitized.trim();
    let source = if trimmed.is_empty() {
        "child runtime failed without diagnostic detail"
    } else {
        trimmed
    };

    source.chars().take(4096).collect()
}
