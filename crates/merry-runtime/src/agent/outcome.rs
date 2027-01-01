//! Turn lifecycle, boundary evaluation, budget checks, and step-outcome dispatch for [`super::actor::AgentActor`].

use super::{
    AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentTurnResult, InputDelivery,
    TurnBudget,
    actor::AgentActor,
    clock::ActiveBudgetClock,
    helpers::{
        PendingLoopToolCall, StepOutcome, agent_loop_cancelled_diagnostic,
        peek_subagent_notification,
    },
    output::PendingSettlementKind,
    step::{
        FinalOutputPhaseOutcome, evaluate_final_output_tool_phase,
        evaluate_native_final_output_phase, execute_compaction_phase,
    },
    tools::{ToolWaveStatus, execute_pending_tool_calls},
};
use crate::{
    CitationCompactionPolicy, CompactionOutcome, FINAL_OUTPUT_TOOL_NAME, FinalOutput, StepInput,
};
use merry_core::AgentRunState;
use tokio::sync::oneshot;

/// Unified control decision returned by phase-boundary and step-outcome handlers.
pub(crate) enum PhaseControl {
    Proceed,
    NextStep(StepInput),
    Finish(Box<AgentTurnResult>),
}

impl PhaseControl {
    fn finish(result: AgentTurnResult) -> Self {
        Self::Finish(Box::new(result))
    }
}

impl AgentActor {
    pub(crate) fn has_stop_signal(&self) -> bool {
        self.active_interrupt.is_some()
            || self.budget_trip.is_some()
            || self.cancel_requested
            || self.close_requested
            || self.loop_token.is_cancelled()
    }

    fn has_terminal_stop_signal(&self) -> bool {
        self.active_interrupt
            .as_ref()
            .is_some_and(|interrupt| interrupt.redirect.is_none())
            || self.budget_trip.is_some()
            || self.cancel_requested
            || self.close_requested
            || self.loop_token.is_cancelled()
    }

