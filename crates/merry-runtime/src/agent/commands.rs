//! Internal actor command channel messages and dispatch handlers.

use super::{
    AgentError, AgentInputSnapshot, AgentSettingsUpdate, InputDelivery, InterruptReason,
    QueuedInputId,
    actor::{AgentActor, InterruptRequest},
    settings::apply_settings_to_runtime,
};
use crate::{
    CitationCompactionPolicy, CompactionOutcome, EphemeralTurnContext, SessionStore, StepInput,
    UserMessageInput,
};
use merry_core::{AgentRunState, PlanId, PlanReviewDecision};
use std::sync::Arc;
use tokio::sync::oneshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandMode {
    Waiting,
    Running,
}

pub(crate) enum CommandAction {
    Continue,
    RunPending,
    RunDirect(StepInput),
    RunCompaction {
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
        ack_sender: oneshot::Sender<Result<Option<CompactionOutcome>, AgentError>>,
    },
    Close,
}

pub(crate) enum AgentCommand {
    Submit {
        message: UserMessageInput,
        ephemeral_context: Option<EphemeralTurnContext>,
        delivery: InputDelivery,
        ack_sender: oneshot::Sender<Result<QueuedInputId, AgentError>>,
    },
    Update {
        id: QueuedInputId,
        text: String,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    Remove {
        id: QueuedInputId,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    ReplacePendingOrder {
        ids: Vec<QueuedInputId>,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    SetPendingPaused {
        paused: bool,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    Snapshot {
        ack_sender: oneshot::Sender<Result<AgentInputSnapshot, AgentError>>,
    },
    Interrupt {
        reason: InterruptReason,
        redirect: Option<UserMessageInput>,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    Cancel {
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    UpdateSettings {
        update: Box<AgentSettingsUpdate>,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    CompactContext {
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
        ack_sender: oneshot::Sender<Result<Option<CompactionOutcome>, AgentError>>,
    },
    ExtendBudget {
        extra_turns: usize,
        ack_sender: oneshot::Sender<Result<usize, AgentError>>,
    },
    SaveSession {
        store: Option<Arc<dyn SessionStore>>,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    SetPlanMode {
        enabled: bool,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    ResolvePlanReview {
        plan_id: PlanId,
        decision: PlanReviewDecision,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    Close {
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
}

impl AgentCommand {
    /// Replies `Err(AgentError::RunClosed)` to any queued command drained on actor exit.
    pub(crate) fn reject_closed(self) {
        match self {
            Self::Submit { ack_sender, .. } => {
                let _ = ack_sender.send(Err(AgentError::RunClosed));
            }
            Self::Update { ack_sender, .. }
            | Self::Remove { ack_sender, .. }
            | Self::ReplacePendingOrder { ack_sender, .. }
            | Self::SetPendingPaused { ack_sender, .. }
            | Self::Interrupt { ack_sender, .. }
            | Self::Cancel { ack_sender }
            | Self::UpdateSettings { ack_sender, .. }
            | Self::SaveSession { ack_sender, .. }
            | Self::SetPlanMode { ack_sender, .. }
            | Self::ResolvePlanReview { ack_sender, .. }
            | Self::Close { ack_sender } => {
                let _ = ack_sender.send(Err(AgentError::RunClosed));
            }
            Self::Snapshot { ack_sender } => {
                let _ = ack_sender.send(Err(AgentError::RunClosed));
            }
            Self::CompactContext { ack_sender, .. } => {
                let _ = ack_sender.send(Err(AgentError::RunClosed));
            }
            Self::ExtendBudget { ack_sender, .. } => {
                let _ = ack_sender.send(Err(AgentError::RunClosed));
            }
        }
    }
}

impl AgentActor {
    pub(crate) async fn handle_command(
        &mut self,
        command: AgentCommand,
        mode: CommandMode,
    ) -> Result<CommandAction, AgentError> {
        match command {
            AgentCommand::Submit {
                message,
                ephemeral_context,
                delivery,
                ack_sender,
            } => {
                let id = self
                    .queue
                    .submit_message(message, ephemeral_context, delivery);
                let should_run = mode == CommandMode::Waiting && self.queue.can_auto_dispatch();
                if mode == CommandMode::Running {
                    self.notify_steer_if_pending();
                }
                self.finish_queue_mutation(ack_sender, Ok(id), true).await?;
                Ok(if should_run {
                    CommandAction::RunPending
                } else {
                    CommandAction::Continue
                })
            }
            AgentCommand::Update {
                id,
                text,
                ack_sender,
            } => {
                let result = self.queue.update(id, &text);
                let changed = result.is_ok();
                self.finish_queue_mutation(ack_sender, result, changed)
                    .await?;
                Ok(CommandAction::Continue)
            }
            AgentCommand::Remove { id, ack_sender } => {
                let result = self.queue.remove(id);
                let changed = result.is_ok();
                self.finish_queue_mutation(ack_sender, result, changed)
                    .await?;
                Ok(CommandAction::Continue)
            }
            AgentCommand::ReplacePendingOrder { ids, ack_sender } => {
                let result = self.queue.replace_pending_order(ids);
                let changed = result.is_ok();
                self.finish_queue_mutation(ack_sender, result, changed)
                    .await?;
                Ok(CommandAction::Continue)
            }
            AgentCommand::SetPendingPaused { paused, ack_sender } => {
                let changed = self.queue.set_paused(paused);
                let should_run =
                    !paused && mode == CommandMode::Waiting && self.queue.can_auto_dispatch();
                if mode == CommandMode::Running {
                    self.notify_steer_if_pending();
                }
                self.finish_queue_mutation(ack_sender, Ok(()), changed)
                    .await?;
                Ok(if should_run {
                    CommandAction::RunPending
                } else {
                    CommandAction::Continue
                })
            }
            AgentCommand::Snapshot { ack_sender } => {
                let _ = ack_sender.send(Ok(self.queue.input_snapshot()));
                Ok(CommandAction::Continue)
            }
            AgentCommand::Interrupt {
                reason,
                redirect,
                ack_sender,
            } => {
                if mode == CommandMode::Running {
                    self.turn_ephemeral.clear();
                    let pause_queue = redirect.is_none() && self.is_session_mode;
                    self.active_interrupt = Some(InterruptRequest { reason, redirect });
                    self.cancel_active_phase();
                    let queue_paused = pause_queue && self.queue.set_paused(true);
                    self.finish_queue_mutation(ack_sender, Ok(()), queue_paused)
                        .await?;
                    self.send_state(AgentRunState::Interrupting).await?;
                    Ok(CommandAction::Continue)
                } else if let Some(msg) = redirect {
                    match StepInput::from_user_messages([msg]) {
                        Ok(input) => {
                            let _ = ack_sender.send(Ok(()));
                            Ok(CommandAction::RunDirect(input))
                        }
                        Err(source) => {
                            let _ = ack_sender.send(Err(AgentError::Runtime { source }));
                            Ok(CommandAction::Continue)
                        }
                    }
                } else {
                    let _ = ack_sender.send(Ok(()));
                    Ok(CommandAction::Continue)
                }
            }
            AgentCommand::Cancel { ack_sender } => {
                self.cancel_requested = true;
                self.loop_token.cancel();
                self.cancel_active_phase();
                let _ = ack_sender.send(Ok(()));
                Ok(if mode == CommandMode::Waiting {
                    CommandAction::Close
                } else {
                    CommandAction::Continue
                })
            }
            AgentCommand::UpdateSettings { update, ack_sender } => {
                let result = apply_settings_to_runtime(
                    &self.runtime,
                    Some(&mut self.generation_config),
                    *update,
                )
                .await;
                let _ = ack_sender.send(result);
                Ok(CommandAction::Continue)
            }
            AgentCommand::CompactContext {
                focus,
                policy,
                ack_sender,
            } => {
                if mode != CommandMode::Waiting {
                    let _ = ack_sender.send(Err(AgentError::RequiresIdle));
                    return Ok(CommandAction::Continue);
                }
                Ok(CommandAction::RunCompaction {
                    focus,
                    policy,
                    ack_sender,
                })
            }
            AgentCommand::ExtendBudget {
                extra_turns,
                ack_sender,
            } => {
                if !self.in_active_turn {
                    let _ = ack_sender.send(Err(AgentError::RequiresActiveTurn));
                    return Ok(CommandAction::Continue);
                }
                let updated = match self.effective_max_model_turns {
                    Some(current) => {
                        let raised = current.saturating_add(extra_turns);
                        let clamped = match self.active_budget.max_turns_ceiling {
                            Some(ceiling) => raised.min(ceiling),
                            None => raised,
                        };
                        self.effective_max_model_turns = Some(clamped);
                        clamped
                    }
                    None => usize::MAX,
                };
                let _ = ack_sender.send(Ok(updated));
                Ok(CommandAction::Continue)
            }
            AgentCommand::SaveSession { store, ack_sender } => {
                let result = if mode == CommandMode::Waiting {
                    match store {
                        Some(store) => self
                            .runtime
                            .save_session_to_with_active_permit(store, &self.loop_permit)
                            .await
                            .map_err(AgentError::from),
                        None => self
                            .runtime
                            .save_session_with_active_permit(&self.loop_permit)
                            .await
                            .map_err(AgentError::from),
                    }
                } else {
                    Err(AgentError::RequiresIdle)
                };
                let _ = ack_sender.send(result);
                Ok(CommandAction::Continue)
            }
            AgentCommand::SetPlanMode {
                enabled,
                ack_sender,
            } => {
                let turn_in_flight = mode == CommandMode::Running;
                match self.runtime.set_plan_mode(enabled, turn_in_flight).await {
                    Ok(event) => {
                        let _ = ack_sender.send(Ok(()));
                        if let Some(event) = event {
                            self.project_and_send_event(event).await?;
                        }
                    }
                    Err(error) => {
                        let _ = ack_sender.send(Err(AgentError::from(error)));
                    }
                }
                Ok(CommandAction::Continue)
            }
            AgentCommand::ResolvePlanReview {
                plan_id,
                decision,
                ack_sender,
            } => {
                if mode != CommandMode::Waiting {
                    let _ = ack_sender.send(Err(AgentError::RequiresIdle));
                    return Ok(CommandAction::Continue);
                }
                self.handle_plan_review_decision(plan_id, decision, ack_sender)
                    .await
            }
            AgentCommand::Close { ack_sender } => {
                self.close_requested = true;
                if mode == CommandMode::Running {
                    self.loop_token.cancel();
                    self.cancel_active_phase();
                    let _ = ack_sender.send(Ok(()));
                    Ok(CommandAction::Continue)
                } else {
                    let _ = ack_sender.send(Ok(()));
                    Ok(CommandAction::Close)
                }
            }
        }
    }

    /// Always replies on `ack_sender` BEFORE awaiting `send_queue_changed()` so callers
    /// never block behind a full event stream channel.
    async fn finish_queue_mutation<T>(
        &self,
        ack_sender: oneshot::Sender<Result<T, AgentError>>,
        result: Result<T, AgentError>,
        changed: bool,
    ) -> Result<(), AgentError> {
        let _ = ack_sender.send(result);
        if changed {
            self.send_queue_changed().await?;
        }
        Ok(())
    }

    fn cancel_active_phase(&mut self) {
        if let Some(token) = self.phase_token.as_ref() {
            token.cancel();
        }
        self.invalidate_active_handoffs();
    }

    pub(crate) fn notify_steer_if_pending(&self) {
        if self.queue.has_delivery(InputDelivery::NextBoundary)
            && let Some(token) = self.active_steer_token.as_ref()
        {
            token.cancel();
        }
    }

    pub(crate) fn invalidate_active_handoffs(&mut self) {
        self.active_handoffs.invalidate_all();
        self.drain_stale_handoff_commands();
    }

    pub(crate) fn drain_stale_handoff_commands(&mut self) {
        while self.bridge_receiver.try_recv().is_ok() {}
        if let Some(bridge) = self.hook_bridge.as_mut() {
            while bridge.receiver.try_recv().is_ok() {}
        }
    }

    pub(crate) async fn drain_ready_commands(&mut self) -> Result<(), AgentError> {
        while let Ok(command) = self.background.command_receiver.try_recv() {
            let _ = self.handle_command(command, CommandMode::Running).await?;
        }
        Ok(())
    }

    pub(crate) fn close_and_drain_commands(&mut self) {
        self.background.command_receiver.close();
        while let Ok(command) = self.background.command_receiver.try_recv() {
            command.reject_closed();
        }
    }

    async fn handle_plan_review_decision(
        &mut self,
        plan_id: PlanId,
        decision: PlanReviewDecision,
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    ) -> Result<CommandAction, AgentError> {
        let handoff_approved =
            matches!(decision, PlanReviewDecision::Approved { handoff: true, .. });
        let outcome = match decision {
            PlanReviewDecision::Approved { note, handoff } => self
                .runtime
                .approve_plan(plan_id, note.clone(), handoff)
                .await
                .map(|(doc, events)| {
                    if handoff {
                        return (events, None);
                    }
                    let plan_ref = doc
                        .summary
                        .workspace_path
                        .as_deref()
                        .unwrap_or(&doc.summary.file_name);
                    let mut message = format!(
                        "The user approved plan \"{}\" (`{}`). Plan Mode is now off and workspace edits are enabled. Proceed with implementing the approved plan.",
                        doc.summary.title, plan_ref
                    );
                    if let Some(note) = note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                        message.push_str("\n\nUser notes attached to approval:\n");
                        message.push_str(note);
                    }
                    (events, Some(message))
                }),
            PlanReviewDecision::ChangesRequested { feedback } => self
                .runtime
                .request_plan_changes(plan_id, feedback.clone())
                .await
                .map(|(doc, events)| {
                    let plan_ref = doc
                        .summary
                        .workspace_path
                        .as_deref()
                        .unwrap_or(&doc.summary.file_name);
                    let message = format!(
                        "The user replied to plan \"{}\" (`{}`) from the plan review dialog while Plan Mode is still active:\n\n{}\n\nDecide the appropriate action from the user's message:\n- If they ask for revisions or raise issues, update the plan with `apply_patch` (read with `read_file` if needed) and call `exit_plan_mode` (`action: \"request_review\"`) when ready to review again.\n- If they are asking a question or discussing trade-offs, answer directly without modifying the plan.\n- If they clearly approve the plan and want to proceed, do NOT edit the plan just to re-submit review: default to `exit_plan_mode` with `action: \"approve\"` (implement in place) for small/focused edits, verification/smoke tasks, or light context; use `action: \"approve_and_handoff\"` only when they asked to hand off/orchestrate or when heavy planning context precedes substantial multi-file implementation (`handoff_mode: \"orchestrate\"` default, or `\"direct\"` for a focused/lightweight handoff).\n- If they want to drop or skip planning, call `exit_plan_mode` with `action: \"abandon\"`.",
                        doc.summary.title,
                        plan_ref,
                        feedback.trim()
                    );
                    (events, Some(message))
                }),
            PlanReviewDecision::Abandoned => self
                .runtime
                .abandon_plan(plan_id)
                .await
                .map(|(_doc, events)| (events, None)),
        };

        match outcome {
            Ok((events, follow_up)) => {
                let queue_paused = if handoff_approved {
                    self.handoff_parked = true;
                    self.queue.set_paused(true)
                } else {
                    false
                };
                let _ = ack_sender.send(Ok(()));
                if queue_paused {
                    self.send_queue_changed().await?;
                }
                self.send_journal_events(events).await?;
                Ok(match follow_up {
                    Some(message) => {
                        CommandAction::RunDirect(StepInput::loop_control_text(&message)?)
                    }
                    None => CommandAction::Continue,
                })
            }
            Err(error) => {
                let _ = ack_sender.send(Err(AgentError::from(error)));
                Ok(CommandAction::Continue)
            }
        }
    }
}
