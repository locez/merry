//! Cloneable input and control handles for an active [`crate::agent::AgentRun`].

use super::{
    AgentError, AgentSettingsUpdate, InputDelivery, InterruptReason, QueuedInputId,
    commands::AgentCommand, queue::AgentInputRecords,
};
use crate::{
    CitationCompactionPolicy, CompactionOutcome, EphemeralTurnContext, FileSessionStore,
    UserMessageInput,
};
use merry_core::{PlanId, PlanReviewDecision};
use tokio::sync::{mpsc, oneshot};

/// Cloneable input handle for submitting, steering, queueing, and managing pending user inputs.
#[derive(Clone)]
pub struct AgentInput {
    command_sender: mpsc::Sender<AgentCommand>,
}

impl AgentInput {
    pub(crate) fn new(command_sender: mpsc::Sender<AgentCommand>) -> Self {
        Self { command_sender }
    }

    /// Submits text (runs immediately when idle, or queues for `AfterTurn` while busy).
    pub async fn submit(&self, text: &str) -> Result<AgentInputItem, AgentError> {
        let message = UserMessageInput::text_only(text)?;
        self.submit_message(message, None, InputDelivery::AfterTurn)
            .await
    }

    /// Submits text with turn-scoped non-persisted ephemeral context.
    pub async fn submit_with_ephemeral_context(
        &self,
        text: &str,
        ephemeral_context: EphemeralTurnContext,
    ) -> Result<AgentInputItem, AgentError> {
        let message = UserMessageInput::text_only(text)?;
        self.submit_message(message, Some(ephemeral_context), InputDelivery::AfterTurn)
            .await
    }

    /// Submits a steering message injected at the next safe step boundary (`NextBoundary`).
    pub async fn steer(&self, text: &str) -> Result<AgentInputItem, AgentError> {
        let message = UserMessageInput::text_only(text)?;
        self.submit_message(message, None, InputDelivery::NextBoundary)
            .await
    }

    /// Queues a follow-up message to run only after the active turn completes cleanly (`AfterTurn`).
    pub async fn queue(&self, text: &str) -> Result<AgentInputItem, AgentError> {
        let message = UserMessageInput::text_only(text)?;
        self.submit_message(message, None, InputDelivery::AfterTurn)
            .await
    }

    /// Submits a full [`UserMessageInput`] with optional ephemeral context and delivery mode.
    pub async fn submit_message(
        &self,
        message: UserMessageInput,
        ephemeral_context: Option<EphemeralTurnContext>,
        delivery: InputDelivery,
    ) -> Result<AgentInputItem, AgentError> {
        let text = message.text().to_owned();
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::Submit {
                message,
                ephemeral_context,
                delivery,
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        let id = ack_receiver.await.map_err(|_| AgentError::RunClosed)??;
        Ok(AgentInputItem { id, text, delivery })
    }

    /// Updates a pending queued input's text by id.
    pub async fn update_by_id(&self, id: QueuedInputId, text: &str) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::Update {
                id,
                text: text.to_owned(),
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Removes a pending queued input by id.
    pub async fn remove_by_id(&self, id: QueuedInputId) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::Remove { id, ack_sender })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Reorders pending queued inputs.
    pub async fn replace_pending_order(&self, ids: Vec<QueuedInputId>) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::ReplacePendingOrder { ids, ack_sender })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Pauses or resumes automatic queue dispatch.
    pub async fn set_paused(&self, paused: bool) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::SetPendingPaused { paused, ack_sender })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Unpauses and dispatches pending inputs immediately when idle.
    pub async fn flush(&self) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::FlushPending { ack_sender })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Returns a snapshot of currently pending inputs and pause state.
    pub async fn snapshot(&self) -> Result<AgentInputSnapshot, AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::Snapshot { ack_sender })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        let records = ack_receiver.await.map_err(|_| AgentError::RunClosed)??;
        Ok(AgentInputSnapshot::from_records(records))
    }
}

