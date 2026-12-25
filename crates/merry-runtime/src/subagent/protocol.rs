mod tolerant;

use merry_core::{ErrorInfo, ModelOutputRate, ModelUsage, SubagentId, SubagentTaskId};
use merry_llm::ReasoningEffort;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use super::receipt::{SubagentCommandSummary, bounded_commands_run, diagnostic_model};
use super::spec::MAX_TASK_BYTES;
use std::path::PathBuf;
use tolerant::{
    deserialize_optional_agent_ids_field, deserialize_optional_path_tolerant,
    deserialize_optional_string_tolerant, merge_agent_ids, merge_optional_agent_ids,
};

/// Session persistence policy for a child subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubagentPersistencePolicy {
    /// Inherit parent session persistence (nested under `<parent_id>/subagents/<agent_id>` when the parent persists to disk).
    #[default]
    InheritParent,
    /// Omit the child's on-disk journal directory so it stays purely in-memory
    /// and cannot be cold-woken after a parent session restart (the parent
    /// session still records a compact registry entry).
    Ephemeral,
}

/// Optional wait behavior for `spawn_subagents`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpawnWaitMode {
    /// Return immediately after spawning (default asynchronous behavior).
    #[default]
    None,
    /// Wait up to the foreground budget until all spawned children reach terminal state.
    All,
    /// Wait up to the foreground budget until any spawned child reaches terminal state.
    Any,
}

/// Provider-visible input for `spawn_subagents`.
///
/// Accepts either `{ "tasks": [ ... ] }` or a single-task shorthand object
/// `{ "task": "...", ... }` during deserialization while exposing the canonical
/// `tasks` schema to providers.
#[merry_tools_macros::tool(
    crate = "crate",
    name = "spawn_subagents",
    description = "Spawn bounded child agents for parallel delegated tasks."
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct SpawnSubagentsInput {
    #[schemars(
        description = "Child tasks to spawn. Each task is validated against the current child runtime limits."
    )]
    pub tasks: Vec<SpawnSubagentTaskInput>,
    #[schemars(
        description = "Optional wait mode after spawning: `none` (default, return immediately), `all` (wait for every spawned child), or `any` (wait for the first terminal child). If the foreground budget expires or the turn is interrupted, running children stay alive in the background."
    )]
    #[serde(default)]
    pub wait: Option<SpawnWaitMode>,
}

impl<'de> Deserialize<'de> for SpawnSubagentsInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct BatchWire {
            tasks: Vec<SpawnSubagentTaskInput>,
            #[serde(default)]
            wait: Option<SpawnWaitMode>,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SingleWire {
            #[serde(flatten)]
            task: SpawnSubagentTaskInput,
            #[serde(default)]
            wait: Option<SpawnWaitMode>,
        }

        let value = serde_json::Value::deserialize(deserializer)?;
        if value.get("tasks").is_none() && value.get("task").is_some() {
            let single: SingleWire =
                serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            Ok(Self {
                tasks: vec![single.task],
                wait: single.wait,
            })
        } else {
            let batch: BatchWire =
                serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            Ok(Self {
                tasks: batch.tasks,
                wait: batch.wait,
            })
        }
    }
}

/// Provider-visible task item for `spawn_subagents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnSubagentTaskInput {
    #[schemars(
        description = "Non-blank delegated task brief. Include the goal, already ruled-out paths, exact target files/symbols, and desired report format.",
        length(min = 1, max = MAX_TASK_BYTES)
    )]
    pub task: String,
    #[schemars(description = "Optional short label for this child task.")]
    #[serde(default, deserialize_with = "deserialize_optional_string_tolerant")]
    pub name: Option<String>,
    #[schemars(
        description = "Optional specialist role for this child (for example `explore` for read-only codebase research, `coder` for implementation and local checks, or `review` for independent skeptical verification). Omit to use the default coding role."
    )]
    #[serde(default, deserialize_with = "deserialize_optional_string_tolerant")]
    pub role: Option<String>,
    #[schemars(
        description = "Optional existing workspace-relative subdirectory (for example `crates/merry-runtime`) used as the child's default working directory for `run_process` and relative file paths without narrowing the OS sandbox root. For writable roles, patch edits are anchored inside this subdirectory; read-only roles remain read-only."
    )]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_path_tolerant"
    )]
    pub working_dir: Option<PathBuf>,
    #[schemars(
        description = "Optional child model reasoning-effort override supported by the configured provider. Use lower effort for mechanical bounded lookups/grep-and-report, higher effort for hard root-cause diagnosis, tricky invariants, or high-stakes blind review; omit by default."
    )]
    #[serde(default, deserialize_with = "deserialize_optional_string_tolerant")]
    pub reasoning_effort: Option<String>,
}

