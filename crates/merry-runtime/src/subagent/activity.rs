use merry_core::{
    AgentRunState, RuntimeEvent, SubagentActivityPhase, SubagentActivitySnapshot, SubagentId,
    SubagentTaskId,
};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::watch;

const NON_TERMINAL_COALESCE_MS: u64 = 250;
const MAX_SUMMARY_BYTES: usize = 120;

/// Receiver for the latest sorted activity snapshot set.
pub type SubagentActivityReceiver = watch::Receiver<Vec<SubagentActivitySnapshot>>;

/// Runtime-owned latest-value activity projection for UI consumers.
#[derive(Clone)]
pub struct SubagentActivityHub {
    sender: watch::Sender<Vec<SubagentActivitySnapshot>>,
    state: Arc<std::sync::Mutex<ActivityHubState>>,
    publication_lock: Arc<std::sync::Mutex<()>>,
}

struct ActivityHubState {
    snapshots: BTreeMap<SubagentId, SubagentActivitySnapshot>,
    last_published_ms: BTreeMap<SubagentId, u64>,
    #[cfg(test)]
    published_phases: Vec<SubagentActivityPhase>,
}

impl SubagentActivityHub {
    /// Creates an empty latest-value activity hub.
    #[must_use]
    pub fn new() -> Self {
        let (sender, _receiver) = watch::channel(Vec::new());
        Self {
            sender,
            state: Arc::new(std::sync::Mutex::new(ActivityHubState {
                snapshots: BTreeMap::new(),
                last_published_ms: BTreeMap::new(),
                #[cfg(test)]
                published_phases: Vec::new(),
            })),
            publication_lock: Arc::new(std::sync::Mutex::new(())),
        }
    }

    /// Subscribes to the current and future latest snapshot sets.
    #[must_use]
    pub fn subscribe(&self) -> SubagentActivityReceiver {
        self.sender.subscribe()
    }

    pub(crate) fn publish(&self, snapshot: SubagentActivitySnapshot) {
        // Serialize the state snapshot and watch publication without holding the
        // state mutex across Tokio's internal watch write lock.
        let _publication_guard = self
            .publication_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let is_terminal = is_terminal_phase(snapshot.phase);
        let subagent_id = snapshot.subagent_id.clone();
        let updated_at_ms = snapshot.updated_at_ms;
        let (values, should_publish) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let mut force_publish = is_terminal;
            if let Some(previous) = state.snapshots.get(&snapshot.subagent_id) {
                if snapshot.run_epoch < previous.run_epoch {
                    return;
                }
                if snapshot.run_epoch > previous.run_epoch {
                    force_publish = true;
                } else if is_terminal_phase(previous.phase) && !is_terminal {
                    return;
                } else if snapshot.phase != previous.phase
                    && (snapshot.phase == SubagentActivityPhase::Waiting
                        || previous.phase == SubagentActivityPhase::Waiting)
                {
                    force_publish = true;
                }
            }

            let should_publish = force_publish
                || state
                    .last_published_ms
                    .get(&subagent_id)
                    .is_none_or(|last_published_ms| {
                        updated_at_ms >= last_published_ms.saturating_add(NON_TERMINAL_COALESCE_MS)
                    });
            #[cfg(test)]
            state.published_phases.push(snapshot.phase);
            state.snapshots.insert(subagent_id.clone(), snapshot);
            if should_publish {
                state.last_published_ms.insert(subagent_id, updated_at_ms);
            }
            let values = state.snapshots.values().cloned().collect::<Vec<_>>();
            (values, should_publish)
        };

        let _ = self.sender.send_if_modified(|current| {
            *current = values;
            should_publish
        });
    }

    #[cfg(test)]
    pub(crate) fn current(&self) -> Vec<SubagentActivitySnapshot> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshots
            .values()
            .cloned()
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn published_phases(&self) -> Vec<SubagentActivityPhase> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .published_phases
            .clone()
    }
}