    pub(crate) fn stop_settlement_kind(&self) -> PendingSettlementKind<'static> {
        if self.budget_trip.is_some() {
            return PendingSettlementKind::Abandoned(
                "agent turn timed out before tool call resolved",
            );
        }
        if let Some(interrupt) = self.active_interrupt.as_ref() {
            return PendingSettlementKind::for_interrupt(interrupt.reason);
        }
        if self.cancel_requested || self.close_requested || self.loop_token.is_cancelled() {
            return PendingSettlementKind::UserInterrupted;
        }
        PendingSettlementKind::Abandoned("agent run stopped before tool call resolved")
    }

    pub(crate) fn can_retry_structured_output(&self) -> bool {
        let within_retries = self.structured_output_retries
            <= self.config.structured_output_retry_policy.max_retries();
        let within_turns = self
            .effective_max_model_turns
            .is_none_or(|max| self.model_turns_run < max);
        within_retries && within_turns
    }

    async fn finish_status(&mut self, status: AgentLoopStatus) -> AgentTurnResult {
        self.finish_turn(status, None, None).await
    }

    pub(crate) async fn finish_blocked(
        &mut self,
        reason: AgentLoopBlockedReason,
    ) -> AgentTurnResult {
        self.finish_status(AgentLoopStatus::Blocked { reason })
            .await
    }

    pub(crate) async fn block_after_settling(
        &mut self,
        abandon_reason: &str,
        reason: AgentLoopBlockedReason,
    ) -> Result<AgentTurnResult, AgentError> {
        self.settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(abandon_reason))
            .await?;
        Ok(self.finish_blocked(reason).await)
    }

    pub(crate) async fn reset_turn_state(&mut self, budget: TurnBudget) {
        self.handoff_parked = false;
        self.drain_stale_handoff_commands();
        self.runtime.clear_pending_session_handoff();
        self.turn_ephemeral.clear();
        self.loop_guard.reset();
        self.active_interrupt = None;
        self.budget_trip = None;
        self.effective_max_model_turns = budget.effective_max_model_turns();
        self.active_budget = budget;
        self.model_turns_run = 0;
        self.structured_output_retries = 0;
        self.length_continuations_used = 0;
        self.retained_events.clear();
        self.deferred_user_input = None;
        self.pending_notification_acks.clear();
        self.turn_baseline_tokens = self
            .runtime
            .usage()
            .await
            .map_or(0, |usage| usage.total.total_tokens());
    }

    pub(crate) async fn resolve_post_phase_stop(&mut self) -> Result<PhaseControl, AgentError> {
        self.drain_ready_commands().await?;
        let control = self.resolve_interrupt_or_cancel().await?;
        if !matches!(control, PhaseControl::Proceed) {
            return Ok(control);
        }
        if let Some(trip) = self.budget_trip.take() {
            self.runtime.clear_pending_session_handoff();
            return Ok(PhaseControl::finish(
                self.block_after_settling(
                    "agent turn timed out before tool call resolved",
                    trip.into_blocked_reason(),
                )
                .await?,
            ));
        }
        Ok(PhaseControl::Proceed)
    }

    pub(crate) async fn check_pre_step_stop(&mut self) -> Result<PhaseControl, AgentError> {
        let control = self.resolve_post_phase_stop().await?;
        if !matches!(control, PhaseControl::Proceed) {
            return Ok(control);
        }
        if let Some(reason) = self.continuation_budget_blocked().await {
            return Ok(PhaseControl::finish(
                self.block_after_settling(
                    "agent turn budget exhausted before next model step",
                    reason,
                )
                .await?,
            ));
        }
        Ok(PhaseControl::Proceed)
    }

    async fn resolve_interrupt_or_cancel(&mut self) -> Result<PhaseControl, AgentError> {
        // Terminal cancel / close always takes precedence over a queued interrupt or redirect.
        if self.cancel_requested || self.close_requested || self.loop_token.is_cancelled() {
            self.active_interrupt = None;
            self.runtime.clear_pending_session_handoff();
            self.settle_all_pending_tool_calls(PendingSettlementKind::UserInterrupted)
                .await?;
            return Ok(PhaseControl::finish(
                self.finish_status(AgentLoopStatus::Cancelled {
                    diagnostic: agent_loop_cancelled_diagnostic(),
                })
                .await,
            ));
        }
        if let Some(interrupt) = self.active_interrupt.take() {
            self.runtime.clear_pending_session_handoff();
            self.settle_all_pending_tool_calls(PendingSettlementKind::for_interrupt(
                interrupt.reason,
            ))
            .await?;
            if let Some(redirect) = interrupt.redirect {
                if let Some(reason) = self.continuation_budget_blocked().await {
                    return Ok(PhaseControl::finish(self.finish_blocked(reason).await));
                }
                self.turn_ephemeral.clear();
                return Ok(PhaseControl::NextStep(StepInput::from_user_messages([
                    redirect,
                ])?));
            }
            return Ok(PhaseControl::finish(
                self.finish_blocked(AgentLoopBlockedReason::Interrupted {
                    reason: interrupt.reason,
                })
                .await,
            ));
        }
        Ok(PhaseControl::Proceed)
    }

    pub(crate) async fn token_budget_overrun(
        &self,
        for_continuation: bool,
    ) -> Option<AgentLoopBlockedReason> {
        let max_total_tokens = self.active_budget.max_total_tokens?;
        let total_tokens = self
            .runtime
            .usage()
            .await
            .map_or(0, |usage| usage.total.total_tokens());
        let used_tokens = total_tokens.saturating_sub(self.turn_baseline_tokens);
        let exceeded = if for_continuation {
            used_tokens >= max_total_tokens
        } else {
            used_tokens > max_total_tokens
        };
        exceeded.then_some(AgentLoopBlockedReason::TokenBudgetExceeded {
            used_tokens,
            max_total_tokens,
        })
    }

    pub(crate) async fn continuation_budget_blocked(&self) -> Option<AgentLoopBlockedReason> {
        if let Some(reason) = self.token_budget_overrun(true).await {
            return Some(reason);
        }
        if let Some(max_model_turns) = self.effective_max_model_turns
            && self.model_turns_run >= max_model_turns
        {
            return Some(AgentLoopBlockedReason::MaxModelTurnsReached { max_model_turns });
        }
        None
    }

    pub(crate) async fn handle_step_outcome(
        &mut self,
        outcome: StepOutcome,
        assistant_text: Option<String>,
        clock: &mut ActiveBudgetClock,
    ) -> Result<PhaseControl, AgentError> {
        match outcome {
            StepOutcome::Failed(diagnostic) => Ok(PhaseControl::finish(
                self.finish_status(AgentLoopStatus::Failed { diagnostic })
                    .await,
            )),
            StepOutcome::Cancelled(diagnostic) => Ok(PhaseControl::finish(
                self.finish_status(AgentLoopStatus::Cancelled { diagnostic })
                    .await,
            )),
            StepOutcome::Blocked(AgentLoopBlockedReason::FinalOutputToolNotCalled) => {
                self.structured_output_retries = self.structured_output_retries.saturating_add(1);
                if self.can_retry_structured_output() {
                    let prompt = format!(
                        "You must submit the final structured output by calling the `{FINAL_OUTPUT_TOOL_NAME}` tool instead of replying with plain text."
                    );
                    return Ok(PhaseControl::NextStep(StepInput::loop_control_text(
                        &prompt,
                    )?));
                }
                Ok(PhaseControl::finish(
                    self.finish_blocked(AgentLoopBlockedReason::FinalOutputToolNotCalled)
                        .await,
                ))
            }
            StepOutcome::Blocked(reason) => {
                Ok(PhaseControl::finish(self.finish_blocked(reason).await))
            }
            StepOutcome::Pending(PendingLoopToolCall::FinalOutput(call)) => {
                if !self.is_session_mode
                    && !self.queue.has_delivery(InputDelivery::NextBoundary)
                    && !self.runtime.has_subagent_completion_notifications().await
                    && self.runtime.has_active_subagent_descendants().await
                {
                    let control = self.wait_for_active_subagents(clock, true).await?;
                    if !matches!(control, PhaseControl::Proceed) {
                        return Ok(control);
                    }
                }
                let outcome = evaluate_final_output_tool_phase(self, call).await?;
                self.handle_final_output_outcome(outcome).await
            }
            StepOutcome::Pending(call) => self.run_tool_wave_and_pick_next(vec![call], clock).await,
            StepOutcome::PendingBatch(calls) => {
                self.run_tool_wave_and_pick_next(calls, clock).await
            }
            StepOutcome::ToolResultRecorded => self.pick_post_tool_input().await,
            StepOutcome::LengthTruncated {
                finish_detail,
                had_output,
            } => {
                if let Some(reason) = self.continuation_budget_blocked().await {
                    return Ok(PhaseControl::finish(self.finish_blocked(reason).await));
                }
                self.length_continuations_used = self.length_continuations_used.saturating_add(1);
                tracing::debug!(detail = ?finish_detail, had_output, "length continuation");
                let prompt = if had_output {
                    "Your previous response was cut off at the output length limit. Continue seamlessly from where you stopped without repeating prior text."
                } else {
                    "Your previous response hit the output length limit before producing visible output. Respond concisely and directly."
                };
                Ok(PhaseControl::NextStep(StepInput::loop_control_text(
                    prompt,
                )?))
            }
            StepOutcome::Completed => self.handle_completed_step(assistant_text, clock).await,
        }
    }

    async fn run_tool_wave_and_pick_next(
        &mut self,
        calls: Vec<PendingLoopToolCall>,
        clock: &mut ActiveBudgetClock,
    ) -> Result<PhaseControl, AgentError> {
        if let Some(reason) = self.continuation_budget_blocked().await {
            return Ok(PhaseControl::finish(
                self.block_after_settling(
                    "agent turn budget reached before executing tool wave",
                    reason,
                )
                .await?,
            ));
        }

        match Box::pin(execute_pending_tool_calls(self, calls, clock)).await? {
            ToolWaveStatus::Continue => {}
            ToolWaveStatus::Finish {
                status,
                final_output,
            } => {
                self.runtime.clear_pending_session_handoff();
                if self.has_stop_signal() {
                    let control = self.resolve_post_phase_stop().await?;
                    if !matches!(control, PhaseControl::Proceed) {
                        return Ok(control);
                    }
                }
                return Ok(PhaseControl::finish(
                    self.finish_turn(status, final_output, None).await,
                ));
            }
        }
        let control = self.resolve_post_phase_stop().await?;
        if !matches!(control, PhaseControl::Proceed) {
            return Ok(control);
        }

        self.pick_post_tool_input().await
    }

    async fn pick_post_tool_input(&mut self) -> Result<PhaseControl, AgentError> {
        let handoff_stop = self.runtime.take_pending_session_handoff_stop();
        if handoff_stop {
            self.handoff_parked = true;
        }
        if self.runtime.awaiting_plan_approval().await || handoff_stop {
            return Ok(PhaseControl::finish(
                self.finish_status(AgentLoopStatus::Completed).await,
            ));
        }
        if let Some(reason) = self.continuation_budget_blocked().await {
            return Ok(PhaseControl::finish(self.finish_blocked(reason).await));
        }
        let mut next = if self.runtime.has_subagent_completion_notifications().await
            && let Some((notif, _text, ack_keys)) = peek_subagent_notification(&self.runtime).await
        {
            self.pending_notification_acks = ack_keys;
            notif
        } else if let Some(steer) = self
            .accept_pending_delivery(InputDelivery::NextBoundary)
            .await?
        {
            return Ok(PhaseControl::NextStep(steer));
        } else {
            StepInput::no_new_user_input()
        };
        match self.loop_guard.evaluate_after_tools() {
            Ok(Some(p)) => {
                next.append_loop_control_text(&p)?;
                Ok(PhaseControl::NextStep(next))
            }
            Ok(None) => Ok(PhaseControl::NextStep(next)),
            Err(diagnostic) => Ok(PhaseControl::finish(
                self.finish_status(AgentLoopStatus::Failed { diagnostic })
                    .await,
            )),
        }
    }

    async fn handle_final_output_outcome(
        &mut self,
        outcome: FinalOutputPhaseOutcome,
    ) -> Result<PhaseControl, AgentError> {
        match outcome {
            FinalOutputPhaseOutcome::Recorded(final_output) => {
                self.finish_or_continue_completed(None, Some(final_output))
                    .await
            }
            FinalOutputPhaseOutcome::Retry(input)
            | FinalOutputPhaseOutcome::SubagentPreempted(input) => {
                Ok(PhaseControl::NextStep(input))
            }
            FinalOutputPhaseOutcome::SteerRejected => Ok(
                match self
                    .accept_pending_delivery(InputDelivery::NextBoundary)
                    .await?
                {
                    Some(steer) => PhaseControl::NextStep(steer),
                    None => PhaseControl::Proceed,
                },
            ),
            FinalOutputPhaseOutcome::BudgetBlocked(reason) => {
                Ok(PhaseControl::finish(self.finish_blocked(reason).await))
            }
            FinalOutputPhaseOutcome::Failed(diagnostic) => Ok(PhaseControl::finish(
                self.finish_status(AgentLoopStatus::Failed { diagnostic })
                    .await,
            )),
        }
    }

    async fn finish_or_continue_completed(
        &mut self,
        assistant_text: Option<String>,
        final_output: Option<FinalOutput>,
    ) -> Result<PhaseControl, AgentError> {
        // In WaitForInput (session) mode, complete this turn and let `run_session_loop`
        // start a fresh turn with a reset turn budget & ActiveBudgetClock for `AfterTurn`.
        if !self.is_session_mode
            && self.queue.has_delivery(InputDelivery::AfterTurn)
            && self.continuation_budget_blocked().await.is_none()
            && let Some(after) = self
                .accept_pending_delivery(InputDelivery::AfterTurn)
                .await?
        {
            return Ok(PhaseControl::NextStep(after));
        }
        self.runtime.schedule_memory_maintenance();
        Ok(PhaseControl::finish(
            self.finish_turn(AgentLoopStatus::Completed, assistant_text, final_output)
                .await,
        ))
    }

    async fn handle_completed_step(
        &mut self,
        assistant_text: Option<String>,
        clock: &mut ActiveBudgetClock,
    ) -> Result<PhaseControl, AgentError> {
        let control = self.try_take_completion_continuation().await?;
        if !matches!(control, PhaseControl::Proceed) {
            return Ok(control);
        }
        if !self.is_session_mode && self.runtime.has_active_subagent_descendants().await {
            let control = self.wait_for_active_subagents(clock, false).await?;
            if !matches!(control, PhaseControl::Proceed) {
                return Ok(control);
            }
        }
        if let Some(native) =
            evaluate_native_final_output_phase(self, assistant_text.as_deref()).await?
        {
            let control = self.handle_final_output_outcome(native).await?;
            if !matches!(control, PhaseControl::Proceed) {
                return Ok(control);
            }
        }
        self.finish_or_continue_completed(assistant_text, None)
            .await
    }

    /// Checks completion continuations in strict Subagent -> Deferred -> Steer order.
    async fn try_take_completion_continuation(&mut self) -> Result<PhaseControl, AgentError> {
        let has_subagent = self.runtime.has_subagent_completion_notifications().await;
        let has_deferred = self.deferred_user_input.is_some();
        let has_steer = self.queue.has_delivery(InputDelivery::NextBoundary);
        if !(has_subagent || has_deferred || has_steer) {
            return Ok(PhaseControl::Proceed);
        }
        if let Some(reason) = self.continuation_budget_blocked().await {
            return Ok(PhaseControl::finish(self.finish_blocked(reason).await));
        }
        if has_subagent
            && let Some((notif, _text, ack_keys)) = peek_subagent_notification(&self.runtime).await
        {
            self.pending_notification_acks = ack_keys;
            return Ok(PhaseControl::NextStep(notif));
        }
        if let Some(deferred) = self.deferred_user_input.take() {
            return Ok(PhaseControl::NextStep(deferred));
        }
        if has_steer
            && let Some(steer) = self
                .accept_pending_delivery(InputDelivery::NextBoundary)
                .await?
        {
            return Ok(PhaseControl::NextStep(steer));
        }
        Ok(PhaseControl::Proceed)
    }

    async fn reacquire_tree_slot_or_stop(
        &mut self,
        guard: crate::subagent::TreeSlotYieldGuard,
        clock: &mut ActiveBudgetClock,
        wait_tracker: &std::sync::Arc<crate::runtime::ExternalWaitTracker>,
    ) -> Result<bool, AgentError> {
        if self.has_terminal_stop_signal() {
            guard.finish_without_reacquire();
            return Ok(false);
        }
        let reacquire_token = self.loop_token.child_token();
        let reacquire_fut = guard.finish_and_reacquire(&reacquire_token, Some(wait_tracker));
        tokio::pin!(reacquire_fut);
        loop {
            let poll_signals = !reacquire_token.is_cancelled();
            let clock_armed = poll_signals && self.budget_trip.is_none();
            tokio::select! {
                biased;
                acquired = &mut reacquire_fut => {
                    return Ok(acquired && !self.has_stop_signal());
                }
                trip = clock.wait_for_trip(), if clock_armed => {
                    self.budget_trip = Some(trip);
                    reacquire_token.cancel();
                }
                bg = self.background.next_running(), if poll_signals && self.background.is_open() => {
                    if let Some(bg) = bg {
                        self.handle_background_running(bg).await?;
                        if self.has_terminal_stop_signal() {
                            reacquire_token.cancel();
                        }
                    }
                }
            }
        }
    }

    async fn wait_for_active_subagents(
        &mut self,
        clock: &mut ActiveBudgetClock,
        for_final_output: bool,
    ) -> Result<PhaseControl, AgentError> {
        let Some(notify) = self.subagent_completion_notify.clone() else {
            return Ok(PhaseControl::Proceed);
        };
        let Some(mut tree_settle_rx) = self.runtime.subscribe_tree_settle() else {
            return Ok(PhaseControl::Proceed);
        };
        let wait_tracker = self.runtime.wait_tracker();
        let _wait_guard = crate::runtime::ExternalWaitGuard::enter(&wait_tracker);
        let mut slot_yield = self
            .runtime
            .slot_controller()
            .map(|ctrl| ctrl.begin_yield());
        let mut tree_settle_open = true;

        loop {
            let control = self.resolve_post_phase_stop().await?;
            if !matches!(control, PhaseControl::Proceed) {
                if let Some(guard) = slot_yield.take() {
                    guard.finish_without_reacquire();
                }
                return Ok(control);
            }
            if for_final_output {
                if self.queue.has_delivery(InputDelivery::NextBoundary)
                    || self.runtime.has_subagent_completion_notifications().await
                {
                    if let Some(guard) = slot_yield.take()
                        && !self
                            .reacquire_tree_slot_or_stop(guard, clock, &wait_tracker)
                            .await?
                    {
                        return self.resolve_post_phase_stop().await;
                    }
                    return Ok(PhaseControl::Proceed);
                }
            } else {
                let control = self.try_take_completion_continuation().await?;
                match control {
                    PhaseControl::Proceed => {}
                    PhaseControl::NextStep(step) => {
                        if let Some(guard) = slot_yield.take()
                            && !self
                                .reacquire_tree_slot_or_stop(guard, clock, &wait_tracker)
                                .await?
                        {
                            self.pending_notification_acks.clear();
                            return self.resolve_post_phase_stop().await;
                        }
                        return Ok(PhaseControl::NextStep(step));
                    }
                    PhaseControl::Finish(res) => {
                        if let Some(guard) = slot_yield.take() {
                            guard.finish_without_reacquire();
                        }
                        return Ok(PhaseControl::Finish(res));
                    }
                }
            }

            // Advance the tree watch cursor BEFORE inspecting `has_active_subagent_descendants`
            // so no descendant settlement in the check-to-wait window can be missed.
            let _ = tree_settle_rx.borrow_and_update();
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if !self.runtime.has_active_subagent_descendants().await {
                while let Ok(event) = self.background.subagent_event_receiver.try_recv() {
                    self.project_and_send_event(event).await?;
                }
                if self
                    .background
                    .subagent_usage_receiver
                    .has_changed()
                    .unwrap_or(false)
                {
                    let latest = self
                        .background
                        .subagent_usage_receiver
                        .borrow_and_update()
                        .clone();
                    if let Some(event) = latest {
                        self.forward_subagent_usage_event(event).await?;
                    }
                }
                if let Some(guard) = slot_yield.take()
                    && !self
                        .reacquire_tree_slot_or_stop(guard, clock, &wait_tracker)
                        .await?
                {
                    return self.resolve_post_phase_stop().await;
                }
                if for_final_output {
                    return Ok(PhaseControl::Proceed);
                }
                return self.try_take_completion_continuation().await;
            }
            if self.runtime.has_subagent_completion_notifications().await {
                continue;
            }
            let clock_armed = self.budget_trip.is_none();
            tokio::select! {
                biased;
                trip = clock.wait_for_trip(), if clock_armed => {
                    self.budget_trip = Some(trip);
                }
                () = self.loop_token.cancelled() => {}
                bg = self.background.next_running(), if self.background.is_open() => {
                    if let Some(bg) = bg {
                        self.handle_background_running(bg).await?;
                    }
                }
                changed = tree_settle_rx.changed(), if tree_settle_open => {
                    if changed.is_err() {
                        tree_settle_open = false;
                    }
                }
                () = notified.as_mut() => {}
            }
        }
    }

    pub(crate) async fn run_manual_compaction(
        &mut self,
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
        ack_sender: oneshot::Sender<Result<Option<CompactionOutcome>, AgentError>>,
    ) -> Result<(), AgentError> {
        let phase_token = self.loop_token.child_token();
        self.phase_token = Some(phase_token.clone());
        self.send_state(AgentRunState::RunningModel).await?;
        let result = execute_compaction_phase(self, policy, focus, &phase_token, None).await?;
        self.phase_token = None;
        match result {
            Ok(outcome) => {
                let _ = ack_sender.send(Ok(outcome));
            }
            Err(error) => {
                if self.active_interrupt.is_some()
                    || (phase_token.is_cancelled() && !self.loop_token.is_cancelled())
                {
                    let event = self
                        .runtime
                        .record_manual_compaction_cancelled("compaction cancelled by user")
                        .await;
                    self.project_and_send_event(event).await?;
                } else if !self.loop_token.is_cancelled() {
                    let event = self
                        .runtime
                        .record_manual_compaction_failed(&error.to_string())
                        .await;
                    self.project_and_send_event(event).await?;
                }
                let _ = ack_sender.send(Err(AgentError::Runtime { source: error }));
            }
        }

        self.drain_ready_commands().await?;
        if let Some(interrupt) = self.active_interrupt.take()
            && !self.loop_token.is_cancelled()
            && !self.close_requested
            && let Some(redirect) = interrupt.redirect
        {
            let input = StepInput::from_user_messages([redirect])?;
            self.run_session_turn(input).await?;
            return Ok(());
        }
        if self.handoff_parked
            && !self.loop_token.is_cancelled()
            && !self.close_requested
            && self.queue.set_paused(true)
        {
            self.send_queue_changed().await?;
        }
        if self.handoff_parked || !self.queue.can_auto_dispatch() {
            self.send_waiting_if_open().await?;
        }
        Ok(())
    }
}
