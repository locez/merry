//! Coordinator-to-subagent messaging (`Steer` / `Queue` / `Interrupt`) and wake/resume lifecycle.

use super::{
    LiveAgentEnv, ResumableChildSession, SubagentManager, SubagentPersistencePolicy,
    SubagentStatusLabel, SubagentStatusView, SubagentTaskSpec,
    child::{ChildLoopLaunch, ChildSlotSource, ChildSpawnPayload, PreparedChildBuild},
    events::child_session_id_for_agent,
    manager::{ActiveChildRun, ChildRunState, ManagedSubagent},
    protocol::{SendSubagentMessageOutcome, SendSubagentMessageOutput, SubagentMessageDelivery},
    slot_pool::{ClaimedWakePermit, LentTreeSlotPermit},
    spec::validate_task_max_model_turns,
};
use crate::{
    AgentError, AgentModelSelection, AgentSettingsUpdate, LoadedSession, RuntimeError,
    RuntimeModelRole, TaskAnchor, UserMessageInput,
};
use merry_core::{SubagentId, SubagentTaskId};
use merry_llm::ReasoningEffort;
use std::{collections::VecDeque, sync::Arc};
use tokio_util::sync::CancellationToken;

/// Maximum queued follow-up messages buffered before an active run mounts before reporting `Saturated`.
const MAX_PENDING_FOLLOW_UPS: usize = 16;
/// Bounded wait budget for a `Draining` / closing child supervisor to finish teardown
/// (covers `5s` child journal flush + `2s` usage rollup + slack).
const DRAIN_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Delivery options for [`SubagentManager::send_message_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendSubagentMessageOptions {
    /// Delivery policy when the child is active (`Steer`, `Queue`, or `Interrupt`).
    pub delivery: SubagentMessageDelivery,
    /// Optional additional/override turn budget when waking a terminal child.
    pub extra_model_turns: Option<u32>,
}

impl Default for SendSubagentMessageOptions {
    fn default() -> Self {
        Self {
            delivery: SubagentMessageDelivery::Steer,
            extra_model_turns: None,
        }
    }
}

/// Saved pre-wake snapshot restored if cold-wake construction fails before commit.
struct ColdWakeRollbackState {
    status: SubagentStatusLabel,
    summary: String,
    result: Option<super::SubagentResultView>,
    diagnostics: Option<merry_core::ErrorInfo>,
    completion_notification_acknowledged: bool,
    run_epoch: u64,
    cancellation_token: CancellationToken,
}

struct ColdWakeDispatch {
    task_id: SubagentTaskId,
    run_epoch: u64,
    token: CancellationToken,
    wake_task: SubagentTaskSpec,
    task_anchor: TaskAnchor,
    previous_state: ColdWakeRollbackState,
    claimed_permit: Option<ClaimedWakePermit>,
}

enum MessageDispatch {
    Immediate(SendSubagentMessageOutput),
    DrainingWait(SubagentStatusLabel, u64),
    LiveDelivery(ActiveChildRun, SubagentStatusLabel, u64),
    HotWake(
        Box<ChildLoopLaunch>,
        Option<ClaimedWakePermit>,
        bool,
        Option<ReasoningEffort>,
        u64,
    ),
    ColdWake(Box<ColdWakeDispatch>),
}

fn send_output(
    agent_id: &SubagentId,
    outcome: SendSubagentMessageOutcome,
    status: Option<SubagentStatusLabel>,
    message: impl Into<String>,
) -> SendSubagentMessageOutput {
    SendSubagentMessageOutput {
        agent_id: agent_id.clone(),
        outcome,
        status,
        wait_result: None,
        message: message.into(),
    }
}

impl SubagentManager {
    /// Sends a follow-up message directly to a subagent session (used by TUI Takeover).
    pub async fn send_message(
        &self,
        agent_id: &SubagentId,
        message: String,
    ) -> Result<(), RuntimeError> {
        let output = self
            .send_message_with_options(agent_id, message, SendSubagentMessageOptions::default())
            .await?;
        match output.outcome {
            SendSubagentMessageOutcome::Accepted | SendSubagentMessageOutcome::Woken => Ok(()),
            SendSubagentMessageOutcome::NotFoundOrNotOwned
            | SendSubagentMessageOutcome::Saturated
            | SendSubagentMessageOutcome::SessionClosing => {
                Err(RuntimeError::InvalidSubagentSelection {
                    operation: "send_subagent_message",
                })
            }
        }
    }

    /// Sends a live `Steer` / `Queue` / `Interrupt` instruction to a running child,
    /// buffers for a queued child, or wakes a terminal child with its retained
    /// transcript and `agent_id`.
    pub async fn send_message_with_options(
        &self,
        agent_id: &SubagentId,
        message: String,
        options: SendSubagentMessageOptions,
    ) -> Result<SendSubagentMessageOutput, RuntimeError> {
        let (output, leftover) = self
            .send_message_with_options_and_lent_permit(agent_id, message, options, None)
            .await?;
        debug_assert!(leftover.is_none());
        Ok(output)
    }

    pub(super) async fn send_message_with_options_and_lent_permit(
        &self,
        agent_id: &SubagentId,
        message: String,
        options: SendSubagentMessageOptions,
        mut lent_permit: Option<LentTreeSlotPermit>,
    ) -> Result<(SendSubagentMessageOutput, Option<LentTreeSlotPermit>), RuntimeError> {
        let validated = UserMessageInput::text_only(message.trim()).map_err(|_| {
            RuntimeError::InvalidSubagentSelection {
                operation: "send_subagent_message",
            }
        })?;
        if self.inner.session_token.is_cancelled() {
            return Ok((
                send_output(
                    agent_id,
                    SendSubagentMessageOutcome::SessionClosing,
                    None,
                    "parent session is closing; subagent cannot accept new messages",
                ),
                lent_permit,
            ));
        }
        if let Some(extra_turns) = options.extra_model_turns {
            validate_task_max_model_turns(Some(extra_turns), 1, self.max_model_turns()).map_err(
                |_| RuntimeError::InvalidSubagentSelection {
                    operation: "send_subagent_message",
                },
            )?;
        }

        let message = validated.text().to_owned();
        // Loop at most twice: if the child is `Draining` or an `Active` run closed
        // (`Err(AgentError::RunClosed)`), wait for teardown to commit terminal state
        // and retry once to land cleanly on hot-wake.
        for attempt in 0..2 {
            let dispatch = {
                // Canonical lock order (`completion_notifications` then `state`) so hot/cold
                // wake can atomically clear stale unread notifications from the prior epoch.
                let mut notifications = self.inner.completion_notifications.lock().await;
                let mut state = self.inner.state.lock().await;
                let Some(agent) = state.agents.get_mut(agent_id) else {
                    let message =
                        super::tree_control::descendant_guidance_hint(&state.agents, agent_id)
                            .unwrap_or_else(|| format!("unknown subagent id: {agent_id}"));
                    return Ok((
                        send_output(
                            agent_id,
                            SendSubagentMessageOutcome::NotFoundOrNotOwned,
                            None,
                            message,
                        ),
                        lent_permit,
                    ));
                };
                if !agent.status.is_terminal() {
                    match &agent.run_state {
                        ChildRunState::Active(active_run) => MessageDispatch::LiveDelivery(
                            active_run.clone(),
                            agent.status.clone(),
                            agent.run_epoch,
                        ),
                        ChildRunState::Draining | ChildRunState::CommittingTerminal => {
                            MessageDispatch::DrainingWait(agent.status.clone(), agent.run_epoch)
                        }
                        ChildRunState::PendingStart => {
                            if agent.pending_queued_messages.len() >= MAX_PENDING_FOLLOW_UPS {
                                MessageDispatch::Immediate(send_output(
                                    agent_id,
                                    SendSubagentMessageOutcome::Saturated,
                                    Some(agent.status.clone()),
                                    format!(
                                        "subagent {agent_id} already has {MAX_PENDING_FOLLOW_UPS} queued messages"
                                    ),
                                ))
                            } else {
                                let insert_at = match options.delivery {
                                    SubagentMessageDelivery::Queue => {
                                        agent.pending_queued_messages.len()
                                    }
                                    SubagentMessageDelivery::Steer
                                    | SubagentMessageDelivery::Interrupt => agent
                                        .pending_queued_messages
                                        .iter()
                                        .position(|(d, _)| *d == SubagentMessageDelivery::Queue)
                                        .unwrap_or(agent.pending_queued_messages.len()),
                                };
                                agent
                                    .pending_queued_messages
                                    .insert(insert_at, (options.delivery, message.clone()));
                                MessageDispatch::Immediate(send_output(
                                    agent_id,
                                    SendSubagentMessageOutcome::Accepted,
                                    Some(agent.status.clone()),
                                    delivery_accepted_message(options.delivery),
                                ))
                            }
                        }
                    }
                } else if let (Some(child_agent), Some(generation_config)) =
                    (agent.agent.clone(), agent.generation_config.clone())
                {
                    let (run_epoch, token, wake_task) = self.claim_wake_epoch_locked(
                        &mut notifications,
                        agent,
                        "handling follow-up",
                        options.extra_model_turns,
                    );
                    agent.emit_wake_input_accepted(message.clone());
                    let claimed_permit =
                        lent_permit.take().map(ClaimedWakePermit::Lent).or_else(|| {
                            self.inner
                                .tree_slot_pool
                                .try_acquire_tree()
                                .map(ClaimedWakePermit::Fresh)
                        });
                    MessageDispatch::HotWake(
                        Box::new(ChildLoopLaunch {
                            agent_id: agent_id.clone(),
                            task_id: agent.task_id.clone(),
                            run_epoch,
                            task: wake_task,
                            prompt: message.clone(),
                            token,
                            agent: child_agent,
                            generation_config,
                            activity_hub: self.attached_activity_hub(),
                            event_tx: agent.event_tx.clone(),
                            slot_controller: None,
                            reported_usage_baseline: agent.usage,
                        }),
                        claimed_permit,
                        agent.inherits_parent_primary_model,
                        agent.pinned_reasoning_effort.clone(),
                        agent.synced_parent_settings_epoch,
                    )
                } else if agent.task.persistence() != SubagentPersistencePolicy::Ephemeral
                    && self.attached_child_session_store().is_some()
                {
                    let previous_state = ColdWakeRollbackState {
                        status: agent.status.clone(),
                        summary: agent.summary.clone(),
                        result: agent.result.clone(),
                        diagnostics: agent.diagnostics.clone(),
                        completion_notification_acknowledged: agent
                            .completion_notification_acknowledged,
                        run_epoch: agent.run_epoch,
                        cancellation_token: agent.cancellation_token.clone(),
                    };
                    let (run_epoch, token, wake_task) = self.claim_wake_epoch_locked(
                        &mut notifications,
                        agent,
                        "waking persisted subagent",
                        options.extra_model_turns,
                    );
                    let claimed_permit =
                        lent_permit.take().map(ClaimedWakePermit::Lent).or_else(|| {
                            self.inner
                                .tree_slot_pool
                                .try_acquire_tree()
                                .map(ClaimedWakePermit::Fresh)
                        });
                    MessageDispatch::ColdWake(Box::new(ColdWakeDispatch {
                        task_id: agent.task_id.clone(),
                        run_epoch,
                        token,
                        wake_task,
                        task_anchor: agent.task_anchor.clone(),
                        previous_state,
                        claimed_permit,
                    }))
                } else {
                    let msg = if agent.task.persistence() == SubagentPersistencePolicy::Ephemeral {
                        format!(
                            "subagent {agent_id} used persistence=\"ephemeral\" and has no saved child journal to cold-wake after session restart"
                        )
                    } else {
                        format!(
                            "subagent {agent_id} never started a child agent and cannot be woken"
                        )
                    };
                    MessageDispatch::Immediate(send_output(
                        agent_id,
                        SendSubagentMessageOutcome::NotFoundOrNotOwned,
                        Some(agent.status.clone()),
                        msg,
                    ))
                }
            };

            match dispatch {
                MessageDispatch::Immediate(output) => return Ok((output, lent_permit)),
                MessageDispatch::DrainingWait(status, observed_epoch) => {
                    if attempt == 0
                        && self
                            .wait_for_child_drain(agent_id, observed_epoch, None)
                            .await
                    {
                        continue;
                    }
                    return Ok((
                        send_output(
                            agent_id,
                            SendSubagentMessageOutcome::SessionClosing,
                            Some(status),
                            "child agent run closed before message was delivered",
                        ),
                        lent_permit,
                    ));
                }
                MessageDispatch::LiveDelivery(active_run, status, run_epoch) => {
                    match active_run.deliver(options.delivery, &message).await {
                        Ok(()) => {
                            return Ok((
                                send_output(
                                    agent_id,
                                    SendSubagentMessageOutcome::Accepted,
                                    Some(status),
                                    delivery_accepted_message(options.delivery),
                                ),
                                lent_permit,
                            ));
                        }
                        Err(AgentError::RunClosed)
                            if attempt == 0
                                && self
                                    .wait_for_child_drain(
                                        agent_id,
                                        run_epoch,
                                        Some(active_run.segment_id),
                                    )
                                    .await =>
                        {
                            continue;
                        }
                        Err(_) => {
                            return Ok((
                                send_output(
                                    agent_id,
                                    SendSubagentMessageOutcome::SessionClosing,
                                    Some(status),
                                    "child agent run closed before message was delivered",
                                ),
                                lent_permit,
                            ));
                        }
                    }
                }
                MessageDispatch::HotWake(
                    mut launch,
                    claimed_permit,
                    inherits_primary,
                    pinned_effort,
                    synced_epoch,
                ) => {
                    let mut synced_epoch_update = None;
                    let mut synced_model_update = None;
                    if let Some(live_env) = self.live_env().await
                        && live_env.settings_epoch != synced_epoch
                        && sync_hot_child_live_settings(
                            &mut launch,
                            inherits_primary,
                            pinned_effort.as_ref(),
                            &live_env,
                        )
                        .await
                    {
                        synced_epoch_update = Some(live_env.settings_epoch);
                        if inherits_primary {
                            synced_model_update = Some((
                                live_env.primary_model.clone(),
                                live_env.effective_primary_context_window(),
                            ));
                        }
                    }
                    let (spawned, returned_lent) = self
                        .commit_and_spawn_child(ChildSpawnPayload::HotResume {
                            launch,
                            claimed_permit,
                            synced_epoch_update,
                            synced_model_update,
                        })
                        .await;
                    return Ok((
                        self.wake_outcome(
                            agent_id,
                            spawned,
                            format!(
                                "woke subagent {agent_id} with its retained transcript and context"
                            ),
                            "parent session closed while waking subagent",
                        ),
                        returned_lent.or(lent_permit),
                    ));
                }
                MessageDispatch::ColdWake(cold) => {
                    let ColdWakeDispatch {
                        task_id,
                        run_epoch,
                        token,
                        wake_task,
                        task_anchor,
                        previous_state,
                        claimed_permit,
                    } = *cold;
                    let prepared = match self
                        .prepare_cold_wake(agent_id, wake_task, task_anchor)
                        .await
                    {
                        Ok(prepared) => prepared,
                        Err(error) => {
                            self.rollback_cold_wake_claim(
                                agent_id,
                                run_epoch,
                                &token,
                                previous_state,
                            )
                            .await;
                            // Dropping `ClaimedWakePermit::Lent` yields temporarily (never
                            // deducting `shrink_debt`); dropping `Fresh` permanently releases.
                            drop(claimed_permit);
                            drop(lent_permit);
                            return Err(error);
                        }
                    };
                    let (spawned, returned_lent) = self
                        .commit_and_spawn_child(ChildSpawnPayload::Prepared {
                            agent_id: agent_id.clone(),
                            task_id,
                            run_epoch,
                            token,
                            prepared: Box::new(prepared),
                            cold_wake_prompt: Some(message),
                            slot_source: ChildSlotSource::Wake(claimed_permit),
                        })
                        .await;
                    if !spawned {
                        self.mark_cancelled_and_schedule(agent_id, run_epoch).await;
                    }
                    return Ok((
                        self.wake_outcome(
                            agent_id,
                            spawned,
                            format!(
                                "woke persisted subagent {agent_id} from its saved child journal"
                            ),
                            "parent session closed while waking persisted subagent",
                        ),
                        returned_lent.or(lent_permit),
                    ));
                }
            }
        }

        unreachable!("messaging loop exits within two attempts")
    }

    async fn prepare_cold_wake(
        &self,
        agent_id: &SubagentId,
        wake_task: SubagentTaskSpec,
        task_anchor: TaskAnchor,
    ) -> Result<PreparedChildBuild, RuntimeError> {
        let wake_task = self
            .intersect_with_parent_capabilities(wake_task)
            .map_err(|error| RuntimeError::ChildRuntimeBuild {
                message: error.to_string(),
            })?;
        let child_session_id = child_session_id_for_agent(agent_id);
        let loaded_session = match self.attached_child_session_store().as_ref() {
            Some(store) => LoadedSession::load(store.as_ref(), &child_session_id)
                .await
                .ok()
                .map(ResumableChildSession::new),
            None => None,
        };
        self.build_child_agent_prepared(agent_id, wake_task, task_anchor, loaded_session)
            .await
    }

    fn claim_wake_epoch_locked(
        &self,
        notifications: &mut VecDeque<(u64, SubagentStatusView)>,
        agent: &mut ManagedSubagent,
        summary: &str,
        extra_model_turns: Option<u32>,
    ) -> (u64, CancellationToken, SubagentTaskSpec) {
        notifications.retain(|(_, status)| status.agent_id != agent.agent_id);
        let previous_status = agent.status.clone();
        let previous_diagnostic = agent.diagnostics.take();
        let token = self.inner.session_token.child_token();
        agent.cancellation_token = token.clone();
        agent.run_epoch = agent.run_epoch.saturating_add(1);
        agent.run_state = ChildRunState::PendingStart;
        agent.active_guard = Some(Arc::new(
            self.inner.tree_slot_pool.reserve_active_for_wake(),
        ));
        agent.status = SubagentStatusLabel::Running;
        agent.summary = summary.to_owned();
        agent.result = None;
        agent.completion_notification_acknowledged = false;
        let default_wake_turns = self
            .inner
            .factory
            .default_role_max_model_turns(agent.task.role())
            .or_else(|| self.max_model_turns());
        let wake_task = apply_wake_turn_budget(
            agent.task.clone(),
            &previous_status,
            previous_diagnostic.as_ref().map(|d| d.code()),
            extra_model_turns,
            default_wake_turns,
        );
        (agent.run_epoch, token, wake_task)
    }

    fn wake_outcome(
        &self,
        agent_id: &SubagentId,
        spawned: bool,
        ok_message: String,
        closing_message: &str,
    ) -> SendSubagentMessageOutput {
        let (outcome, status, msg) = if spawned {
            (
                SendSubagentMessageOutcome::Woken,
                SubagentStatusLabel::Running,
                ok_message,
            )
        } else if self.inner.session_token.is_cancelled() {
            (
                SendSubagentMessageOutcome::SessionClosing,
                SubagentStatusLabel::Cancelled,
                closing_message.to_owned(),
            )
        } else {
            (
                SendSubagentMessageOutcome::Woken,
                SubagentStatusLabel::Cancelled,
                ok_message,
            )
        };
        send_output(agent_id, outcome, Some(status), msg)
    }

    async fn rollback_cold_wake_claim(
        &self,
        agent_id: &SubagentId,
        run_epoch: u64,
        token: &CancellationToken,
        previous_state: ColdWakeRollbackState,
    ) {
        let restored = {
            let mut state = self.inner.state.lock().await;
            if let Some(agent) = state.agents.get_mut(agent_id)
                && agent.status == SubagentStatusLabel::Running
                && agent.run_epoch == run_epoch
                && !token.is_cancelled()
                && !self.inner.session_token.is_cancelled()
            {
                agent.run_state = ChildRunState::PendingStart;
                agent.active_guard = None;
                agent.pending_queued_messages.clear();
                agent.status = previous_state.status;
                agent.summary = previous_state.summary;
                agent.result = previous_state.result;
                agent.diagnostics = previous_state.diagnostics;
                agent.completion_notification_acknowledged =
                    previous_state.completion_notification_acknowledged;
                agent.run_epoch = previous_state.run_epoch;
                agent.cancellation_token = previous_state.cancellation_token;
                true
            } else {
                false
            }
        };
        if restored {
            self.notify_tree_settle();
            self.inner.completion_notify.notify_waiters();
            self.inner.notify.notify_waiters();
        }
    }

    /// Waits up to [`DRAIN_WAIT_TIMEOUT`] for `agent_id`'s `observed_epoch` to settle into
    /// terminal status, advance to a newer epoch, or mount a newer continuation segment,
    /// ignoring spurious sibling wakeups.
    async fn wait_for_child_drain(
        &self,
        agent_id: &SubagentId,
        observed_epoch: u64,
        observed_segment: Option<u64>,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + DRAIN_WAIT_TIMEOUT;
        loop {
            if self.inner.session_token.is_cancelled() {
                return false;
            }
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let settled = {
                let state = self.inner.state.lock().await;
                state.agents.get(agent_id).is_none_or(|a| {
                    a.status.is_terminal()
                        || a.run_epoch != observed_epoch
                        || matches!(a.run_state, ChildRunState::PendingStart)
                        || matches!(
                            &a.run_state,
                            ChildRunState::Active(active)
                                if observed_segment.is_some_and(|seg| active.segment_id != seg)
                        )
                })
            };
            if settled {
                return !self.inner.session_token.is_cancelled();
            }
            tokio::select! {
                biased;
                () = self.inner.session_token.cancelled() => return false,
                res = tokio::time::timeout_at(deadline, notified.as_mut()) => {
                    if res.is_err() {
                        return false;
                    }
                }
            }
        }
    }
}

fn delivery_accepted_message(delivery: SubagentMessageDelivery) -> &'static str {
    match delivery {
        SubagentMessageDelivery::Steer => "steering message accepted for next safe checkpoint",
        SubagentMessageDelivery::Queue => "follow-up message queued after current turn",
        SubagentMessageDelivery::Interrupt => "interrupt redirect delivered to active child run",
    }
}

fn apply_wake_turn_budget(
    task: SubagentTaskSpec,
    previous_status: &SubagentStatusLabel,
    previous_diagnostic_code: Option<&str>,
    extra_model_turns: Option<u32>,
    default_max_model_turns: Option<u32>,
) -> SubagentTaskSpec {
    if let Some(turns) = extra_model_turns {
        return task
            .with_max_model_turns_unchecked(Some(turns))
            .with_max_model_turns_explicit(true);
    }
    if !task.max_model_turns_is_explicit() {
        return task;
    }
    if *previous_status == SubagentStatusLabel::Blocked
        && previous_diagnostic_code == Some("subagent_max_model_turns_reached")
    {
        return task
            .with_max_model_turns_unchecked(default_max_model_turns)
            .with_max_model_turns_explicit(false);
    }
    task
}

/// Synchronizes live parent model, context-window, and compaction settings onto
/// an idle retained child [`crate::Agent`] via [`crate::Agent::apply_settings`]
/// before launching its next turn (zero race, tool list and order remain untouched).
async fn sync_hot_child_live_settings(
    launch: &mut ChildLoopLaunch,
    inherits_parent_primary_model: bool,
    pinned_reasoning_effort: Option<&ReasoningEffort>,
    parent_env: &LiveAgentEnv,
) -> bool {
    let mut update = AgentSettingsUpdate::default();
    if inherits_parent_primary_model {
        update = update
            .with_primary_model(
                AgentModelSelection::new(
                    Arc::clone(&parent_env.primary_provider),
                    parent_env.primary_model.clone(),
                    parent_env.primary_retry_policy,
                )
                .with_catalog_context_window(parent_env.primary_catalog_context_window),
            )
            .with_context_window_tokens(parent_env.primary_context_window);
        let mut synced_generation = parent_env.primary_generation_config.clone();
        if let Some(effort) = pinned_reasoning_effort.or_else(|| launch.task.reasoning_effort()) {
            synced_generation = synced_generation.with_reasoning_effort(Some(effort.clone()));
        }
        update = update.with_generation_config(synced_generation.clone());
        launch.generation_config = synced_generation;
    }
    if let Some(compaction) = parent_env.automatic_compaction.clone() {
        update = update.with_automatic_compaction(compaction);
    }
    for (role, snapshot) in [
        (
            RuntimeModelRole::ContextCompaction,
            &parent_env.compaction_role,
        ),
        (
            RuntimeModelRole::ApprovalReview,
            &parent_env.approval_review_role,
        ),
    ] {
        let model = snapshot.as_ref().map(|snap| {
            AgentModelSelection::new(
                Arc::clone(&snap.provider),
                snap.model.clone(),
                snap.retry_policy,
            )
            .with_reasoning_effort(snap.reasoning_effort.clone())
        });
        update = update.with_role_model(role, model);
    }
    launch.agent.apply_settings(update).await.is_ok()
}
