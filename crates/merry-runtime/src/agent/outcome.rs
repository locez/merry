//! Step-outcome dispatch applying strict boundary priority for [`super::actor::AgentActor`].

use super::{
    AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentTurnResult, InputDelivery,
    actor::AgentActor,
    clock::ActiveBudgetClock,
    commands::CommandMode,
    helpers::{PendingLoopToolCall, StepOutcome, take_subagent_notification_input},
    step::{
        FinalOutputPhaseOutcome, evaluate_final_output_tool_phase,
        evaluate_native_final_output_phase,
    },
};
use crate::{FINAL_OUTPUT_TOOL_NAME, FinalOutput, StepInput};

impl AgentActor {
    pub(crate) async fn handle_step_outcome(
        &mut self,
        outcome: StepOutcome,
        assistant_text: Option<String>,
        clock: &mut ActiveBudgetClock,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        match outcome {
            StepOutcome::Failed(diagnostic) => Ok(Some(
                self.finish_turn(AgentLoopStatus::Failed { diagnostic }, None, None)
                    .await,
            )),
            StepOutcome::Cancelled(diagnostic) => Ok(Some(
                self.finish_turn(AgentLoopStatus::Cancelled { diagnostic }, None, None)
                    .await,
            )),
            StepOutcome::Blocked(AgentLoopBlockedReason::FinalOutputToolNotCalled) => {
                self.structured_output_retries = self.structured_output_retries.saturating_add(1);
                if self.can_retry_structured_output() {
                    let prompt = format!(
                        "You must submit the final structured output by calling the `{FINAL_OUTPUT_TOOL_NAME}` tool instead of replying with plain text."
                    );
                    *next_input = Some(StepInput::loop_control_text(&prompt)?);
                    return Ok(None);
                }
                Ok(Some(
                    self.finish_turn(
                        AgentLoopStatus::Blocked {
                            reason: AgentLoopBlockedReason::FinalOutputToolNotCalled,
                        },
                        None,
                        None,
                    )
                    .await,
                ))
            }
            StepOutcome::Blocked(reason) => Ok(Some(
                self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                    .await,
            )),
            StepOutcome::Pending(PendingLoopToolCall::FinalOutput(call)) => {
                match evaluate_final_output_tool_phase(self, call).await? {
                    FinalOutputPhaseOutcome::BudgetBlocked(reason) => Ok(Some(
                        self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                            .await,
                    )),
                    FinalOutputPhaseOutcome::SteerRejected => {
                        *next_input = self
                            .accept_pending_delivery(InputDelivery::NextBoundary)
                            .await?;
                        Ok(None)
                    }
                    FinalOutputPhaseOutcome::SubagentPreempted(input) => {
                        *next_input = Some(input);
                        Ok(None)
                    }
                    FinalOutputPhaseOutcome::Retry(input) => {
                        *next_input = Some(input);
                        Ok(None)
                    }
                    FinalOutputPhaseOutcome::Failed(diagnostic) => Ok(Some(
                        self.finish_turn(AgentLoopStatus::Failed { diagnostic }, None, None)
                            .await,
                    )),
                    FinalOutputPhaseOutcome::Recorded(final_output) => {
                        self.finish_or_continue_recorded_final_output(final_output, next_input)
                            .await
                    }
                }
            }
            StepOutcome::Pending(call) => {
                self.run_tool_wave_and_pick_next(vec![call], clock, next_input)
                    .await
            }
            StepOutcome::PendingBatch(calls) => {
                self.run_tool_wave_and_pick_next(calls, clock, next_input)
                    .await
            }
            StepOutcome::ToolResultRecorded => self.pick_post_tool_input(next_input).await,
            StepOutcome::Completed => {
                self.handle_completed_step(assistant_text, clock, next_input)
                    .await
            }
        }
    }

    async fn finish_or_continue_recorded_final_output(
        &mut self,
        final_output: FinalOutput,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        if !self.is_session_mode
            && self.queue.has_delivery(InputDelivery::AfterTurn)
            && self.continuation_budget_blocked().await.is_none()
            && let Some(after_input) = self
                .accept_pending_delivery(InputDelivery::AfterTurn)
                .await?
        {
            *next_input = Some(after_input);
            return Ok(None);
        }
        self.runtime.schedule_memory_maintenance();
        Ok(Some(
            self.finish_turn(AgentLoopStatus::Completed, None, Some(final_output))
                .await,
        ))
    }

