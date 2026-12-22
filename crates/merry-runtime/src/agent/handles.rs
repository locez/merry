//! Cloneable input and control handles for an active [`crate::agent::AgentRun`].

use super::{
    AgentError, AgentSettingsUpdate, InputDelivery, InterruptReason, QueuedInputId,
    commands::AgentCommand,
};
use crate::{
    CitationCompactionPolicy, CompactionOutcome, EphemeralTurnContext, IntoSessionStore,
    UserMessageInput,
};
use merry_core::{PlanId, PlanReviewDecision};
use tokio::sync::{mpsc, oneshot};

async fn send_command<T>(
    sender: &mpsc::Sender<AgentCommand>,
    build: impl FnOnce(oneshot::Sender<Result<T, AgentError>>) -> AgentCommand,
) -> Result<T, AgentError> {
    let (ack_sender, ack_receiver) = oneshot::channel();
    sender
        .send(build(ack_sender))
        .await
        .map_err(|_| AgentError::RunClosed)?;
    ack_receiver.await.map_err(|_| AgentError::RunClosed)?
}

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
        let id = send_command(&self.command_sender, |ack_sender| AgentCommand::Submit {
            message,
            ephemeral_context,
            delivery,
            ack_sender,
        })
        .await?;
        Ok(AgentInputItem::new(id, text, delivery))
    }

    /// Updates a pending queued input's text by id.
    pub async fn update_by_id(&self, id: QueuedInputId, text: &str) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| AgentCommand::Update {
            id,
            text: text.to_owned(),
            ack_sender,
        })
        .await
    }

    /// Removes a pending queued input by id.
    pub async fn remove_by_id(&self, id: QueuedInputId) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| AgentCommand::Remove {
            id,
            ack_sender,
        })
        .await
    }

    /// Reorders pending queued inputs.
    pub async fn replace_pending_order(&self, ids: Vec<QueuedInputId>) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| {
            AgentCommand::ReplacePendingOrder { ids, ack_sender }
        })
        .await
    }

    /// Pauses or resumes automatic queue dispatch.
    pub async fn set_paused(&self, paused: bool) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| {
            AgentCommand::SetPendingPaused { paused, ack_sender }
        })
        .await
    }

    /// Unpauses and dispatches pending inputs immediately when idle.
    pub async fn flush(&self) -> Result<(), AgentError> {
        self.set_paused(false).await
    }

    /// Returns a snapshot of currently pending inputs and pause state.
    pub async fn snapshot(&self) -> Result<AgentInputSnapshot, AgentError> {
        send_command(&self.command_sender, |ack_sender| AgentCommand::Snapshot {
            ack_sender,
        })
        .await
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
    pub(crate) fn new(id: QueuedInputId, text: String, delivery: InputDelivery) -> Self {
        Self { id, text, delivery }
    }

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
        send_command(&self.command_sender, |ack_sender| AgentCommand::Interrupt {
            reason,
            redirect,
            ack_sender,
        })
        .await
    }

    /// Requests terminal cancellation of the entire run.
    pub async fn cancel(&self) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| AgentCommand::Cancel {
            ack_sender,
        })
        .await
    }

    /// Applies live runtime settings updates at the next request boundary.
    pub async fn update_settings(&self, update: AgentSettingsUpdate) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| {
            AgentCommand::UpdateSettings {
                update: Box::new(update),
                ack_sender,
            }
        })
        .await
    }

    /// Runs manual context compaction at an idle boundary.
    pub async fn compact(
        &self,
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
    ) -> Result<Option<CompactionOutcome>, AgentError> {
        send_command(&self.command_sender, |ack_sender| {
            AgentCommand::CompactContext {
                focus,
                policy,
                ack_sender,
            }
        })
        .await
    }

    /// Extends the active turn's model-turn limit by `extra_turns`, clamped to `max_turns_ceiling`.
    ///
    /// Returns the effective updated model-turn limit without resetting turns already run.
    pub async fn extend_budget(&self, extra_turns: usize) -> Result<usize, AgentError> {
        send_command(&self.command_sender, |ack_sender| {
            AgentCommand::ExtendBudget {
                extra_turns,
                ack_sender,
            }
        })
        .await
    }

    /// Saves the session to its configured store at an idle boundary.
    pub async fn save_session(&self) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| {
            AgentCommand::SaveSession {
                store: None,
                ack_sender,
            }
        })
        .await
    }

    /// Saves the session to an explicit [`crate::SessionStore`] at an idle boundary.
    pub async fn save_session_to(&self, store: impl IntoSessionStore) -> Result<(), AgentError> {
        let store = store.into_session_store();
        send_command(&self.command_sender, |ack_sender| {
            AgentCommand::SaveSession {
                store: Some(store),
                ack_sender,
            }
        })
        .await
    }

    /// Toggles Plan Mode on or off (works both while idle and mid-turn).
    pub async fn set_plan_mode(&self, enabled: bool) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| {
            AgentCommand::SetPlanMode {
                enabled,
                ack_sender,
            }
        })
        .await
    }

    /// Submits a Plan review decision (`Approved`, `ChangesRequested`, or `Abandoned`)
    /// at an idle boundary.
    pub async fn resolve_plan_review(
        &self,
        plan_id: PlanId,
        decision: PlanReviewDecision,
    ) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| {
            AgentCommand::ResolvePlanReview {
                plan_id,
                decision,
                ack_sender,
            }
        })
        .await
    }

    /// Closes an interactive session run cleanly without closing the underlying trajectory.
    pub async fn close(&self) -> Result<(), AgentError> {
        send_command(&self.command_sender, |ack_sender| AgentCommand::Close {
            ack_sender,
        })
        .await
    }
}
