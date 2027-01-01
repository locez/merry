//! Unified agent loop actor supporting both interactive sessions and bounded turns.

use super::{
    AgentConfig, AgentError, AgentLoopBlockedReason, AgentLoopStatus, AgentRunMessage,
    AgentTurnResult, InterruptReason, TurnBudget,
    clock::{ActiveBudgetClock, BudgetTrip},
    commands::{AgentCommand, CommandAction, CommandMode},
    helpers::{
        StepOutcome, TurnEphemeralState, classify_step_events, final_assistant_output_from_step,
        peek_subagent_notification,
    },
    hooks::{ActiveHandoffs, AfterStepOutcome, HookBridgeState, run_after_model_hook},
    loop_guard::LoopGuard,
    outcome::PhaseControl,
    output::PendingSettlementKind,
    queue::AgentInputQueue,
    step::{ModelPhaseOutcome, run_model_step_phase},
};
use crate::{
    Runtime, StepInput, UserMessageInput,
    bridge::BridgeToolResultCommand,
    events::{ActiveStepPermit, RuntimeEventProjector},
    final_output::ResolvedFinalOutputContract,
    hooks::bridge::HookDecisionCommand,
};
use merry_core::{AgentRunState, RuntimeEvent, RuntimeJournalEvent, SubagentId};
use merry_llm::GenerationConfig;
use std::{pin::Pin, sync::Arc};
use tokio::sync::{Notify, broadcast, futures::Notified, mpsc, watch};
use tokio_util::sync::CancellationToken;

pub(crate) enum IdleMode {
    WaitForInput,
    ExitAfterTurn {
        initial_input: Box<StepInput>,
        initial_budget: TurnBudget,
    },
}

pub(crate) struct InterruptRequest {
    pub(crate) reason: InterruptReason,
    pub(crate) redirect: Option<UserMessageInput>,
}

pub(crate) enum BackgroundEvent {
    Command(AgentCommand),
    SubagentEvent(Result<RuntimeJournalEvent, broadcast::error::RecvError>),
    SubagentUsage(RuntimeJournalEvent),
}

/// Disjointly borrowable background channels (commands + subagent lifecycle + subagent usage) polled while running.
pub(crate) struct ActorBackground {
    pub(crate) command_receiver: mpsc::Receiver<AgentCommand>,
    pub(crate) subagent_event_receiver: broadcast::Receiver<RuntimeJournalEvent>,
    pub(crate) subagent_usage_receiver: watch::Receiver<Option<RuntimeJournalEvent>>,
    commands_open: bool,
    subagent_events_open: bool,
    subagent_usage_open: bool,
}

