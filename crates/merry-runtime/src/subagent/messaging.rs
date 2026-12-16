//! Coordinator-to-subagent messaging (`Steer` / `Queue` / `Interrupt`) and wake/resume lifecycle.

use super::{
    LiveAgentEnv, ResumableChildSession, SubagentManager, SubagentPersistencePolicy,
    SubagentStatusLabel, SubagentTaskSpec,
    child::{PreparedChildStartMode, ResumeChildLaunch},
    events::child_session_id_for_agent,
    manager::ChildRunState,
    protocol::{SendSubagentMessageOutcome, SendSubagentMessageOutput, SubagentMessageDelivery},
    spec::validate_task_max_model_turns,
};
use crate::{
    AgentError, AgentModelSelection, AgentSettingsUpdate, InterruptReason, LoadedSession,
    RuntimeError, RuntimeModelRole, UserMessageInput,
};
use merry_core::SubagentId;
use merry_llm::ReasoningEffort;
use std::sync::Arc;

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
    cancellation_token: tokio_util::sync::CancellationToken,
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
        let validated = UserMessageInput::text_only(message.trim()).map_err(|_| {
            RuntimeError::InvalidSubagentSelection {
                operation: "send_subagent_message",
            }
        })?;
        if self.inner.session_token.is_cancelled() {
            return Ok(SendSubagentMessageOutput {
                agent_id: agent_id.clone(),
                outcome: SendSubagentMessageOutcome::SessionClosing,
                status: None,
                wait_result: None,
                message: "parent session is closing; subagent cannot accept new messages"
                    .to_owned(),
            });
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
            let mut live_delivery = None;
            let mut draining_wait = None;
            let mut hot_wake: Option<(ResumeChildLaunch, bool, Option<ReasoningEffort>, u64)> =
                None;
            let mut rehydrate_candidate = None;

            let outcome = {
                // Acquire locks in canonical order (`completion_notifications` then `state`)
                // so hot/cold wake can atomically clear stale unread notifications from the
                // previous epoch without deadlocking.
                let mut notifications = self.inner.completion_notifications.lock().await;
                let mut state = self.inner.state.lock().await;
                let Some(agent) = state.agents.get_mut(agent_id) else {
                    return Ok(SendSubagentMessageOutput {
                        agent_id: agent_id.clone(),
                        outcome: SendSubagentMessageOutcome::NotFoundOrNotOwned,
                        status: None,
                        wait_result: None,
                        message: format!("unknown subagent id: {agent_id}"),
                    });
                };
                if !agent.status.is_terminal() {
                    match &agent.run_state {
                        ChildRunState::Active(active_run) => {
                            live_delivery =
                                Some((active_run.clone(), agent.status.clone(), agent.run_epoch));
                            (
                                SendSubagentMessageOutcome::Accepted,
                                agent.status.clone(),
                                delivery_accepted_message(options.delivery),
                            )
                        }
                        ChildRunState::Draining | ChildRunState::CommittingTerminal => {
                            draining_wait = Some((agent.status.clone(), agent.run_epoch));
                            (
                                SendSubagentMessageOutcome::SessionClosing,
                                agent.status.clone(),
                                "child agent run is draining before message could be delivered"
                                    .to_owned(),
                            )
                        }
                        ChildRunState::PendingStart => {
                            if agent.pending_queued_messages.len() >= MAX_PENDING_FOLLOW_UPS {
                                return Ok(SendSubagentMessageOutput {
                                    agent_id: agent_id.clone(),
                                    outcome: SendSubagentMessageOutcome::Saturated,
                                    status: Some(agent.status.clone()),
                                    wait_result: None,
                                    message: format!(
                                        "subagent {agent_id} already has {MAX_PENDING_FOLLOW_UPS} queued messages"
                                    ),
                                });
                            }
                            match options.delivery {
                                SubagentMessageDelivery::Steer
                                | SubagentMessageDelivery::Interrupt => {
                                    let insert_at = agent
                                        .pending_queued_messages
                                        .iter()
                                        .position(|(delivery, _)| {
                                            *delivery == SubagentMessageDelivery::Queue
                                        })
                                        .unwrap_or(agent.pending_queued_messages.len());
                                    agent
                                        .pending_queued_messages
                                        .insert(insert_at, (options.delivery, message.clone()));
                                }
                                SubagentMessageDelivery::Queue => {
                                    agent
                                        .pending_queued_messages
                                        .push_back((options.delivery, message.clone()));
                                }
                            }
                            (
                                SendSubagentMessageOutcome::Accepted,
                                agent.status.clone(),
                                delivery_accepted_message(options.delivery),
                            )
                        }
                    }
                } else if let (Some(child_agent), Some(generation_config)) =
                    (agent.agent.clone(), agent.generation_config.clone())
                {
                    notifications.retain(|status| status.agent_id != *agent_id);
                    let previous_status = agent.status.clone();
                    let previous_diagnostic = agent.diagnostics.take();
                    let token = self.inner.session_token.child_token();
                    agent.cancellation_token = token.clone();
                    agent.run_epoch = agent.run_epoch.saturating_add(1);
                    let run_epoch = agent.run_epoch;
                    agent.run_state = ChildRunState::PendingStart;
                    agent.status = SubagentStatusLabel::Running;
                    agent.summary = "handling follow-up".to_owned();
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
                        options.extra_model_turns,
                        default_wake_turns,
                    );
                    let _ = agent
                        .event_tx
                        .send(merry_core::RuntimeEvent::QueuedInputAccepted {
                            inputs: vec![merry_core::QueuedInputView {
                                id: 0,
                                text: message.clone(),
                                position: 0,
                            }],
                        });
                    hot_wake = Some((
                        ResumeChildLaunch {
                            agent_id: agent_id.clone(),
                            task_id: agent.task_id.clone(),
                            run_epoch,
                            task: wake_task,
                            token,
                            agent: child_agent,
                            generation_config,
                            event_tx: agent.event_tx.clone(),
                            prompt: message.clone(),
                        },
                        agent.inherits_parent_primary_model,
                        agent.pinned_reasoning_effort.clone(),
                        agent.synced_parent_settings_epoch,
                    ));
                    (
                        SendSubagentMessageOutcome::Woken,
                        SubagentStatusLabel::Running,
                        format!(
                            "woke subagent {agent_id} with its retained transcript and context"
                        ),
                    )
                } else if agent.task.persistence() != SubagentPersistencePolicy::Ephemeral
                    && self.attached_child_session_store().is_some()
                {
                    notifications.retain(|status| status.agent_id != *agent_id);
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
                    let token = self.inner.session_token.child_token();
                    agent.cancellation_token = token.clone();
                    agent.run_epoch = agent.run_epoch.saturating_add(1);
                    let run_epoch = agent.run_epoch;
                    agent.run_state = ChildRunState::PendingStart;
                    agent.status = SubagentStatusLabel::Running;
                    agent.summary = "waking persisted subagent".to_owned();
                    agent.result = None;
                    agent.diagnostics = None;
                    agent.completion_notification_acknowledged = false;

                    let default_wake_turns = self
                        .inner
                        .factory
                        .default_role_max_model_turns(agent.task.role())
                        .or_else(|| self.max_model_turns());
                    let wake_task = apply_wake_turn_budget(
                        agent.task.clone(),
                        &previous_state.status,
                        previous_state.diagnostics.as_ref().map(|d| d.code()),
                        options.extra_model_turns,
                        default_wake_turns,
                    );
                    rehydrate_candidate = Some((
                        agent.task_id.clone(),
                        run_epoch,
                        token,
                        wake_task,
                        agent.task_anchor.clone(),
                        previous_state,
                    ));
                    (
                        SendSubagentMessageOutcome::Woken,
                        SubagentStatusLabel::Running,
                        format!("woke persisted subagent {agent_id} from its saved child journal"),
                    )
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
                    return Ok(SendSubagentMessageOutput {
                        agent_id: agent_id.clone(),
                        outcome: SendSubagentMessageOutcome::NotFoundOrNotOwned,
                        status: Some(agent.status.clone()),
                        wait_result: None,
                        message: msg,
                    });
                }
            };

            if let Some((status, observed_epoch)) = draining_wait {
                if attempt == 0
                    && self
                        .wait_for_child_drain(agent_id, observed_epoch, None)
                        .await
                {
                    continue;
                }
                return Ok(SendSubagentMessageOutput {
                    agent_id: agent_id.clone(),
                    outcome: SendSubagentMessageOutcome::SessionClosing,
                    status: Some(status),
                    wait_result: None,
                    message: "child agent run closed before message was delivered".to_owned(),
                });
            }

            if let Some((active_run, status, live_run_epoch)) = live_delivery {
                let live_segment_id = active_run.segment_id;
                let delivered = match options.delivery {
                    SubagentMessageDelivery::Steer => {
                        active_run.input.steer(&message).await.map(|_| ())
                    }
                    SubagentMessageDelivery::Queue => {
                        active_run.input.queue(&message).await.map(|_| ())
                    }
                    SubagentMessageDelivery::Interrupt => {
                        active_run
                            .control
                            .interrupt(InterruptReason::ParentRedirect, Some(validated.clone()))
                            .await
                    }
                };
                match delivered {
                    Ok(()) => {
                        return Ok(SendSubagentMessageOutput {
                            agent_id: agent_id.clone(),
                            outcome: SendSubagentMessageOutcome::Accepted,
                            status: Some(status),
                            wait_result: None,
                            message: outcome.2,
                        });
                    }
                    Err(AgentError::RunClosed)
                        if attempt == 0
                            && self
                                .wait_for_child_drain(
                                    agent_id,
                                    live_run_epoch,
                                    Some(live_segment_id),
                                )
                                .await =>
                    {
                        continue;
                    }
                    Err(_) => {
                        return Ok(SendSubagentMessageOutput {
                            agent_id: agent_id.clone(),
                            outcome: SendSubagentMessageOutcome::SessionClosing,
                            status: Some(status),
                            wait_result: None,
                            message: "child agent run closed before message was delivered"
                                .to_owned(),
                        });
                    }
                }
            }

            let mut outcome = outcome;
            if let Some((mut launch, inherits_primary, pinned_effort, synced_epoch)) = hot_wake {
                let mut synced_epoch_update = None;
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
                }
                if !self.resume_child(launch, synced_epoch_update).await {
                    if self.inner.session_token.is_cancelled() {
                        outcome = (
                            SendSubagentMessageOutcome::SessionClosing,
                            SubagentStatusLabel::Cancelled,
                            "parent session closed while waking subagent".to_owned(),
                        );
                    } else {
                        outcome.1 = SubagentStatusLabel::Cancelled;
                    }
                }
            }

            if let Some((task_id, run_epoch, token, wake_task, task_anchor, previous_state)) =
                rehydrate_candidate
            {
                let wake_task = match self.intersect_with_parent_capabilities(wake_task) {
                    Ok(task) => task,
                    Err(error) => {
                        self.rollback_cold_wake_claim(agent_id, run_epoch, &token, previous_state)
                            .await;
                        return Err(RuntimeError::ChildRuntimeBuild {
                            message: error.to_string(),
                        });
                    }
                };
                let store = self.attached_child_session_store();
                let child_session_id = child_session_id_for_agent(agent_id);
                let loaded_session = match store.as_ref() {
                    Some(store) => LoadedSession::load(store, &child_session_id)
                        .await
                        .ok()
                        .map(ResumableChildSession::new),
                    None => None,
                };
                let prepared = match self
                    .build_child_agent_prepared(agent_id, wake_task, task_anchor, loaded_session)
                    .await
                {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        self.rollback_cold_wake_claim(agent_id, run_epoch, &token, previous_state)
                            .await;
                        return Err(error);
                    }
                };
                let spawned = self
                    .commit_and_spawn_prepared_child(
                        agent_id.clone(),
                        task_id,
                        run_epoch,
                        token,
                        prepared,
                        PreparedChildStartMode::ColdWake { prompt: message },
                    )
                    .await;
                if !spawned {
                    self.mark_cancelled_and_schedule(agent_id, run_epoch).await;
                    if self.inner.session_token.is_cancelled() {
                        outcome = (
                            SendSubagentMessageOutcome::SessionClosing,
                            SubagentStatusLabel::Cancelled,
                            "parent session closed while waking persisted subagent".to_owned(),
                        );
                    } else {
                        outcome.1 = SubagentStatusLabel::Cancelled;
                    }
                }
            }

            return Ok(SendSubagentMessageOutput {
                agent_id: agent_id.clone(),
                outcome: outcome.0,
                status: Some(outcome.1),
                wait_result: None,
                message: outcome.2,
            });
        }

        unreachable!("messaging loop exits within two attempts")
    }

    async fn rollback_cold_wake_claim(
        &self,
        agent_id: &SubagentId,
        run_epoch: u64,
        token: &tokio_util::sync::CancellationToken,
        previous_state: ColdWakeRollbackState,
    ) {
        let (restored, to_start) = {
            let mut state = self.inner.state.lock().await;
            if let Some(agent) = state.agents.get_mut(agent_id)
                && agent.status == SubagentStatusLabel::Running
                && agent.run_epoch == run_epoch
                && !token.is_cancelled()
                && !self.inner.session_token.is_cancelled()
            {
                agent.run_state = ChildRunState::PendingStart;
                agent.pending_queued_messages.clear();
                agent.status = previous_state.status;
                agent.summary = previous_state.summary;
                agent.result = previous_state.result;
                agent.diagnostics = previous_state.diagnostics;
                agent.completion_notification_acknowledged =
                    previous_state.completion_notification_acknowledged;
                agent.run_epoch = previous_state.run_epoch;
                agent.cancellation_token = previous_state.cancellation_token;
                (true, self.reserve_queued_starts_locked(&mut state))
            } else {
                (false, Vec::new())
            }
        };
        if restored {
            self.inner.completion_notify.notify_waiters();
            self.inner.notify.notify_waiters();
            self.start_reserved_children(to_start).await;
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

fn delivery_accepted_message(delivery: SubagentMessageDelivery) -> String {
    match delivery {
        SubagentMessageDelivery::Steer => {
            "steering message accepted for next safe checkpoint".to_owned()
        }
        SubagentMessageDelivery::Queue => "follow-up message queued after current turn".to_owned(),
        SubagentMessageDelivery::Interrupt => {
            "interrupt redirect delivered to active child run".to_owned()
        }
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
    launch: &mut ResumeChildLaunch,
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