/// Snapshot metadata for one queued input item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInputItem {
    id: QueuedInputId,
    text: String,
    delivery: InputDelivery,
}

impl AgentInputItem {
    /// Stable runtime-assigned identifier.
    #[must_use]
    pub const fn id(&self) -> QueuedInputId {
        self.id
    }

    /// Sanitized input text.
    #[must_use]
    pub fn text(&self) -> &str {
        self.text.as_str()
    }

    /// Configured delivery mode.
    #[must_use]
    pub const fn delivery(&self) -> InputDelivery {
        self.delivery
    }
}

/// Point-in-time snapshot of pending inputs in an [`crate::agent::AgentRun`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInputSnapshot {
    /// Pending inputs in dispatch order.
    pub items: Vec<AgentInputItem>,
    /// True when automatic dispatch is currently paused.
    pub paused: bool,
}

impl AgentInputSnapshot {
    fn from_records(records: AgentInputRecords) -> Self {
        Self {
            items: records
                .items
                .into_iter()
                .map(|record| AgentInputItem {
                    id: record.id,
                    text: record.text,
                    delivery: record.delivery,
                })
                .collect(),
            paused: records.paused,
        }
    }
}

/// Cloneable control handle for interrupting, cancelling, tuning, compacting, and closing a run.
#[derive(Clone)]
pub struct AgentControl {
    command_sender: mpsc::Sender<AgentCommand>,
}

impl AgentControl {
    pub(crate) fn new(command_sender: mpsc::Sender<AgentCommand>) -> Self {
        Self { command_sender }
    }

    /// Atomically interrupts the active phase, optionally redirecting directly into a new message.
    pub async fn interrupt(
        &self,
        reason: InterruptReason,
        redirect: Option<UserMessageInput>,
    ) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::Interrupt {
                reason,
                redirect,
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Requests terminal cancellation of the entire run.
    pub async fn cancel(&self) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::Cancel { ack_sender })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Applies live runtime settings updates at the next request boundary.
    pub async fn update_settings(&self, update: AgentSettingsUpdate) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::UpdateSettings {
                update: Box::new(update),
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Runs manual context compaction at an idle boundary.
    pub async fn compact(
        &self,
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
    ) -> Result<Option<CompactionOutcome>, AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::CompactContext {
                focus,
                policy,
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Extends the active turn's model-turn limit by `extra_turns`, clamped to `max_turns_ceiling`.
    ///
    /// Returns the effective updated model-turn limit without resetting turns already run.
    pub async fn extend_budget(&self, extra_turns: usize) -> Result<usize, AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::ExtendBudget {
                extra_turns,
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Saves the session to its configured store at an idle boundary.
    pub async fn save_session(&self) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::SaveSession {
                store: None,
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Saves the session to an explicit [`FileSessionStore`] at an idle boundary.
    pub async fn save_session_to(&self, store: FileSessionStore) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::SaveSession {
                store: Some(store),
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Toggles Plan Mode on or off (works both while idle and mid-turn).
    pub async fn set_plan_mode(&self, enabled: bool) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::SetPlanMode {
                enabled,
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Submits a Plan review decision (`Approved`, `ChangesRequested`, or `Abandoned`)
    /// at an idle boundary.
    pub async fn resolve_plan_review(
        &self,
        plan_id: PlanId,
        decision: PlanReviewDecision,
    ) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::ResolvePlanReview {
                plan_id,
                decision,
                ack_sender,
            })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }

    /// Closes an interactive session run cleanly without closing the underlying trajectory.
    pub async fn close(&self) -> Result<(), AgentError> {
        let (ack_sender, ack_receiver) = oneshot::channel();
        self.command_sender
            .send(AgentCommand::Close { ack_sender })
            .await
            .map_err(|_| AgentError::RunClosed)?;
        ack_receiver.await.map_err(|_| AgentError::RunClosed)?
    }
}
