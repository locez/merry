//! Interactive model-step execution and outcome classification.

use super::super::{
    commands::CommandHandlingMode, queue::AcceptedQueuedInput, types::InteractiveError,
};
use super::InteractiveProducer;
use crate::agent_loop::{
    AfterStepHookAction, AgentLoopStatus, BeforeStepHookAction, PendingLoopToolCall,
    StepHookContext, StepOutcome, build_step_context, classify_step_events,
    final_assistant_output_from_step, run_after_model_step_hook, run_before_model_step_hook,
};
use crate::{StepInput, events::RuntimeEventProjector, hooks::bridge::StreamHookBridge};
use futures_util::StreamExt;
use merry_core::{InteractiveRunState, QueuedInputView, RuntimeEvent, RuntimeJournalEvent};

impl InteractiveProducer {
    pub(super) async fn run_model_phase(
        &mut self,
        mut input: StepInput,
        accepted: Option<&[AcceptedQueuedInput]>,
    ) -> Option<Vec<RuntimeJournalEvent>> {
        self.hook_stopped_turn = false;
        if let Some(accepted) = accepted {
            self.model_turns_run = 0;
            self.structured_output_retries = 0;
            let inputs: Vec<QueuedInputView> =
                accepted.iter().map(|item| item.view().clone()).collect();
            self.runtime.record_queued_input_accepted(&inputs);
            let event = RuntimeEvent::QueuedInputAccepted { inputs };
            if !self.send_event(event).await {
                return None;
            }
            if !self.send_queue_changed().await {
                return None;
            }
        }

        self.turn_ephemeral.prepare_step_input(&mut input);
        let phase_token = self.loop_token.child_token();
        self.phase_token = Some(phase_token.clone());

        let before_action = {
            let ctx = StepHookContext {
                runtime: &self.runtime,
                model_turn: self.model_turns_run.saturating_add(1),
                max_model_turns: self.config.max_model_turns(),
                loop_token: &phase_token,
                loop_permit: &self.loop_permit,
            };
            let mut hook_bridge = StreamHookBridge {
                sender: &self.message_sender,
                receiver: &mut self.hook_receiver,
                resolution_epoch: &self.hook_resolution_epoch,
                sequence: &mut self.hook_sequence,
            };
            run_before_model_step_hook(
                &ctx,
                &mut input,
                self.generation_config.clone(),
                Some(&mut hook_bridge),
            )
            .await
        };
        let (step_generation_config, compaction_user_context) = match before_action {
            Ok(BeforeStepHookAction::Proceed {
                generation_config,
                compaction_user_context,
            }) => (generation_config, compaction_user_context),
            Ok(BeforeStepHookAction::Finish { status, .. }) => {
                self.phase_token = None;
                if matches!(status, AgentLoopStatus::Cancelled { .. }) {
                    self.interrupted = true;
                }
                self.hook_stopped_turn = true;
                return Some(Vec::new());
            }
            Err(source) => {
                self.phase_token = None;
                self.remember_terminal_error(InteractiveError::Runtime { source });
                return None;
            }
        };

        if !self.send_state(InteractiveRunState::RunningModel).await {
            self.phase_token = None;
            return None;
        }

        let step_context = build_step_context(
            phase_token,
            step_generation_config,
            self.config.final_output_contract(),
            compaction_user_context,
        );

        let stream = match self.runtime.step_with_active_permit(
            input,
            step_context,
            self.loop_permit.clone(),
        ) {
            Ok(stream) => stream,
            Err(error) => {
                self.phase_token = None;
                tracing::debug!(error = %error, "interactive step start failed");
                self.remember_terminal_error(InteractiveError::Runtime { source: error });
                return None;
            }
        };
        self.model_turns_run = self.model_turns_run.saturating_add(1);
        let events = self.forward_step_until_boundary(stream).await;
        self.phase_token = None;
        events
    }

