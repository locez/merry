use super::Runtime;
use crate::{
    RuntimeError,
    subagent::{SubagentActivityReceiver, SubagentManager},
};
use merry_core::RuntimeJournalEvent;
use std::sync::Arc;
use tokio::sync::Notify;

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

    pub(crate) fn subscribe_subagent_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<RuntimeJournalEvent> {
        self.inner.subagents.event_sink.subscribe()
    }

    pub(crate) fn subagent_completion_notify(&self) -> Option<Arc<Notify>> {
        self.inner
            .subagents
            .manager
            .as_ref()
            .map(SubagentManager::completion_notify)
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

    pub(crate) async fn has_active_subagents(&self) -> bool {
        match &self.inner.subagents.manager {
            Some(manager) => manager.has_active_agents().await,
            None => false,
        }
    }

    /// Cancels all live subagents owned by this runtime and awaits their task handles.
    pub async fn shutdown_subagents(&self) {
        if let Some(manager) = &self.inner.subagents.manager {
            manager.shutdown().await;
        }
    }
}