impl ActorBackground {
    fn new(
        command_receiver: mpsc::Receiver<AgentCommand>,
        subagent_event_receiver: broadcast::Receiver<RuntimeJournalEvent>,
        mut subagent_usage_receiver: watch::Receiver<Option<RuntimeJournalEvent>>,
    ) -> Self {
        subagent_usage_receiver.borrow_and_update();
        Self {
            command_receiver,
            subagent_event_receiver,
            subagent_usage_receiver,
            commands_open: true,
            subagent_events_open: true,
            subagent_usage_open: true,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.commands_open || self.subagent_events_open || self.subagent_usage_open
    }

    /// Cancel-safe biased wait giving live commands priority over subagent events.
    pub(crate) async fn next_running(&mut self) -> Option<BackgroundEvent> {
        loop {
            if !self.is_open() {
                return None;
            }
            tokio::select! {
                biased;
                command = self.command_receiver.recv(), if self.commands_open => {
                    match command {
                        Some(command) => return Some(BackgroundEvent::Command(command)),
                        None => self.commands_open = false,
                    }
                }
                event = self.subagent_event_receiver.recv(), if self.subagent_events_open => {
                    if matches!(event, Err(broadcast::error::RecvError::Closed)) {
                        self.subagent_events_open = false;
                    }
                    return Some(BackgroundEvent::SubagentEvent(event));
                }
                changed = self.subagent_usage_receiver.changed(), if self.subagent_usage_open => {
                    match changed {
                        Ok(()) => {
                            let latest = self.subagent_usage_receiver.borrow_and_update().clone();
                            if let Some(event) = latest {
                                return Some(BackgroundEvent::SubagentUsage(event));
                            }
                        }
                        Err(_) => self.subagent_usage_open = false,
                    }
                }
            }
        }
    }
}

pub(crate) struct AgentActorInput {
    pub(crate) runtime: Runtime,
    pub(crate) config: AgentConfig,
    pub(crate) resolved_final_output: Option<ResolvedFinalOutputContract>,
    pub(crate) generation_config: GenerationConfig,
    pub(crate) loop_token: CancellationToken,
    pub(crate) loop_permit: ActiveStepPermit,
    pub(crate) is_session_mode: bool,
    pub(crate) command_receiver: mpsc::Receiver<AgentCommand>,
    pub(crate) subagent_event_receiver: broadcast::Receiver<RuntimeJournalEvent>,
    pub(crate) subagent_usage_receiver: watch::Receiver<Option<RuntimeJournalEvent>>,
    pub(crate) subagent_completion_notify: Option<Arc<Notify>>,
    pub(crate) message_sender: mpsc::Sender<AgentRunMessage>,
    pub(crate) rate_sender: watch::Sender<Option<RuntimeEvent>>,
    pub(crate) bridge_receiver: mpsc::Receiver<BridgeToolResultCommand>,
    pub(crate) hook_receiver: mpsc::Receiver<HookDecisionCommand>,
    pub(crate) active_handoffs: ActiveHandoffs,
}

pub(crate) struct AgentActor {
    pub(crate) runtime: Runtime,
    pub(crate) config: AgentConfig,
    pub(crate) resolved_final_output: Option<ResolvedFinalOutputContract>,
    pub(crate) generation_config: GenerationConfig,
    pub(crate) loop_token: CancellationToken,
    pub(crate) loop_permit: ActiveStepPermit,
    pub(crate) is_session_mode: bool,
    pub(crate) in_active_turn: bool,
    pub(crate) queue: AgentInputQueue,
    pub(crate) background: ActorBackground,
    pub(crate) subagent_completion_notify: Option<Arc<Notify>>,
    pub(crate) message_sender: mpsc::Sender<AgentRunMessage>,
    pub(crate) rate_sender: watch::Sender<Option<RuntimeEvent>>,
    pub(crate) bridge_receiver: mpsc::Receiver<BridgeToolResultCommand>,
    pub(crate) bridge_batch_sequence: u64,
    pub(crate) active_handoffs: ActiveHandoffs,
    pub(crate) hook_bridge: Option<HookBridgeState>,
    pub(crate) projector: RuntimeEventProjector,
    pub(crate) turn_ephemeral: TurnEphemeralState,
    pub(crate) loop_guard: LoopGuard,
    pub(crate) phase_token: Option<CancellationToken>,
    pub(crate) active_steer_token: Option<CancellationToken>,
    pub(crate) active_interrupt: Option<InterruptRequest>,
    pub(crate) cancel_requested: bool,
    pub(crate) close_requested: bool,
    pub(crate) handoff_parked: bool,
    pub(crate) subagent_auto_wake_paused: bool,
    pub(crate) budget_trip: Option<BudgetTrip>,
    pub(crate) active_budget: TurnBudget,
    pub(crate) effective_max_model_turns: Option<usize>,
    pub(crate) turn_baseline_tokens: u64,
    pub(crate) model_turns_run: usize,
    pub(crate) structured_output_retries: usize,
    pub(crate) length_continuations_used: u32,
    pub(crate) retained_events: Vec<RuntimeJournalEvent>,
    pub(crate) deferred_user_input: Option<StepInput>,
    pub(crate) pending_notification_acks: Vec<(SubagentId, u64)>,
}

impl AgentActor {
    pub(crate) fn new(input: AgentActorInput) -> Self {
        input
            .runtime
            .update_interactive_generation_config(input.generation_config.clone());
        let default_budget = input.config.default_budget.clone();
        let effective_max_model_turns = default_budget.effective_max_model_turns();
        let loop_guard = LoopGuard::from_config(&input.config);
        Self {
            runtime: input.runtime,
            config: input.config,
            resolved_final_output: input.resolved_final_output,
            generation_config: input.generation_config,
            loop_token: input.loop_token,
            loop_permit: input.loop_permit,
            is_session_mode: input.is_session_mode,
            in_active_turn: false,
            queue: AgentInputQueue::default(),
            background: ActorBackground::new(
                input.command_receiver,
                input.subagent_event_receiver,
                input.subagent_usage_receiver,
            ),
            subagent_completion_notify: input.subagent_completion_notify,
            message_sender: input.message_sender,
            rate_sender: input.rate_sender,
            bridge_receiver: input.bridge_receiver,
            bridge_batch_sequence: 0,
            active_handoffs: input.active_handoffs.clone(),
            hook_bridge: Some(HookBridgeState {
                receiver: input.hook_receiver,
                active_invocation: input.active_handoffs.hook_invocation,
                sequence: 0,
            }),
            projector: RuntimeEventProjector::new(),
            turn_ephemeral: TurnEphemeralState::default(),
            loop_guard,
            phase_token: None,
            active_steer_token: None,
            active_interrupt: None,
            cancel_requested: false,
            close_requested: false,
            handoff_parked: false,
            subagent_auto_wake_paused: false,
            budget_trip: None,
            active_budget: default_budget,
            effective_max_model_turns,
            turn_baseline_tokens: 0,
            model_turns_run: 0,
            structured_output_retries: 0,
            length_continuations_used: 0,
            retained_events: Vec::new(),
            deferred_user_input: None,
            pending_notification_acks: Vec::new(),
        }
    }

