use crate::subagent::{
    CANCEL_SUBAGENTS_TOOL_NAME, SEND_SUBAGENT_MESSAGE_TOOL_NAME, SPAWN_SUBAGENTS_TOOL_NAME,
    WAIT_SUBAGENTS_TOOL_NAME,
    protocol::{
        CancelSubagentsInput, SendSubagentMessageInput, SpawnSubagentsInput, WaitSubagentsInput,
    },
};
use merry_core::ToolSpec;

pub(super) const WAIT_SEMANTIC_CHECKPOINT_GUIDANCE: &str = "Observe child statuses at semantic or terminal checkpoints; do not poll for high-frequency progress.";
const CHILD_BLOCKED_RESUME_GUIDANCE: &str = "If a child reaches its turn limit or times out, it stops as blocked with its transcript intact: resume that same child with send_subagent_message(agent_id, message=...) instead of respawning from scratch.";
const SEND_MESSAGE_ANTI_MICROMANAGE_GUIDANCE: &str = "Send a follow-up instruction to an active subagent or wake a completed, blocked, or cancelled subagent with its full prior transcript and agent_id intact. Use delivery=\"steer\" (default) to inject at the next safe checkpoint, \"queue\" to run after the active turn completes, or \"interrupt\" to atomically interrupt a slow step/tool and redirect immediately in place without cancelling the child, and set wait=true to wait up to the foreground wait budget for the child to settle. Waking a blocked child automatically renews its turn budget. Do NOT send status checks, progress nudges, or \"hurry up / stop reading\" messages — use this only to supply new facts, correct a wrong target, resume a blocked child, or continue work with a finished child.";

/// Returns provider-visible subagent tool specs.
pub fn subagent_tool_specs() -> Result<[ToolSpec; 4], merry_core::CoreError> {
    subagent_tool_specs_with_roles(&[])
}

pub(super) fn subagent_tool_specs_with_roles(
    role_summaries: &[(String, String)],
) -> Result<[ToolSpec; 4], merry_core::CoreError> {
    let roles_clause = if role_summaries.is_empty() {
        "Use `role` to pick a specialist (`explore` for fast read-only search, `coder` for scoped implementation and checks, `review` for independent skeptical verification).".to_owned()
    } else {
        let list = role_summaries
            .iter()
            .map(|(name, desc)| format!("`{name}` ({desc})"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("Use `role` to pick an enabled specialist role ({list}).")
    };
    let spawn_description = format!(
        "Spawn one or more bounded child agents for independent, parallel, or context-heavy tasks. Never spawn one child to check on another. \
         Terminal child results are delivered automatically on the next model turn as a `<subagent-notification>` block with inlined conclusions, changed_paths, and executed command receipts; set `wait` to `all` or `any` only when you need results inline before continuing (if the foreground wait budget expires or the turn is interrupted, children keep running in the background — do not spawn duplicates). \
         {roles_clause} \
         {CHILD_BLOCKED_RESUME_GUIDANCE} \
         Keep `tasks[].task` self-contained with the objective, key file paths/line numbers, ruled-out paths, and desired report format; use optional `name` for a short label and `reasoning_effort` to override reasoning effort. \
         Set `tasks[].working_dir` to an existing workspace-relative subdirectory to anchor the child's default `cwd`, relative paths, and (for writable roles) patch edits without narrowing the workspace sandbox root; read-only roles remain read-only."
    );

    Ok([
        SpawnSubagentsInput::tool_spec_with(SPAWN_SUBAGENTS_TOOL_NAME, &spawn_description)?,
        SendSubagentMessageInput::tool_spec_with(
            SEND_SUBAGENT_MESSAGE_TOOL_NAME,
            SEND_MESSAGE_ANTI_MICROMANAGE_GUIDANCE,
        )?,
        WaitSubagentsInput::tool_spec_with(
            WAIT_SUBAGENTS_TOOL_NAME,
            format!(
                "Inspect or wait for child agent statuses and conclusions. {WAIT_SEMANTIC_CHECKPOINT_GUIDANCE} Omit `agent_ids` to wait on all currently active children plus any unacknowledged finished children; set `mode` to `all` (default) or `any`. `timeout_secs` is an observation deadline in seconds, not a task budget; `0` returns an immediate status snapshot, while omission waits for the selected completion condition. Set `include_settled=true` to immediately return a non-blocking read-only full-tree snapshot of all direct children (including already settled ones) with nested descendants under `children`, ignoring `mode` and blocking waits without mutating or consuming any notifications or state. A `timed_out=true` result is only a status snapshot, never completion. Claim completion only when `terminal=true` and the relevant statuses are terminal."
            ),
        )?,
        CancelSubagentsInput::tool_spec_with(
            CANCEL_SUBAGENTS_TOOL_NAME,
            "Cancel selected child agents.",
        )?,
    ])
}