/// Notice returned when a foreground wait hands active children off to background execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackgroundHandoffNotice {
    /// Child agent ids still running or queued in the background.
    pub handed_off_agent_ids: Vec<SubagentId>,
    /// Why the foreground wait ended (`foreground_budget_elapsed` or `parent_turn_interrupted`).
    pub reason: String,
    /// Explicit coordinator-facing note preventing duplicate spawns.
    pub message: String,
}

/// Full runtime output returned by [`super::SubagentManager::spawn`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnSubagentsOutput {
    /// Accepted child tasks.
    pub spawned: Vec<SpawnedSubagentView>,
    /// Rejected child tasks with compact reasons.
    pub rejected: Vec<RejectedSubagentView>,
    /// Optional wait result when `wait` was set to `all` or `any`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_result: Option<WaitSubagentsOutput>,
    /// Optional notice when foreground wait ended while children remain active in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_handoff: Option<BackgroundHandoffNotice>,
}

impl SpawnSubagentsOutput {
    pub(super) fn immediate(
        spawned: Vec<SpawnedSubagentView>,
        rejected: Vec<RejectedSubagentView>,
    ) -> Self {
        Self {
            spawned,
            rejected,
            wait_result: None,
            background_handoff: None,
        }
    }

    pub(super) fn reject_all(count: usize, reason: &str) -> Self {
        Self::immediate(
            Vec::new(),
            (0..count)
                .map(|task_index| RejectedSubagentView {
                    task_index,
                    reason: reason.to_owned(),
                })
                .collect(),
        )
    }
}

/// Full runtime view of an accepted child task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnedSubagentView {
    /// Runtime-owned child agent id.
    pub agent_id: SubagentId,
    /// Runtime-owned child task id.
    pub task_id: SubagentTaskId,
    /// Optional compact display name.
    pub display_name: Option<String>,
    /// Optional role name requested for this child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Compact status label.
    pub status: SpawnedSubagentStatusLabel,
    /// Compact task anchor assigned to the child runtime.
    pub task_anchor: String,
}

/// Slim provider-visible output serialized by the `spawn_subagents` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnSubagentsToolOutput {
    /// Accepted child tasks.
    pub spawned: Vec<SpawnedSubagentToolView>,
    /// Rejected child tasks with compact reasons.
    pub rejected: Vec<RejectedSubagentView>,
    /// Optional slim wait result when `wait` was set to `all` or `any`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_result: Option<WaitSubagentsToolOutput>,
    /// Optional notice when foreground wait ended while children remain active in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_handoff: Option<BackgroundHandoffNotice>,
}

impl From<SpawnSubagentsOutput> for SpawnSubagentsToolOutput {
    fn from(output: SpawnSubagentsOutput) -> Self {
        Self {
            spawned: output
                .spawned
                .into_iter()
                .map(SpawnedSubagentToolView::from)
                .collect(),
            rejected: output.rejected,
            wait_result: output.wait_result.map(WaitSubagentsToolOutput::from),
            background_handoff: output.background_handoff,
        }
    }
}

/// Slim provider-visible view of an accepted child task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnedSubagentToolView {
    /// Runtime-owned child agent id.
    pub agent_id: SubagentId,
    /// Optional short label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional role name requested for this child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Compact status label.
    pub status: SpawnedSubagentStatusLabel,
}

impl From<SpawnedSubagentView> for SpawnedSubagentToolView {
    fn from(view: SpawnedSubagentView) -> Self {
        Self {
            agent_id: view.agent_id,
            name: view.display_name,
            role: view.role,
            status: view.status,
        }
    }
}

/// Provider-visible status labels possible immediately after spawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpawnedSubagentStatusLabel {
    /// Child task is accepted but has not begun running.
    Queued,
    /// Child task is currently running.
    Running,
}

/// Compact provider-visible view of a rejected child task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RejectedSubagentView {
    /// Index into the requested task batch.
    pub task_index: usize,
    /// Stable human-readable rejection reason.
    pub reason: String,
}

