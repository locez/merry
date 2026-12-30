use super::Runtime;
use crate::{
    RuntimeError, SessionTranscriptItem,
    subagent::{SubagentActivityReceiver, SubagentManager},
    trajectory::RuntimeObservability,
};
use merry_core::{
    RuntimeJournalEvent, SessionId, SubagentId, ToolCallId, ToolOutputPreview, TrajectoryEvent,
    TrajectorySnapshot,
};
use std::sync::Arc;
use tokio::sync::{Notify, broadcast::Receiver};

impl Runtime {
    /// Subscribes to the latest UI-only activity snapshots for managed subagents.
    #[must_use]
    pub fn subscribe_subagent_activity(&self) -> SubagentActivityReceiver {
        self.inner.subagents.activity_hub.subscribe()
    }

    /// Returns the runtime-owned subagent manager when delegation is configured.
    #[must_use]
    pub fn subagent_manager(&self) -> Option<&SubagentManager> {
        self.inner.subagents.manager.as_ref()
    }

    /// Returns a compact snapshot of managed subagent statuses when configured.
    pub async fn subagent_snapshot(&self) -> Option<Vec<crate::SubagentStatusView>> {
        match &self.inner.subagents.manager {
            Some(manager) => Some(manager.snapshot().await),
            None => None,
        }
    }

    /// Returns a full read-only recursive tree snapshot with nested descendants under
    /// each child's `children` field (including cold read-only lazy walk).
    pub async fn subagent_tree_snapshot(&self) -> Option<Vec<crate::SubagentStatusView>> {
        match &self.inner.subagents.manager {
            Some(manager) => Some(manager.snapshot_tree().await),
            None => None,
        }
    }

    /// Opens a lazy transcript & live event inspection session for one subagent.
    pub async fn inspect_subagent(
        &self,
        agent_id: &merry_core::SubagentId,
    ) -> Option<crate::SubagentInspectSession> {
        match &self.inner.subagents.manager {
            Some(manager) => manager.inspect(agent_id).await,
            None => None,
        }
    }

    /// Opens a lazy transcript & live event inspection session for a direct child
    /// or nested `.`-separated descendant subagent (hot live stream or cold read-only walk).
    pub async fn inspect_subagent_descendant(
        &self,
        agent_id: &merry_core::SubagentId,
    ) -> Option<crate::SubagentInspectSession> {
        match &self.inner.subagents.manager {
            Some(manager) => manager.inspect_descendant(agent_id).await,
            None => None,
        }
    }

    /// Returns an initial trajectory snapshot and live update channel for a subagent.
    pub async fn subagent_trajectory_subscription(
        &self,
        id: &SubagentId,
    ) -> Option<(TrajectorySnapshot, Receiver<TrajectoryEvent>)> {
        if let Some(m) = self.subagent_manager()
            && let Some(c) = m.hot_descendant_runtime(id).await
        {
            return c.trajectory_subscription().await.ok();
        }
        let inspect = self.inspect_subagent_descendant(id).await?;
        let obs = RuntimeObservability::new(SessionId::new(id.as_str()).ok()?, vec![]);
        obs.seed_from_transcript(&inspect.transcript);
        if inspect.status.status.is_terminal() {
            obs.close();
        }
        Some(obs.subscribe_with_snapshot())
    }

    /// Reads a bounded tool-output preview from a hot or cold descendant subagent.
    pub async fn read_subagent_tool_output_preview(
        &self,
        id: &SubagentId,
        call_id: &ToolCallId,
        max_bytes: usize,
    ) -> Result<Option<Option<ToolOutputPreview>>, RuntimeError> {
        if let Some(m) = self.subagent_manager()
            && let Some(c) = m.hot_descendant_runtime(id).await
        {
            return Ok(Some(c.read_tool_output_preview(call_id, max_bytes).await?));
        }
        let Some(inspect) = self.inspect_subagent_descendant(id).await else {
            return Ok(None);
        };
        let preview = inspect.transcript.iter().rev().find_map(|it| match it {
            SessionTranscriptItem::ToolResult {
                call_id: cid,
                output,
                ..
            } if cid == call_id => output.as_ref().map(|o| o.bounded_preview(max_bytes)),
            _ => None,
        });
        Ok(Some(preview))
    }

    /// Sends a follow-up user message directly to one managed subagent.
    pub async fn send_subagent_message(
        &self,
        agent_id: &merry_core::SubagentId,
        message: String,
    ) -> Result<(), RuntimeError> {
        match &self.inner.subagents.manager {
            Some(manager) => manager.send_message(agent_id, message).await,
            None => Err(RuntimeError::InvalidSubagentSelection {
                operation: "send_subagent_message",
            }),
        }
    }