    pub(super) async fn forward_step_until_boundary(
        &mut self,
        stream: crate::RuntimeJournalEventStream,
    ) -> Option<Vec<RuntimeJournalEvent>> {
        let mut events = Vec::new();
        tokio::pin!(stream);
        let mut commands_open = true;
        let mut projector = RuntimeEventProjector::new();
        loop {
            tokio::select! {
                event = stream.next() => {
                    let Some(event) = event else {
                        return Some(events);
                    };
                    if !event.payload.is_transient() {
                        events.push(event.clone());
                    }
                    if !self.project_and_send_runtime_event(&mut projector, event).await
                    {
                        return None;
                    }
                }
                command = self.command_receiver.recv(), if commands_open => {
                    let Some(command) = command else {
                        commands_open = false;
                        continue;
                    };
                    self
                        .handle_command(command, CommandHandlingMode::Running)
                        .await?;
                }
                subagent_event = self.subagent_event_receiver.recv() => {
                    if !self.forward_subagent_event(subagent_event).await {
                        return None;
                    }
                }
            }
        }
    }

    pub(super) async fn handle_step_outcome(
        &mut self,
        step_events: &[RuntimeJournalEvent],
    ) -> Option<bool> {
        if self.hook_stopped_turn {
            self.hook_stopped_turn = false;
            return Some(false);
        }

        let outcome = classify_step_events(step_events, self.config.final_output_contract());

        if !self.interrupted {
            let assistant_text = final_assistant_output_from_step(step_events);
            let phase_token = self.loop_token.child_token();
            self.phase_token = Some(phase_token.clone());
            let after_action = {
                let ctx = StepHookContext {
                    runtime: &self.runtime,
                    model_turn: self.model_turns_run,
                    max_model_turns: self.config.max_model_turns(),
                    loop_token: &phase_token,
                    loop_permit: &self.loop_permit,
                };
                let mut hook_bridge = StreamHookBridge {
                    sender: &self.message_sender,
                    receiver: &mut self.hook_receiver,
                    resolution_epoch: &self.hook_resolution_epoch,
                    sequence: &mut self.hook_sequence,
                };
                run_after_model_step_hook(&ctx, &outcome, &assistant_text, Some(&mut hook_bridge))
                    .await
            };
            self.phase_token = None;
            match after_action {
                Ok(AfterStepHookAction::Accept) => {}
                Ok(AfterStepHookAction::ContinueWithInput {
                    settled_events,
                    input,
                }) => {
                    if !settled_events.is_empty() && !self.send_runtime_events(settled_events).await
                    {
                        return None;
                    }
                    self.hook_continuation_input = Some(input);
                    return Some(true);
                }
                Ok(AfterStepHookAction::Finish {
                    settled_events,
                    status,
                    ..
                }) => {
                    if matches!(status, AgentLoopStatus::Cancelled { .. }) {
                        self.interrupted = true;
                    }
                    if !settled_events.is_empty() && !self.send_runtime_events(settled_events).await
                    {
                        return None;
                    }
                    return Some(false);
                }
                Err(source) => {
                    self.remember_terminal_error(InteractiveError::Runtime { source });
                    return None;
                }
            }
        }

        match outcome {
            StepOutcome::Pending(PendingLoopToolCall::Runtime(call)) if !self.interrupted => {
                self.run_runtime_tool(call).await
            }
            StepOutcome::Pending(PendingLoopToolCall::Bridge(call)) if !self.interrupted => {
                self.run_bridge_tool_batch(vec![call]).await
            }
            StepOutcome::Pending(PendingLoopToolCall::FinalOutput(call)) => {
                if self.interrupted {
                    self.settle_interrupted_tool_call(call).await
                } else {
                    self.run_final_output_tool(call).await
                }
            }
            StepOutcome::PendingBatch(calls) if !self.interrupted => {
                self.run_pending_tool_batch(calls).await
            }
            StepOutcome::ToolResultRecorded => Some(!self.interrupted),
            StepOutcome::Completed => {
                self.subagent_continuation_requested =
                    self.runtime.has_subagent_completion_notifications().await;
                Some(false)
            }
            StepOutcome::Failed(_) | StepOutcome::Cancelled(_) | StepOutcome::Blocked(_) => {
                Some(false)
            }
            StepOutcome::Pending(_) | StepOutcome::PendingBatch(_) => Some(false),
        }
    }
}