/// Delivery policy for `send_subagent_message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubagentMessageDelivery {
    /// Inject at the next safe checkpoint (default; does not break active tool atomicity).
    #[default]
    Steer,
    /// Queue to run only after the active turn completes cleanly.
    Queue,
    /// Atomically interrupt the active step/tool wave and redirect immediately in the same run.
    Interrupt,
}

/// Provider-visible input for `send_subagent_message`.
#[merry_tools_macros::tool(
    crate = "crate",
    name = "send_subagent_message",
    description = "Send a follow-up instruction to a running child agent or wake a finished/blocked child with its prior context intact."
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendSubagentMessageInput {
    #[schemars(description = "Target child agent id (for example `agent-1`).")]
    pub agent_id: SubagentId,
    #[schemars(
        description = "Non-blank follow-up instruction, new facts, or correction for the child agent.",
        length(min = 1, max = MAX_TASK_BYTES)
    )]
    pub message: String,
    #[schemars(
        description = "Optional delivery mode when the child is active: `steer` (default, inject at next safe step boundary), `queue` (run only after the active turn completes), or `interrupt` (atomically interrupt the active step/tool and redirect immediately in place). Ignored when waking a terminal child."
    )]
    #[serde(default)]
    pub delivery: Option<SubagentMessageDelivery>,
    #[schemars(
        description = "When true, wait up to the configured foreground budget for the child to settle after delivering or waking."
    )]
    #[serde(default)]
    pub wait: Option<bool>,
}

/// Strongly typed, non-ambiguous delivery outcome for `send_subagent_message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SendSubagentMessageOutcome {
    /// Message accepted for an active (`running` or `queued`) child.
    Accepted,
    /// Terminal (`completed`, `blocked`, `cancelled`, or `failed`) child woken with same `agent_id`.
    Woken,
    /// Unknown `agent_id` or child runtime cannot be woken.
    NotFoundOrNotOwned,
    /// Child follow-up queue is full.
    Saturated,
    /// Parent session is shutting down and no longer accepts messages.
    SessionClosing,
}

/// Full runtime output returned by [`super::SubagentManager::send_message_with_options`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendSubagentMessageOutput {
    /// Target child agent id.
    pub agent_id: SubagentId,
    /// Non-ambiguous typed delivery outcome.
    pub outcome: SendSubagentMessageOutcome,
    /// Current child status label, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SubagentStatusLabel>,
    /// Optional wait result when `wait` was true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_result: Option<WaitSubagentsOutput>,
    /// Concise human/coordinator-readable explanation.
    pub message: String,
}

/// Slim provider-visible output serialized by the `send_subagent_message` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendSubagentMessageToolOutput {
    /// Target child agent id.
    pub agent_id: SubagentId,
    /// Non-ambiguous typed delivery outcome.
    pub outcome: SendSubagentMessageOutcome,
    /// Current child status label, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SubagentStatusLabel>,
    /// Optional slim wait result when `wait` was true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_result: Option<WaitSubagentsToolOutput>,
    /// Concise human/coordinator-readable explanation.
    pub message: String,
}

impl From<SendSubagentMessageOutput> for SendSubagentMessageToolOutput {
    fn from(output: SendSubagentMessageOutput) -> Self {
        Self {
            agent_id: output.agent_id,
            outcome: output.outcome,
            status: output.status,
            wait_result: output.wait_result.map(WaitSubagentsToolOutput::from),
            message: output.message,
        }
    }
}

/// Wait behavior for `wait_subagents`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    /// Return after any selected child reaches a terminal status.
    Any,
    /// Return after all selected children reach terminal statuses.
    All,
}

/// Provider-visible input for `wait_subagents`.
///
/// Tolerates `agent_ids: [...]`, `agent_ids: "agent-1"`, the singular alias
/// `agent_id: "agent-1"`, or omitting both to wait on all active and
/// unacknowledged terminal children.
#[merry_tools_macros::tool(
    crate = "crate",
    name = "wait_subagents",
    description = "Inspect or wait for child agent statuses and compact results."
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct WaitSubagentsInput {
    #[schemars(
        description = "Optional child agent ids to inspect or wait on. Omit to target all active children plus any unacknowledged finished children; when provided, must contain at least one id.",
        length(min = 1)
    )]
    #[serde(default)]
    pub agent_ids: Option<Vec<SubagentId>>,
    #[schemars(
        description = "Optional completion mode. Use `any` for the first terminal child or `all` for every selected child; omit it for `all`."
    )]
    #[serde(default)]
    pub mode: Option<WaitMode>,
    /// Optional observation deadline in seconds. This is not a task budget and
    /// a timeout never means that the child completed.
    #[schemars(
        description = "Observation deadline in seconds, not a task budget. Zero returns an immediate status snapshot; omit it to wait until the selected completion condition. A timed-out result is only a status snapshot and must not be reported as completion.",
        range(min = 0)
    )]
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// When true, immediately returns a non-blocking read-only full-tree snapshot
    /// including already-settled children with descendants nested under `children`.
    #[schemars(
        description = "When true, immediately returns a non-blocking read-only full-tree snapshot of all direct children (including already settled ones) with descendants nested under each child's `children` field, ignoring `mode` and `timeout_secs` and mutating or consuming nothing. Defaults to false."
    )]
    #[serde(default)]
    pub include_settled: Option<bool>,
}

