pub(super) use super::{
    SubagentManager,
    activity::SubagentActivityHub,
    child::{ChildLoopProjection, apply_loop_result},
    manager::{ManagedSubagent, SubagentBatch},
    protocol::{
        SpawnedSubagentStatusLabel, SpawnedSubagentView, SubagentStatusLabel, SubagentStatusView,
        WaitMode, WaitSubagentsOutput,
    },
    scope::{ChildAgentFactory, ChildAgentInput, ChildWorkspaceScope, child_agent_config},
    spec::{
        MAX_TASK_BYTES, SubagentConfig, SubagentError, SubagentTaskSpec,
        validate_no_write_scope_conflicts,
    },
};
pub(super) use crate::{
    Agent, AgentLoopBlockedReason, AgentLoopStatus, AgentTurnResult, Runtime, RuntimeError,
    TaskAnchor,
};
pub(super) use merry_core::{SubagentId, SubagentTaskId, ToolName};
pub(super) use std::{collections::VecDeque, path::PathBuf, sync::Arc, time::Duration};
pub(super) use tokio_util::sync::CancellationToken;

struct NoopToolExecutor;

impl crate::ToolExecutor for NoopToolExecutor {
    fn execute<'a>(
        &'a self,
        _call: merry_core::PendingToolCall,
        _context: crate::ToolExecutionContext,
    ) -> crate::ToolExecutorFuture<'a> {
        Box::pin(async { Ok(crate::ToolExecutionOutcome::succeeded_text("ok")) })
    }
}

pub(super) fn noop_read_only_tool(name: ToolName) -> crate::RegisteredTool {
    let schema = merry_core::ToolInputSchema::new(
        serde_json::from_value(serde_json::json!({"type": "object", "properties": {}}))
            .expect("schema"),
    )
    .expect("valid schema");
    let spec = merry_core::ToolSpec::new(name, "test tool", schema).expect("valid spec");
    crate::RegisteredTool::read_only(spec, Arc::new(NoopToolExecutor))
}

pub(super) fn wrap_child_agent(runtime: Runtime) -> Agent {
    Agent::new(runtime, child_agent_config())
}