    /// Sends a follow-up user message to a direct child or hot nested descendant
    /// subagent (host/TUI only; cold dormant ancestors return an actionable error).
    pub async fn send_subagent_descendant_message(
        &self,
        agent_id: &merry_core::SubagentId,
        message: String,
    ) -> Result<(), RuntimeError> {
        match &self.inner.subagents.manager {
            Some(manager) => manager.send_descendant_message(agent_id, message).await,
            None => Err(RuntimeError::InvalidSubagentSelection {
                operation: "send_descendant_message",
            }),
        }
    }

    /// Cancels one managed subagent.
    pub async fn cancel_subagent(
        &self,
        agent_id: &merry_core::SubagentId,
    ) -> Result<crate::WaitSubagentsOutput, RuntimeError> {
        match &self.inner.subagents.manager {
            Some(manager) => manager.cancel(std::slice::from_ref(agent_id)).await,
            None => Err(RuntimeError::InvalidSubagentSelection {
                operation: "cancel_subagents",
            }),
        }
    }

    /// Cancels a direct child or nested descendant subagent (host/TUI only;
    /// already-terminal cold nodes are a no-op).
    pub async fn cancel_subagent_descendant(
        &self,
        agent_id: &merry_core::SubagentId,
    ) -> Result<crate::WaitSubagentsOutput, RuntimeError> {
        match &self.inner.subagents.manager {
            Some(manager) => manager.cancel_descendant(agent_id).await,
            None => Err(RuntimeError::InvalidSubagentSelection {
                operation: "cancel_descendant",
            }),
        }
    }

    pub(crate) fn subscribe_subagent_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<RuntimeJournalEvent> {
        self.inner.subagents.event_sink.subscribe()
    }

    pub(crate) fn subscribe_subagent_usage(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<RuntimeJournalEvent>> {
        self.inner.subagents.event_sink.subscribe_usage()
    }

    pub(crate) fn subagent_completion_notify(&self) -> Option<Arc<Notify>> {
        self.inner
            .subagents
            .manager
            .as_ref()
            .map(SubagentManager::completion_notify)
    }

    pub(crate) fn subscribe_tree_settle(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.inner
            .subagents
            .manager
            .as_ref()
            .map(SubagentManager::subscribe_tree_settle)
    }

    pub(crate) async fn peek_subagent_completion_notifications(
        &self,
    ) -> (
        Vec<crate::SubagentStatusView>,
        Vec<(merry_core::SubagentId, u64)>,
    ) {
        match &self.inner.subagents.manager {
            Some(manager) => manager.peek_completion_notifications().await,
            None => (Vec::new(), Vec::new()),
        }
    }

    pub(crate) async fn acknowledge_subagent_completion_notifications(
        &self,
        keys: &[(merry_core::SubagentId, u64)],
    ) {
        if let Some(manager) = &self.inner.subagents.manager {
            manager.acknowledge_completion_notifications(keys).await;
        }
    }

    pub(crate) async fn take_subagent_completion_notifications(
        &self,
    ) -> Vec<crate::SubagentStatusView> {
        match &self.inner.subagents.manager {
            Some(manager) => manager.take_completion_notifications().await,
            None => Vec::new(),
        }
    }

    pub(crate) async fn has_subagent_completion_notifications(&self) -> bool {
        match &self.inner.subagents.manager {
            Some(manager) => manager.has_completion_notifications().await,
            None => false,
        }
    }

    pub(crate) async fn has_active_subagent_descendants(&self) -> bool {
        match &self.inner.subagents.manager {
            Some(manager) => manager.has_active_descendants().await,
            None => false,
        }
    }

    pub(crate) fn permission_actor(&self) -> crate::PermissionActor {
        self.inner.permission_actor()
    }

    pub(crate) fn delegation_depth(&self) -> u8 {
        self.inner.delegation_depth()
    }

    pub(crate) fn set_delegation_depth_if_zero(&self, depth: u8) {
        self.inner.set_delegation_depth_if_zero(depth);
    }

    pub(crate) fn slot_controller(&self) -> Option<Arc<crate::subagent::ChildSlotController>> {
        self.inner.slot_controller()
    }

    pub(crate) fn set_slot_controller(
        &self,
        controller: Option<Arc<crate::subagent::ChildSlotController>>,
    ) {
        self.inner.set_slot_controller(controller);
    }

    /// Cancels all live subagents owned by this runtime and awaits their task handles.
    pub async fn shutdown_subagents(&self) {
        if let Some(manager) = &self.inner.subagents.manager {
            manager.shutdown().await;
        }
    }
}