impl<'de> Deserialize<'de> for WaitSubagentsInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            #[serde(default, deserialize_with = "deserialize_optional_agent_ids_field")]
            agent_ids: Option<Vec<SubagentId>>,
            #[serde(default)]
            agent_id: Option<SubagentId>,
            #[serde(default)]
            mode: Option<WaitMode>,
            #[serde(default)]
            timeout_secs: Option<u64>,
            #[serde(default)]
            include_settled: Option<bool>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let agent_ids = merge_optional_agent_ids(wire.agent_ids, wire.agent_id);
        Ok(Self {
            agent_ids,
            mode: wire.mode,
            timeout_secs: wire.timeout_secs,
            include_settled: wire.include_settled,
        })
    }
}

/// Provider-visible input for `cancel_subagents`.
///
/// Tolerates both `agent_ids: [...]`, `agent_ids: "agent-1"`, and the singular
/// alias `agent_id: "agent-1"`.
#[merry_tools_macros::tool(
    crate = "crate",
    name = "cancel_subagents",
    description = "Cancel selected child agents."
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CancelSubagentsInput {
    #[schemars(
        description = "Child agent ids to cancel. Provide at least one id; the result contains only these selected agents.",
        length(min = 1)
    )]
    pub agent_ids: Vec<SubagentId>,
}

impl<'de> Deserialize<'de> for CancelSubagentsInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            #[serde(default, deserialize_with = "deserialize_optional_agent_ids_field")]
            agent_ids: Option<Vec<SubagentId>>,
            #[serde(default)]
            agent_id: Option<SubagentId>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let agent_ids = merge_agent_ids(wire.agent_ids, wire.agent_id)?;
        Ok(Self { agent_ids })
    }
}

/// Slim provider-visible output serialized by `wait_subagents` and `cancel_subagents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitSubagentsToolOutput {
    /// True when the requested wait mode is satisfied by the returned status snapshot.
    pub terminal: bool,
    /// True when the observation deadline elapsed before the requested mode became terminal.
    pub timed_out: bool,
    /// Slim status views for selected child agents.
    pub agents: Vec<SubagentToolStatusView>,
    /// Selected child ids that are still non-terminal in this snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_agent_ids: Vec<SubagentId>,
    /// Explicit note when non-terminal children remain running in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_note: Option<String>,
    /// True when the wait yielded early because a steering message arrived.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub yielded_for_steer: bool,
    /// Actionable guidance hints (for example when a direct-child-only operation
    /// receives a nested descendant id).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guidance: Vec<String>,
}

impl From<WaitSubagentsOutput> for WaitSubagentsToolOutput {
    fn from(output: WaitSubagentsOutput) -> Self {
        Self {
            terminal: output.terminal,
            timed_out: output.timed_out,
            agents: output
                .agents
                .into_iter()
                .map(SubagentToolStatusView::from)
                .collect(),
            pending_agent_ids: output.pending_agent_ids,
            handoff_note: output.handoff_note,
            yielded_for_steer: output.yielded_for_steer,
            guidance: output.guidance,
        }
    }
}