    async fn handle_completed_step(
        &mut self,
        assistant_text: Option<String>,
        clock: &mut ActiveBudgetClock,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        if let Some(early) = self.try_take_completion_continuation(next_input).await? {
            return Ok(Some(early));
        }
        if next_input.is_some() {
            return Ok(None);
        }
        if !self.is_session_mode && self.runtime.has_active_subagents().await {
            if let Some(early) = self.wait_for_active_subagents(clock, next_input).await? {
                return Ok(Some(early));
            }
            if next_input.is_some() {
                return Ok(None);
            }
        }
        if let Some(native) =
            evaluate_native_final_output_phase(self, assistant_text.as_deref()).await?
        {
            match native {
                FinalOutputPhaseOutcome::Recorded(final_output) => {
                    return self
                        .finish_or_continue_recorded_final_output(final_output, next_input)
                        .await;
                }
                FinalOutputPhaseOutcome::Retry(input) => {
                    *next_input = Some(input);
                    return Ok(None);
                }
                FinalOutputPhaseOutcome::Failed(diagnostic) => {
                    return Ok(Some(
                        self.finish_turn(AgentLoopStatus::Failed { diagnostic }, None, None)
                            .await,
                    ));
                }
                FinalOutputPhaseOutcome::BudgetBlocked(reason) => {
                    return Ok(Some(
                        self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                            .await,
                    ));
                }
                FinalOutputPhaseOutcome::SteerRejected
                | FinalOutputPhaseOutcome::SubagentPreempted(_) => {}
            }
        }
        // In WaitForInput (session) mode, complete this turn and let `run_session_loop`
        // start a fresh turn with a reset turn budget & ActiveBudgetClock for `AfterTurn`.
        if !self.is_session_mode
            && self.queue.has_delivery(InputDelivery::AfterTurn)
            && self.continuation_budget_blocked().await.is_none()
            && let Some(after) = self
                .accept_pending_delivery(InputDelivery::AfterTurn)
                .await?
        {
            *next_input = Some(after);
            return Ok(None);
        }
        self.runtime.schedule_memory_maintenance();
        Ok(Some(
            self.finish_turn(AgentLoopStatus::Completed, assistant_text, None)
                .await,
        ))
    }

    async fn try_take_completion_continuation(
        &mut self,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        if self.runtime.has_subagent_completion_notifications().await {
            if let Some(reason) = self.continuation_budget_blocked().await {
                return Ok(Some(
                    self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                        .await,
                ));
            }
            if let Some(notif) = take_subagent_notification_input(&self.runtime).await {
                *next_input = Some(notif);
                return Ok(None);
            }
        }
        if let Some(deferred) = self.deferred_user_input.take() {
            if let Some(reason) = self.continuation_budget_blocked().await {
                return Ok(Some(
                    self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                        .await,
                ));
            }
            *next_input = Some(deferred);
            return Ok(None);
        }
        if self.queue.has_delivery(InputDelivery::NextBoundary) {
            if let Some(reason) = self.continuation_budget_blocked().await {
                return Ok(Some(
                    self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                        .await,
                ));
            }
            if let Some(steer) = self
                .accept_pending_delivery(InputDelivery::NextBoundary)
                .await?
            {
                *next_input = Some(steer);
                return Ok(None);
            }
        }
        Ok(None)
    }

    async fn wait_for_active_subagents(
        &mut self,
        clock: &mut ActiveBudgetClock,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        let Some(notify) = self.subagent_completion_notify.clone() else {
            return Ok(None);
        };
        let wait_tracker = self.runtime.wait_tracker();
        let _wait_guard = crate::runtime::ExternalWaitGuard::enter(&wait_tracker);
        let mut commands_open = true;
        let mut subagent_events_open = true;
        loop {
            if let Some(early) = self.resolve_post_phase_stop(next_input).await? {
                return Ok(Some(early));
            }
            if next_input.is_some() {
                return Ok(None);
            }
            if let Some(early) = self.try_take_completion_continuation(next_input).await? {
                return Ok(Some(early));
            }
            if next_input.is_some() {
                return Ok(None);
            }
            if !self.runtime.has_active_subagents().await {
                self.drain_ready_subagent_events().await?;
                if let Some(early) = self.try_take_completion_continuation(next_input).await? {
                    return Ok(Some(early));
                }
                return Ok(None);
            }
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.runtime.has_subagent_completion_notifications().await
                || !self.runtime.has_active_subagents().await
            {
                continue;
            }
            let clock_armed = self.budget_trip.is_none();
            tokio::select! {
                biased;
                trip = clock.wait_for_trip(), if clock_armed => {
                    self.budget_trip = Some(trip);
                }
                () = self.loop_token.cancelled() => {}
                command = self.command_receiver.recv(), if commands_open => {
                    let Some(command) = command else {
                        commands_open = false;
                        continue;
                    };
                    let _ = self.handle_command(command, CommandMode::Running).await?;
                }
                subagent_event = self.subagent_event_receiver.recv(), if subagent_events_open => {
                    subagent_events_open = self.forward_subagent_event(subagent_event).await?;
                }
                () = notified.as_mut() => {}
            }
        }
    }

    async fn drain_ready_subagent_events(&mut self) -> Result<(), AgentError> {
        while let Ok(event) = self.subagent_event_receiver.try_recv() {
            self.project_and_send_event(event).await?;
        }
        Ok(())
    }
}