    pub(crate) async fn handle_background_running(
        &mut self,
        event: BackgroundEvent,
    ) -> Result<(), AgentError> {
        match event {
            BackgroundEvent::Command(command) => {
                let _ = self.handle_command(command, CommandMode::Running).await?;
                Ok(())
            }
            BackgroundEvent::SubagentEvent(event) => {
                let open = self.forward_subagent_event(event).await?;
                self.background.subagent_events_open = open;
                Ok(())
            }
            BackgroundEvent::SubagentUsage(event) => self.forward_subagent_usage_event(event).await,
        }
    }

    pub(crate) async fn run(
        mut self,
        mode: IdleMode,
    ) -> Result<Option<AgentTurnResult>, AgentError> {
        match mode {
            IdleMode::WaitForInput => {
                let result = Box::pin(self.run_session_loop()).await;
                self.close_and_drain_commands();
                let _ = self.send_state(AgentRunState::Closed).await;
                let _ = self.send_event(RuntimeEvent::Closed).await;
                result.map(|()| None)
            }
            IdleMode::ExitAfterTurn {
                initial_input,
                initial_budget,
            } => {
                let result = Box::pin(self.run_turn_loop(*initial_input, initial_budget)).await;
                self.close_and_drain_commands();
                result.map(Some)
            }
        }
    }

    pub(crate) async fn run_session_turn(&mut self, input: StepInput) -> Result<(), AgentError> {
        self.run_session_turn_with_acks(input, Vec::new()).await
    }

