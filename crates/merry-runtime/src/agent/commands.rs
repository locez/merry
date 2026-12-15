//! Internal actor command channel messages and dispatch handlers.

use super::{
    AgentError, AgentSettingsUpdate, InputDelivery, InterruptReason,
    actor::{AgentActor, InterruptRequest},
    queue::AgentInputRecords,
    settings::apply_settings_to_runtime,
};
use crate::{
    CitationCompactionPolicy, CompactionOutcome, EphemeralTurnContext, QueuedInputId, StepInput,
    UserMessageInput,
};
use merry_core::InteractiveRunState;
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
    FlushPending {
        ack_sender: oneshot::Sender<Result<(), AgentError>>,
    },
    Snapshot {
        ack_sender: oneshot::Sender<Result<AgentInputRecords, AgentError>>,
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
            | Self::FlushPending { ack_sender }
            | Self::Interrupt { ack_sender, .. }
            | Self::Cancel { ack_sender }
            | Self::UpdateSettings { ack_sender, .. }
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
                let receipt = self
                    .queue
                    .submit_message(message, ephemeral_context, delivery);
                let queue_changed = receipt.is_ok();
                let should_run = mode == CommandMode::Waiting && self.queue.can_auto_dispatch();
                if queue_changed && mode == CommandMode::Running {
                    self.notify_steer_if_pending();
                }
                let _ = ack_sender.send(receipt);
                if queue_changed {
                    self.send_queue_changed().await?;
                }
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
                let _ = ack_sender.send(result);
                if changed {
                    self.send_queue_changed().await?;
                }
                Ok(CommandAction::Continue)
            }
            AgentCommand::Remove { id, ack_sender } => {
                let result = self.queue.remove(id);
                let changed = result.is_ok();
                let _ = ack_sender.send(result);
                if changed {
                    self.send_queue_changed().await?;
                }
                Ok(CommandAction::Continue)
            }
            AgentCommand::ReplacePendingOrder { ids, ack_sender } => {
                let result = self.queue.replace_pending_order(ids);
                let changed = result.is_ok();
                let _ = ack_sender.send(result);
                if changed {
                    self.send_queue_changed().await?;
                }
                Ok(CommandAction::Continue)
            }
            AgentCommand::SetPendingPaused { paused, ack_sender } => {
                let changed = self.queue.set_paused(paused);
                let should_run =
                    !paused && mode == CommandMode::Waiting && self.queue.can_auto_dispatch();
                if mode == CommandMode::Running {
                    self.notify_steer_if_pending();
                }
                let _ = ack_sender.send(Ok(()));
                if changed {
                    self.send_queue_changed().await?;
                }
                Ok(if should_run {
                    CommandAction::RunPending
                } else {
                    CommandAction::Continue
                })
            }
            AgentCommand::FlushPending { ack_sender } => {
                let changed = self.queue.set_paused(false);
                let should_run = mode == CommandMode::Waiting && self.queue.has_pending();
                if mode == CommandMode::Running {
                    self.notify_steer_if_pending();
                }
                let _ = ack_sender.send(Ok(()));
                if changed {
                    self.send_queue_changed().await?;
                }
                Ok(if should_run {
                    CommandAction::RunPending
                } else {
                    CommandAction::Continue
                })
            }
            AgentCommand::Snapshot { ack_sender } => {
                let _ = ack_sender.send(Ok(self.queue.input_records()));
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
                    if let Some(token) = self.phase_token.as_ref() {
                        token.cancel();
                    }
                    self.invalidate_active_handoffs();
                    let queue_paused = pause_queue && self.queue.pause_on_interrupt();
                    let _ = ack_sender.send(Ok(()));
                    if queue_paused {
                        self.send_queue_changed().await?;
                    }
                    self.send_state(InteractiveRunState::Interrupting).await?;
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
                if let Some(token) = self.phase_token.as_ref() {
                    token.cancel();
                }
                self.invalidate_active_handoffs();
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
            AgentCommand::Close { ack_sender } => {
                self.close_requested = true;
                if mode == CommandMode::Running {
                    self.loop_token.cancel();
                    if let Some(token) = self.phase_token.as_ref() {
                        token.cancel();
                    }
                    self.invalidate_active_handoffs();
                    let _ = ack_sender.send(Ok(()));
                    Ok(CommandAction::Continue)
                } else {
                    let _ = ack_sender.send(Ok(()));
                    Ok(CommandAction::Close)
                }
            }
        }
    }

    pub(crate) fn notify_steer_if_pending(&self) {
        if self.queue.has_delivery(InputDelivery::NextBoundary)
            && let Some(token) = self.active_steer_token.as_ref()
        {
            token.cancel();
        }
    }

    pub(crate) fn invalidate_active_handoffs(&mut self) {
        self.active_handoffs.invalidate_bridge_batch();
        self.active_handoffs.invalidate_hook_invocation();
        self.drain_stale_handoff_commands();
    }

    pub(crate) fn drain_stale_handoff_commands(&mut self) {
        while self.bridge_receiver.try_recv().is_ok() {}
        if let Some(bridge) = self.hook_bridge.as_mut() {
            while bridge.receiver.try_recv().is_ok() {}
        }
    }

    pub(crate) async fn drain_ready_commands(&mut self) -> Result<(), AgentError> {
        while let Ok(command) = self.command_receiver.try_recv() {
            let _ = self.handle_command(command, CommandMode::Running).await?;
        }
        Ok(())
    }

    pub(crate) fn close_and_drain_commands(&mut self) {
        self.command_receiver.close();
        while let Ok(command) = self.command_receiver.try_recv() {
            command.reject_closed();
        }
    }
}