/// Slim provider-visible status view for one child agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubagentToolStatusView {
    /// Runtime-owned child agent id.
    pub agent_id: SubagentId,
    /// Optional short label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional specialist role name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Resolved model name, included only on non-completed error/blocked states
    /// (`blocked` / `failed`) to aid heterogeneous failure troubleshooting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Compact lifecycle status.
    pub status: SubagentStatusLabel,
    /// Child-authored conclusion, when completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
    /// Validated structured JSON output when a [`crate::FinalOutputContract`] completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<serde_json::Value>,
    /// Shared-workspace paths changed by the child (recursively aggregated).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_paths: Vec<String>,
    /// Recent deterministic process command summaries (`<= 8`, byte-bounded).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands_run: Vec<SubagentCommandSummary>,
    /// Count of failed tool calls executed by this child (omitted when 0).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub failed_tool_calls: u32,
    /// Optional compact diagnostic when the child did not complete normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    /// Count of currently active (non-terminal) children and descendants owned by this subagent.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub active_children: usize,
    /// Nested descendant status views (populated by `wait_subagents(include_settled: true)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<SubagentToolStatusView>,
}

impl From<SubagentStatusView> for SubagentToolStatusView {
    fn from(view: SubagentStatusView) -> Self {
        let model = diagnostic_model(&view.status, view.model.as_deref());
        let error = (view.status != SubagentStatusLabel::Completed)
            .then_some(view.diagnostics)
            .flatten();
        let (conclusion, structured_output) =
            SubagentStatusView::completed_result_parts(&view.status, view.result);
        Self {
            agent_id: view.agent_id,
            name: view.display_name,
            role: view.role,
            model,
            status: view.status,
            conclusion,
            structured_output,
            changed_paths: view.changed_paths,
            commands_run: bounded_commands_run(view.commands_run),
            failed_tool_calls: view.failed_tool_calls,
            error,
            active_children: view.active_children,
            children: view
                .children
                .into_iter()
                .map(SubagentToolStatusView::from)
                .collect(),
        }
    }
}

/// Full runtime compact status output returned by [`super::SubagentManager::wait`],
/// [`super::SubagentManager::wait_default`], and [`super::SubagentManager::cancel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitSubagentsOutput {
    /// Compact status views for selected child agents.
    pub agents: Vec<SubagentStatusView>,
    /// True when the observation deadline elapsed before the requested mode
    /// became terminal.
    pub timed_out: bool,
    /// True when the requested wait mode is satisfied by the returned status
    /// snapshot. Only terminal=true permits a completion claim.
    pub terminal: bool,
    /// Selected child ids that are still non-terminal in this snapshot.
    pub pending_agent_ids: Vec<SubagentId>,
    /// Explicit note when non-terminal children remain running in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_note: Option<String>,
    /// True when the wait yielded early because a steering message arrived.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub yielded_for_steer: bool,
    /// Actionable guidance hints (for example when a direct-child-only operation
    /// receives a nested descendant id).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guidance: Vec<String>,
}

impl WaitSubagentsOutput {
    /// Creates wait output from compact child status views.
    #[must_use]
    pub fn new(agents: Vec<SubagentStatusView>) -> Self {
        let terminal = agents.iter().all(SubagentStatusView::is_terminal);
        Self::with_wait_state(agents, terminal, false)
    }

    pub(crate) fn with_wait_state(
        agents: Vec<SubagentStatusView>,
        terminal: bool,
        timed_out: bool,
    ) -> Self {
        let pending_agent_ids = agents
            .iter()
            .filter(|agent| !agent.is_terminal())
            .map(|agent| agent.agent_id.clone())
            .collect::<Vec<_>>();
        let handoff_note = (timed_out && !terminal && !pending_agent_ids.is_empty()).then(|| {
            "Pending subagents were NOT cancelled and are still running in the background. Do not spawn them again; wait or rely on automatic completion notification.".to_owned()
        });
        Self {
            agents,
            timed_out,
            terminal,
            pending_agent_ids,
            handoff_note,
            yielded_for_steer: false,
            guidance: Vec::new(),
        }
    }

    pub(crate) fn with_steer_yield(agents: Vec<SubagentStatusView>) -> Self {
        let terminal = !agents.is_empty() && agents.iter().all(SubagentStatusView::is_terminal);
        let mut output = Self::with_wait_state(agents, terminal, false);
        output.yielded_for_steer = true;
        if !output.pending_agent_ids.is_empty() {
            output.handoff_note = Some(
                "Wait yielded early for a steering message. Pending subagents were NOT cancelled and are still running in the background.".to_owned(),
            );
        }
        output
    }
}

/// Compact child lifecycle status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatusLabel {
    /// Child task is accepted but has not begun running.
    Queued,
    /// Child task is currently running.
    Running,
    /// Child task completed successfully.
    Completed,
    /// Child task failed.
    Failed,
    /// Child task stopped before completion and can be woken or replaced.
    Blocked,
    /// Child task was cancelled.
    Cancelled,
}