    async fn run_session_turn_with_acks(
        &mut self,
        input: StepInput,
        initial_pending_acks: Vec<(SubagentId, u64)>,
    ) -> Result<(), AgentError> {
        let budget = self.config.default_budget.clone();
        let turn_result =
            Box::pin(self.run_turn_loop_with_acks(input, budget, initial_pending_acks)).await?;
        let non_completed = !matches!(turn_result.status(), AgentLoopStatus::Completed);
        if non_completed && !self.loop_token.is_cancelled() && !self.close_requested {
            self.subagent_auto_wake_paused = true;
        }
        if (self.handoff_parked || non_completed)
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

    async fn run_session_loop(&mut self) -> Result<(), AgentError> {
        self.send_waiting_if_open().await?;
        while !self.loop_token.is_cancelled() && !self.close_requested {
            self.drain_stale_handoff_commands();
            if !self.handoff_parked
                && self.queue.can_auto_dispatch()
                && let Some(input) = self.accept_pending_queue_all().await?
            {
                self.run_session_turn(input).await?;
                continue;
            }

            let notify = self.subagent_completion_notify.clone();
            let mut subagent_notified = notify.as_ref().map(|n| Box::pin(n.notified()));
            if let Some(fut) = subagent_notified.as_mut() {
                fut.as_mut().enable();
            }
            if !self.handoff_parked
                && !self.subagent_auto_wake_paused
                && self.runtime.has_subagent_completion_notifications().await
                && let Some((input, _text, ack_keys)) =
                    peek_subagent_notification(&self.runtime).await
            {
                self.run_session_turn_with_acks(input, ack_keys).await?;
                continue;
            }

            let subagent_events_open = self.background.subagent_events_open;
            let subagent_usage_open = self.background.subagent_usage_open;
            let allow_auto_wake = !self.handoff_parked && !self.subagent_auto_wake_paused;
            let command = tokio::select! {
                _ = self.loop_token.cancelled() => break,
                command = self.background.command_receiver.recv() => command,
                subagent_event = self.background.subagent_event_receiver.recv(), if subagent_events_open => {
                    self.background.subagent_events_open = self.forward_subagent_event(subagent_event).await?;
                    continue;
                }
                changed = self.background.subagent_usage_receiver.changed(), if subagent_usage_open => {
                    match changed {
                        Ok(()) => {
                            let latest = self.background.subagent_usage_receiver.borrow_and_update().clone();
                            if let Some(event) = latest {
                                self.forward_subagent_usage_event(event).await?;
                            }
                        }
                        Err(_) => self.background.subagent_usage_open = false,
                    }
                    continue;
                }
                () = wait_notified_opt(&mut subagent_notified), if allow_auto_wake && subagent_notified.is_some() => {
                    continue;
                }
            };
            let Some(command) = command else {
                break;
            };
            match self.handle_command(command, CommandMode::Waiting).await? {
                CommandAction::Continue => {}
                CommandAction::Close => break,
                CommandAction::RunPending => {
                    self.subagent_auto_wake_paused = false;
                    if std::mem::take(&mut self.handoff_parked) {
                        self.runtime.clear_pending_session_handoff();
                    }
                    if let Some(input) = self.accept_pending_queue_all().await? {
                        self.run_session_turn(input).await?;
                    }
                }
                CommandAction::RunDirect(input) => {
                    self.subagent_auto_wake_paused = false;
                    if std::mem::take(&mut self.handoff_parked) {
                        self.runtime.clear_pending_session_handoff();
                    }
                    self.run_session_turn(input).await?;
                }
                CommandAction::RunCompaction {
                    focus,
                    policy,
                    ack_sender,
                } => {
                    Box::pin(self.run_manual_compaction(focus, policy, ack_sender)).await?;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn run_turn_loop(
        &mut self,
        initial_input: StepInput,
        budget: TurnBudget,
    ) -> Result<AgentTurnResult, AgentError> {
        self.run_turn_loop_with_acks(initial_input, budget, Vec::new())
            .await
    }

    async fn run_turn_loop_with_acks(
        &mut self,
        initial_input: StepInput,
        budget: TurnBudget,
        initial_pending_acks: Vec<(SubagentId, u64)>,
    ) -> Result<AgentTurnResult, AgentError> {
        self.in_active_turn = true;
        tracing::info!(
            event = "runtime.loop.start",
            session_id = self.runtime.session_id().as_str(),
            max_model_turns = budget.effective_max_model_turns().unwrap_or(0),
            "runtime loop start"
        );
        let result =
            Box::pin(self.run_turn_loop_inner(initial_input, budget, initial_pending_acks)).await;
        self.in_active_turn = false;
        self.pending_notification_acks.clear();
        let (status, model_turns_run, diagnostic_code) = match &result {
            Ok(turn_result) => {
                let (status, code) = match turn_result.status() {
                    AgentLoopStatus::Completed => ("completed", ""),
                    AgentLoopStatus::Blocked { .. } => ("blocked", ""),
                    AgentLoopStatus::Cancelled { diagnostic } => ("cancelled", diagnostic.code()),
                    AgentLoopStatus::Failed { diagnostic } => ("failed", diagnostic.code()),
                    AgentLoopStatus::StoppedByHook { .. } => ("stopped_by_hook", ""),
                };
                (status, turn_result.model_turns_run(), code)
            }
            Err(error) => {
                let code = match error {
                    AgentError::Runtime { source } => source.diagnostic_code(),
                    _ => "",
                };
                ("error", self.model_turns_run, code)
            }
        };
        tracing::info!(
            event = "runtime.loop.finish",
            session_id = self.runtime.session_id().as_str(),
            status,
            model_turns_run,
            diagnostic_code,
            "runtime loop finish"
        );
        if result.is_err() {
            self.runtime.clear_pending_session_handoff();
            if let Some(token) = self.phase_token.take() {
                token.cancel();
            }
            self.active_steer_token = None;
            self.invalidate_active_handoffs();
            let _ = self
                .settle_all_pending_tool_calls(PendingSettlementKind::Abandoned(
                    "agent run exited with error before tool call resolved",
                ))
                .await;
        }
        result
    }

    async fn run_turn_loop_inner(
        &mut self,
        initial_input: StepInput,
        budget: TurnBudget,
        initial_pending_acks: Vec<(SubagentId, u64)>,
    ) -> Result<AgentTurnResult, AgentError> {
        self.reset_turn_state(budget).await;
        self.pending_notification_acks = initial_pending_acks;
        let wait_tracker = self.runtime.wait_tracker();
        let mut clock = ActiveBudgetClock::new(wait_tracker, &self.active_budget);
        let mut next_input = Some(initial_input);
        if self.pending_notification_acks.is_empty()
            && self.runtime.has_subagent_completion_notifications().await
            && let Some((notif_input, notif_text, ack_keys)) =
                peek_subagent_notification(&self.runtime).await
        {
            if !self.is_session_mode {
                if next_input
                    .as_ref()
                    .is_some_and(|input| !input.user_messages().is_empty())
                {
                    self.deferred_user_input = next_input.take();
                }
                next_input = Some(notif_input);
                self.pending_notification_acks = ack_keys;
            } else if let Some(input) = next_input.as_mut()
                && !input.user_messages().is_empty()
            {
                input.append_loop_control_text(&notif_text)?;
                self.pending_notification_acks = ack_keys;
            } else {
                next_input = Some(notif_input);
                self.pending_notification_acks = ack_keys;
            }
        }

        macro_rules! apply_phase_control {
            ($expr:expr) => {
                match $expr {
                    PhaseControl::Proceed => {}
                    PhaseControl::NextStep(step) => {
                        next_input = Some(step);
                        continue;
                    }
                    PhaseControl::Finish(result) => return Ok(*result),
                }
            };
        }

        while let Some(input) = next_input.take() {
            apply_phase_control!(self.check_pre_step_stop().await?);

            let (step_events, truncated) =
                match Box::pin(run_model_step_phase(self, input, &mut clock)).await? {
                    ModelPhaseOutcome::StepEvents(events, truncated) => (events, truncated),
                    ModelPhaseOutcome::EarlyFinish {
                        status,
                        final_output,
                    } => return Ok(self.finish_turn(status, final_output, None).await),
                };
            apply_phase_control!(self.resolve_post_phase_stop().await?);
            if let Some(reason) = self.token_budget_overrun(false).await {
                return self
                    .block_after_settling(
                        "agent turn exceeded token budget before tool call resolved",
                        reason,
                    )
                    .await;
            }

            self.loop_guard.observe_journal_events(&step_events);
            let outcome =
                classify_step_events(&step_events, self.resolved_final_output.as_ref(), truncated);
            if !self.pending_notification_acks.is_empty() {
                let acks = std::mem::take(&mut self.pending_notification_acks);
                if step_outcome_acknowledges_notifications(&outcome) {
                    self.runtime
                        .acknowledge_subagent_completion_notifications(&acks)
                        .await;
                }
            }
            let assistant_text = final_assistant_output_from_step(&step_events);

            match Box::pin(run_after_model_hook(
                self,
                &outcome,
                &assistant_text,
                &mut clock,
            ))
            .await?
            {
                AfterStepOutcome::Accept => {
                    apply_phase_control!(self.resolve_post_phase_stop().await?);
                }
                AfterStepOutcome::ContinueWithInput {
                    settled_events,
                    input,
                } => {
                    self.send_journal_events(settled_events).await?;
                    next_input = Some(input);
                    continue;
                }
                AfterStepOutcome::Finish {
                    settled_events,
                    status,
                    final_output,
                } => {
                    self.send_journal_events(settled_events).await?;
                    if self.has_stop_signal() {
                        apply_phase_control!(self.resolve_post_phase_stop().await?);
                    }
                    return Ok(self.finish_turn(status, final_output, None).await);
                }
            }

            apply_phase_control!(
                Box::pin(self.handle_step_outcome(outcome, assistant_text, &mut clock)).await?
            );
        }

        Ok(self
            .finish_blocked(AgentLoopBlockedReason::StepEndedWithoutTerminalEvent)
            .await)
    }
}

fn step_outcome_acknowledges_notifications(outcome: &StepOutcome) -> bool {
    !matches!(
        outcome,
        StepOutcome::Failed(_)
            | StepOutcome::Cancelled(_)
            | StepOutcome::Blocked(
                AgentLoopBlockedReason::QuotaExceeded { .. }
                    | AgentLoopBlockedReason::StepEndedWithoutTerminalEvent
            )
    )
}

async fn wait_notified_opt(fut: &mut Option<Pin<Box<Notified<'_>>>>) {
    match fut.as_mut() {
        Some(fut) => fut.as_mut().await,
        None => std::future::pending().await,
    }
}