impl Default for SubagentActivityHub {
    fn default() -> Self {
        Self::new()
    }
}

fn is_terminal_phase(phase: SubagentActivityPhase) -> bool {
    matches!(
        phase,
        SubagentActivityPhase::Completed
            | SubagentActivityPhase::Failed
            | SubagentActivityPhase::Blocked
            | SubagentActivityPhase::Cancelled
    )
}

#[derive(Debug, Clone)]
pub(crate) struct SubagentActivityReducer {
    subagent_id: SubagentId,
    task_id: SubagentTaskId,
    run_epoch: u64,
    active_tool: bool,
}

impl SubagentActivityReducer {
    pub(crate) fn new(subagent_id: SubagentId, task_id: SubagentTaskId, run_epoch: u64) -> Self {
        Self {
            subagent_id,
            task_id,
            run_epoch,
            active_tool: false,
        }
    }

    pub(crate) fn reduce(
        &mut self,
        event: &RuntimeEvent,
        updated_at_ms: u64,
    ) -> Option<SubagentActivitySnapshot> {
        match self.try_reduce(event, updated_at_ms) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(
                    subagent_id = %self.subagent_id,
                    task_id = %self.task_id,
                    error,
                    "subagent activity event projection skipped"
                );
                None
            }
        }
    }

    pub(crate) fn starting(&mut self, updated_at_ms: u64) -> SubagentActivitySnapshot {
        self.active_tool = false;
        self.snapshot(SubagentActivityPhase::Starting, "starting", updated_at_ms)
    }

    pub(crate) fn terminal(
        &mut self,
        phase: SubagentActivityPhase,
        summary: &str,
        updated_at_ms: u64,
    ) -> SubagentActivitySnapshot {
        self.active_tool = false;
        self.snapshot(phase, summary, updated_at_ms)
    }

    fn try_reduce(
        &mut self,
        event: &RuntimeEvent,
        updated_at_ms: u64,
    ) -> Result<Option<SubagentActivitySnapshot>, &'static str> {
        let (phase, summary) = match event {
            RuntimeEvent::StepStarted { .. } => {
                self.active_tool = false;
                (SubagentActivityPhase::Running, "working".to_owned())
            }
            RuntimeEvent::ToolCallStarted { call, .. } => {
                let summary = neutral_tool_call_summary(call)?;
                self.active_tool = true;
                (SubagentActivityPhase::Running, summary)
            }
            RuntimeEvent::ToolCallBatchStarted { batch, .. } => {
                let calls = batch.calls();
                let summary = match calls {
                    [] => return Ok(None),
                    [single] => neutral_tool_call_summary(single)?,
                    many => format!("batch: {} tools", many.len()),
                };
                self.active_tool = true;
                (SubagentActivityPhase::Running, summary)
            }
            RuntimeEvent::PlanSaved { .. } => {
                (SubagentActivityPhase::Running, "plan saved".to_owned())
            }
            RuntimeEvent::ModelRetryScheduled {
                delay_ms,
                error_kind,
                ..
            } => {
                self.active_tool = false;
                (
                    SubagentActivityPhase::Waiting,
                    format_retry_summary(error_kind, *delay_ms),
                )
            }
            RuntimeEvent::ModelRetryAttemptStarted { attempt, .. } if *attempt > 1 => {
                self.active_tool = false;
                (SubagentActivityPhase::Running, "working".to_owned())
            }
            RuntimeEvent::AgentRunStateChanged { state } => match state {
                AgentRunState::WaitingForInput => {
                    self.active_tool = false;
                    (
                        SubagentActivityPhase::Waiting,
                        "waiting for input".to_owned(),
                    )
                }
                AgentRunState::RunningModel => {
                    self.active_tool = false;
                    (SubagentActivityPhase::Running, "working".to_owned())
                }
                AgentRunState::RunningTool => {
                    if self.active_tool {
                        return Ok(None);
                    }
                    (SubagentActivityPhase::Running, "working".to_owned())
                }
                AgentRunState::Interrupting | AgentRunState::Closed => return Ok(None),
            },
            _ => return Ok(None),
        };

        Ok(Some(self.snapshot(phase, &summary, updated_at_ms)))
    }

    fn snapshot(
        &self,
        phase: SubagentActivityPhase,
        summary: &str,
        updated_at_ms: u64,
    ) -> SubagentActivitySnapshot {
        SubagentActivitySnapshot {
            subagent_id: self.subagent_id.clone(),
            task_id: self.task_id.clone(),
            run_epoch: self.run_epoch,
            phase,
            summary: bounded_summary(summary),
            updated_at_ms,
        }
    }
}