impl SubagentStatusLabel {
    /// Returns the stable provider-visible status string.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }

    pub(super) fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Blocked | Self::Cancelled
        )
    }
}

/// Full runtime compact child status snapshot (used by Rust APIs, TUI, and notifications).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubagentStatusView {
    /// Runtime-owned child agent id.
    pub agent_id: SubagentId,
    /// Runtime-owned child task id.
    pub task_id: SubagentTaskId,
    /// Optional short display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Optional specialist role name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Resolved model name used by this child, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Resolved reasoning effort used by this child, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Resolved effective context window in tokens for this child, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    /// Compact lifecycle status.
    pub status: SubagentStatusLabel,
    /// Compact result or progress summary.
    pub summary: String,
    /// Explicit child result reported by the child loop, when it reached one.
    pub result: Option<SubagentResultView>,
    /// Shared-workspace paths changed by the child.
    pub changed_paths: Vec<String>,
    /// Recent deterministic process command summaries (`<= 8`, byte-bounded).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands_run: Vec<SubagentCommandSummary>,
    /// Count of failed tool calls executed by this child.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub failed_tool_calls: u32,
    /// Optional compact failure/cancellation diagnostics.
    pub diagnostics: Option<ErrorInfo>,
    /// Cumulative model turns executed by this child.
    #[serde(default)]
    pub turns_used: u32,
    /// Cumulative tool calls resolved by this child.
    #[serde(default)]
    pub tool_calls: u32,
    /// Wall-clock elapsed execution time in milliseconds.
    #[serde(default)]
    pub elapsed_ms: u64,
    /// Cumulative model token usage reported by this child, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ModelUsage>,
    /// Latest measurable output throughput sample reported by this child, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_rate: Option<ModelOutputRate>,
    /// Monotonic count of raw assistant and tool output bytes observed so far
    /// (progress signature for polling loops).
    #[serde(default)]
    pub raw_output_bytes: u64,
    /// Count of currently active (non-terminal) children and descendants owned by this subagent.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub active_children: usize,
    /// Nested descendant status views populated by recursive tree snapshots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<SubagentStatusView>,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

impl SubagentStatusView {
    /// Creates a completed child status with compact paths and no transcript.
    #[must_use]
    pub fn completed(
        agent_id: SubagentId,
        task_id: SubagentTaskId,
        summary: impl Into<String>,
        changed_paths: Vec<String>,
    ) -> Self {
        Self {
            agent_id,
            task_id,
            display_name: None,
            role: None,
            model: None,
            reasoning_effort: None,
            context_window_tokens: None,
            status: SubagentStatusLabel::Completed,
            summary: summary.into(),
            result: None,
            changed_paths,
            commands_run: Vec::new(),
            failed_tool_calls: 0,
            diagnostics: None,
            turns_used: 0,
            tool_calls: 0,
            elapsed_ms: 0,
            usage: None,
            last_output_rate: None,
            raw_output_bytes: 0,
            active_children: 0,
            children: Vec::new(),
        }
    }

    pub(super) fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    pub(super) fn is_tree_terminal(&self) -> bool {
        self.is_terminal()
            && self.active_children == 0
            && self.children.iter().all(Self::is_tree_terminal)
    }

    pub(super) fn completed_result_parts(
        status: &SubagentStatusLabel,
        result: Option<SubagentResultView>,
    ) -> (Option<String>, Option<serde_json::Value>) {
        if *status != SubagentStatusLabel::Completed {
            return (None, None);
        }
        match result {
            Some(result) => (
                (!result.conclusion.trim().is_empty()).then_some(result.conclusion),
                result.structured_output,
            ),
            None => (None, None),
        }
    }
}

/// Explicit result returned by a child agent to its parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubagentResultView {
    /// Child-authored conclusion. This is not truncated by runtime.
    pub conclusion: String,
    /// Validated structured JSON payload when a [`crate::FinalOutputContract`] completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<serde_json::Value>,
}

impl SubagentResultView {
    pub(super) fn from_parts(
        conclusion: Option<&str>,
        structured_output: Option<serde_json::Value>,
    ) -> Option<Self> {
        let conclusion = conclusion
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned);
        match (conclusion, structured_output) {
            (None, None) => None,
            (conclusion, structured_output) => Some(Self {
                conclusion: conclusion.unwrap_or_default(),
                structured_output,
            }),
        }
    }
}
