//! Boundary evaluation, budget checks, and turn-lifecycle helpers for [`super::actor::AgentActor`].

pub(crate) use super::output::PendingSettlementKind;

use super::{
    AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentTurnResult, InputDelivery,
    InterruptReason, TurnBudget,
    actor::AgentActor,
    clock::ActiveBudgetClock,
    helpers::{
        PendingLoopToolCall, agent_loop_cancelled_diagnostic, take_subagent_notification_input,
    },
    step::execute_compaction_phase,
    tools::{ToolWaveStatus, execute_pending_tool_calls},
};
use crate::{CitationCompactionPolicy, CompactionOutcome, StepInput};
use merry_core::InteractiveRunState;
use tokio::sync::oneshot;

impl AgentActor {
    pub(crate) fn has_stop_signal(&self) -> bool {
        self.active_interrupt.is_some()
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
            return match interrupt.reason {
                InterruptReason::Timeout => PendingSettlementKind::Abandoned(
                    "agent turn timed out before tool call resolved",
                ),
                InterruptReason::TokenBudget => PendingSettlementKind::Abandoned(
                    "agent turn exceeded token budget before tool call resolved",
                ),
                InterruptReason::UserCancel
                | InterruptReason::ParentRedirect
                | InterruptReason::HostInterrupt => PendingSettlementKind::UserInterrupted,
            };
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

    pub(crate) async fn reset_turn_state(&mut self, budget: TurnBudget) {
        self.drain_stale_handoff_commands();
        self.turn_ephemeral.clear();
        self.active_interrupt = None;
        self.budget_trip = None;
        self.effective_max_model_turns = budget.effective_max_model_turns();
        self.active_budget = budget;
        self.model_turns_run = 0;
        self.structured_output_retries = 0;
        self.retained_events.clear();
        self.deferred_user_input = None;
        self.turn_baseline_tokens = self
            .runtime
            .usage()
            .await
            .map_or(0, |usage| usage.total.total_tokens());
    }

    pub(crate) async fn resolve_post_phase_stop(
        &mut self,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        self.drain_ready_commands().await?;
        if let Some(early) = self.resolve_interrupt_or_cancel(next_input).await? {
            return Ok(Some(early));
        }
        if next_input.is_some() {
            return Ok(None);
        }
        if let Some(trip) = self.budget_trip.take() {
            self.settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                "agent turn timed out before tool call resolved",
            ))
            .await?;
            return Ok(Some(
                self.finish_turn(
                    AgentLoopStatus::Blocked {
                        reason: trip.into_blocked_reason(),
                    },
                    None,
                    None,
                )
                .await,
            ));
        }
        Ok(None)
    }

    pub(crate) async fn check_pre_step_stop(
        &mut self,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        if let Some(early) = self.resolve_post_phase_stop(next_input).await? {
            return Ok(Some(early));
        }
        if next_input.is_some() {
            return Ok(None);
        }
        if let Some(reason) = self.continuation_budget_blocked().await {
            self.settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                "agent turn budget exhausted before next model step",
            ))
            .await?;
            return Ok(Some(
                self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                    .await,
            ));
        }
        Ok(None)
    }

    pub(crate) async fn resolve_interrupt_or_cancel(
        &mut self,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        // Terminal cancel / close always takes precedence over a queued interrupt or redirect.
        if self.cancel_requested || self.close_requested || self.loop_token.is_cancelled() {
            self.active_interrupt = None;
            self.settle_all_pending_tool_calls(PendingSettlementKind::UserInterrupted)
                .await?;
            return Ok(Some(
                self.finish_turn(
                    AgentLoopStatus::Cancelled {
                        diagnostic: agent_loop_cancelled_diagnostic(),
                    },
                    None,
                    None,
                )
                .await,
            ));
        }
        if let Some(interrupt) = self.active_interrupt.take() {
            let kind = match interrupt.reason {
                InterruptReason::Timeout => PendingSettlementKind::Abandoned(
                    "agent turn timed out before tool call resolved",
                ),
                InterruptReason::TokenBudget => PendingSettlementKind::Abandoned(
                    "agent turn exceeded token budget before tool call resolved",
                ),
                InterruptReason::UserCancel
                | InterruptReason::ParentRedirect
                | InterruptReason::HostInterrupt => PendingSettlementKind::UserInterrupted,
            };
            self.settle_all_pending_tool_calls(kind).await?;
            if let Some(redirect) = interrupt.redirect {
                if let Some(reason) = self.continuation_budget_blocked().await {
                    return Ok(Some(
                        self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                            .await,
                    ));
                }
                self.turn_ephemeral.clear();
                *next_input = Some(StepInput::from_user_messages([redirect])?);
                return Ok(None);
            }
            return Ok(Some(
                self.finish_turn(
                    AgentLoopStatus::Blocked {
                        reason: AgentLoopBlockedReason::Interrupted {
                            reason: interrupt.reason,
                        },
                    },
                    None,
                    None,
                )
                .await,
            ));
        }
        Ok(None)
    }

    pub(crate) async fn run_tool_wave_and_pick_next(
        &mut self,
        calls: Vec<PendingLoopToolCall>,
        clock: &mut ActiveBudgetClock,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        if let Some(reason) = self.continuation_budget_blocked().await {
            self.settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                "agent turn budget reached before executing tool wave",
            ))
            .await?;
            return Ok(Some(
                self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                    .await,
            ));
        }

        match Box::pin(execute_pending_tool_calls(self, calls, clock)).await? {
            ToolWaveStatus::Continue => {}
            ToolWaveStatus::Finish {
                status,
                final_output,
            } => {
                if self.has_stop_signal() {
                    if let Some(early) = self.resolve_post_phase_stop(next_input).await? {
                        return Ok(Some(early));
                    }
                    if next_input.is_some() {
                        return Ok(None);
                    }
                }
                return Ok(Some(self.finish_turn(status, final_output, None).await));
            }
        }
        if let Some(early) = self.resolve_post_phase_stop(next_input).await? {
            return Ok(Some(early));
        }
        if next_input.is_some() {
            return Ok(None);
        }

        self.pick_post_tool_input(next_input).await
    }

    pub(crate) async fn pick_post_tool_input(
        &mut self,
        next_input: &mut Option<StepInput>,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        if self.runtime.awaiting_plan_approval().await {
            return Ok(Some(
                self.finish_turn(AgentLoopStatus::Completed, None, None)
                    .await,
            ));
        }
        if let Some(reason) = self.continuation_budget_blocked().await {
            return Ok(Some(
                self.finish_turn(AgentLoopStatus::Blocked { reason }, None, None)
                    .await,
            ));
        }
        if self.runtime.has_subagent_completion_notifications().await
            && let Some(notif) = take_subagent_notification_input(&self.runtime).await
        {
            *next_input = Some(notif);
            return Ok(None);
        }
        if let Some(steer) = self
            .accept_pending_delivery(InputDelivery::NextBoundary)
            .await?
        {
            *next_input = Some(steer);
            return Ok(None);
        }
        *next_input = Some(StepInput::no_new_user_input());
        Ok(None)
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

    pub(crate) async fn run_manual_compaction(
        &mut self,
        focus: Option<String>,
        policy: Option<CitationCompactionPolicy>,
        ack_sender: oneshot::Sender<Result<Option<CompactionOutcome>, AgentError>>,
    ) -> Result<(), AgentError> {
        let phase_token = self.loop_token.child_token();
        self.phase_token = Some(phase_token.clone());
        self.send_state(InteractiveRunState::RunningModel).await?;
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
                    self.send_journal_events(vec![event]).await?;
                } else if !self.loop_token.is_cancelled() {
                    let event = self
                        .runtime
                        .record_manual_compaction_failed(&error.to_string())
                        .await;
                    self.send_journal_events(vec![event]).await?;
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
        if !self.queue.can_auto_dispatch() {
            self.send_waiting_if_open().await?;
        }
        Ok(())
    }
}