fn format_retry_summary(error_kind: &str, delay_ms: u64) -> String {
    let sanitized = super::manager_helpers::sanitize_control_chars(error_kind);
    let reason = sanitized.trim();
    let delay = format_retry_delay(delay_ms);
    if reason.is_empty() {
        format!("retrying ({delay})")
    } else {
        format!("retrying ({reason}, {delay})")
    }
}

fn format_retry_delay(delay_ms: u64) -> String {
    if delay_ms == 0 {
        return "0s".to_owned();
    }
    if delay_ms < 1_000 {
        return format!("{delay_ms}ms");
    }
    let total_secs = delay_ms.div_ceil(1_000);
    if total_secs < 60 {
        return format!("{total_secs}s");
    }
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if secs == 0 {
        format!("{mins}m")
    } else {
        format!("{mins}m{secs}s")
    }
}

fn neutral_tool_call_summary(call: &merry_core::PendingToolCall) -> Result<String, &'static str> {
    let tool_name = call.name().as_str();
    if tool_name.is_empty() {
        return Err("tool call name was empty");
    }
    let args = call.arguments().as_object();
    let target = ["path", "command", "query", "url"]
        .into_iter()
        .find_map(|key| {
            args.get(key)
                .and_then(serde_json::Value::as_str)
                .map(|raw| raw.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            let server = args.get("server")?.as_str()?.trim();
            let tool = args.get("tool")?.as_str()?.trim();
            (!server.is_empty() && !tool.is_empty()).then(|| format!("{server}/{tool}"))
        });
    Ok(match target {
        Some(target) => format!("tool: {tool_name} {target}"),
        None => format!("tool: {tool_name}"),
    })
}

fn bounded_summary(summary: &str) -> String {
    let sanitized = super::manager_helpers::sanitize_control_chars(summary);
    if sanitized.len() <= MAX_SUMMARY_BYTES {
        return sanitized;
    }
    if let Some(rest) = sanitized.strip_prefix("tool: ")
        && let Some((name, target)) = rest.split_once(' ')
        && !target.contains(' ')
        && (target.contains('/') || target.contains('\\'))
    {
        let prefix = format!("tool: {name} ");
        if let Some(tail) =
            preserve_path_tail(target, MAX_SUMMARY_BYTES.saturating_sub(prefix.len()))
        {
            return format!("{prefix}{tail}");
        }
    }
    super::manager_helpers::truncate_utf8_prefix(&sanitized, MAX_SUMMARY_BYTES).to_owned()
}

fn preserve_path_tail(target: &str, max_bytes: usize) -> Option<String> {
    const ELLIPSIS: &str = "…";
    let tail_budget = max_bytes.checked_sub(ELLIPSIS.len())?;
    if tail_budget == 0 {
        return None;
    }
    let mut start = target.len();
    for (idx, _) in target.char_indices().rev() {
        if target.len() - idx <= tail_budget {
            start = idx;
        } else {
            break;
        }
    }
    let slice = &target[start..];
    let aligned = slice
        .find(['/', '\\'])
        .filter(|&pos| pos + 1 < slice.len())
        .map_or(slice, |pos| &slice[pos..]);
    Some(format!("{ELLIPSIS}{aligned}"))
}

#[cfg(test)]
mod tests;
