//! Coordinator-to-subagent messaging and wake/resume lifecycle.

use super::{
    LiveAgentEnv, ResumableChildSession, SubagentManager, SubagentPersistencePolicy,
    SubagentStatusLabel, SubagentTaskSpec,
    child::{PreparedChildStartMode, ResumeChildLaunch},
    events::child_session_id_for_agent,
    protocol::{SendSubagentMessageOutcome, SendSubagentMessageOutput, SubagentMessageDelivery},
    spec::validate_task_max_model_turns,
};
use crate::{InteractivePrimaryModel, LoadedSession, RuntimeError, RuntimeModelRole};
use merry_core::SubagentId;
use merry_llm::ReasoningEffort;
use std::sync::Arc;

/// Maximum queued follow-up messages buffered per active child before reporting `Saturated`.
const MAX_PENDING_FOLLOW_UPS: usize = 16;

/// Delivery options for [`SubagentManager::send_message_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendSubagentMessageOptions {
    /// Whether to steer at the next safe checkpoint (front of queue) or append.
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

impl SubagentManager {
    /// Sends a follow-up message directly to a subagent session (used by TUI Takeover).
    ///
    /// If the subagent is currently running or queued, the message is queued and
    /// executes after the current turn settles. If the subagent has reached a
    /// terminal state with a retained runtime, a new turn is launched on that
    /// same child session.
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

    /// Sends a follow-up instruction to a running child or wakes a terminal
    /// child with its retained transcript and `agent_id`, returning a typed,
    /// non-ambiguous delivery outcome.
    pub async fn send_message_with_options(
        &self,
        agent_id: &SubagentId,
        message: String,
        options: SendSubagentMessageOptions,
    ) -> Result<SendSubagentMessageOutput, RuntimeError> {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err(RuntimeError::InvalidSubagentSelection {
                operation: "send_subagent_message",
            });
        }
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
            validate_task_max_model_turns(extra_turns, 1, self.max_model_turns()).map_err(
                |_| RuntimeError::InvalidSubagentSelection {
                    operation: "send_subagent_message",
                },
            )?;
        }

        let message = trimmed.to_owned();
        let mut hot_wake: Option<(ResumeChildLaunch, bool, Option<ReasoningEffort>, u64)> = None;
        let mut rehydrate_candidate = None;
        let outcome = {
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
                if agent.pending_follow_ups.len() >= MAX_PENDING_FOLLOW_UPS {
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
                let position = match options.delivery {
                    SubagentMessageDelivery::Steer => {
                        agent.pending_follow_ups.push_front(message.clone());
                        0
                    }
                    SubagentMessageDelivery::Queue => {
                        let pos = agent.pending_follow_ups.len();
                        agent.pending_follow_ups.push_back(message.clone());
                        pos
                    }
                };
                if let Some(extra_turns) = options.extra_model_turns {
                    agent.resume_turn_override = Some(extra_turns);
                }
                let _ = agent
                    .event_tx
                    .send(merry_core::RuntimeEvent::QueuedInputAccepted {
                        inputs: vec![merry_core::QueuedInputView {
                            id: 0,
                            text: message.clone(),
                            position,
                        }],
                    });
                (
                    SendSubagentMessageOutcome::Accepted,
                    agent.status.clone(),
                    match options.delivery {
                        SubagentMessageDelivery::Steer => {
                            "steering message accepted for next safe checkpoint".to_owned()
                        }
                        SubagentMessageDelivery::Queue => {
                            "follow-up message queued after current turn".to_owned()
                        }
                    },
                )
            } else if let (Some(runtime), Some(generation_config)) =
                (agent.runtime.clone(), agent.generation_config.clone())
            {
                let previous_status = agent.status.clone();
                let token = self.inner.session_token.child_token();
                agent.cancellation_token = token.clone();
                agent.run_epoch = agent.run_epoch.saturating_add(1);
                let run_epoch = agent.run_epoch;
                agent.status = SubagentStatusLabel::Running;
                agent.summary = "handling follow-up".to_owned();
                agent.diagnostics = None;
                agent.completion_notification_acknowledged = false;
                let wake_task = apply_wake_turn_budget(
                    agent.task.clone(),
                    &previous_status,
                    options.extra_model_turns,
                    self.max_model_turns(),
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
                        runtime,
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
                    format!("woke subagent {agent_id} with its retained transcript and context"),
                )
            } else if agent.task.persistence() != SubagentPersistencePolicy::Ephemeral
                && self.attached_child_session_store().is_some()
            {
                // Restored from parent session resume: claim the Running state
                // and install a fresh cancellation token BEFORE dropping the lock
                // so concurrent cancel()/shutdown() immediately cancels this wake
                // and concurrent wake calls queue cleanly instead of double-spawning.
                let previous_state = (
                    agent.status.clone(),
                    agent.summary.clone(),
                    agent.diagnostics.clone(),
                    agent.completion_notification_acknowledged,
                    agent.run_epoch,
                    agent.cancellation_token.clone(),
                );
                let token = self.inner.session_token.child_token();
                agent.cancellation_token = token.clone();
                agent.run_epoch = agent.run_epoch.saturating_add(1);
                let run_epoch = agent.run_epoch;
                agent.status = SubagentStatusLabel::Running;
                agent.summary = "waking persisted subagent".to_owned();
                agent.diagnostics = None;
                agent.completion_notification_acknowledged = false;

                let wake_task = apply_wake_turn_budget(
                    agent.task.clone(),
                    &previous_state.0,
                    options.extra_model_turns,
                    self.max_model_turns(),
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
                let message = if agent.task.persistence() == SubagentPersistencePolicy::Ephemeral {
                    format!(
                        "subagent {agent_id} used persistence=\"ephemeral\" and has no saved child journal to cold-wake after session restart"
                    )
                } else {
                    format!("subagent {agent_id} never started a child runtime and cannot be woken")
                };
                return Ok(SendSubagentMessageOutput {
                    agent_id: agent_id.clone(),
                    outcome: SendSubagentMessageOutcome::NotFoundOrNotOwned,
                    status: Some(agent.status.clone()),
                    wait_result: None,
                    message,
                });
            }
        };

        let mut outcome = outcome;
        if let Some((mut launch, inherits_primary, pinned_effort, synced_epoch)) = hot_wake {
            let mut synced_epoch_update = None;
            if let Some(live_env) = self.live_env().await
                && live_env.settings_epoch != synced_epoch
            {
                sync_hot_child_live_settings(
                    &mut launch,
                    inherits_primary,
                    pinned_effort.as_ref(),
                    &live_env,
                )
                .await;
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
            let restore_if_still_claimed = |state: &mut super::manager::SubagentManagerState| {
                if let Some(agent) = state.agents.get_mut(agent_id)
                    && agent.status == SubagentStatusLabel::Running
                    && agent.run_epoch == run_epoch
                    && !token.is_cancelled()
                    && !self.inner.session_token.is_cancelled()
                {
                    agent.status = previous_state.0;
                    agent.summary = previous_state.1;
                    agent.diagnostics = previous_state.2;
                    agent.completion_notification_acknowledged = previous_state.3;
                    agent.run_epoch = previous_state.4;
                    agent.cancellation_token = previous_state.5;
                }
            };
            let wake_task = match self.intersect_with_parent_capabilities(wake_task) {
                Ok(task) => task,
                Err(error) => {
                    let mut state = self.inner.state.lock().await;
                    restore_if_still_claimed(&mut state);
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
                .build_child_runtime_prepared(agent_id, wake_task, task_anchor, loaded_session)
                .await
            {
                Ok(prepared) => prepared,
                Err(error) => {
                    let mut state = self.inner.state.lock().await;
                    restore_if_still_claimed(&mut state);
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
                if self.inner.session_token.is_cancelled() {
                    outcome = (
                        SendSubagentMessageOutcome::SessionClosing,
                        SubagentStatusLabel::Cancelled,
                        "parent session closed while waking persisted subagent".to_owned(),
                    );
                } else {
                    let mut state = self.inner.state.lock().await;
                    let to_start = self.reserve_queued_starts_locked(&mut state);
                    drop(state);
                    self.start_reserved_children(to_start).await;
                    outcome.1 = SubagentStatusLabel::Cancelled;
                }
            }
        }

        Ok(SendSubagentMessageOutput {
            agent_id: agent_id.clone(),
            outcome: outcome.0,
            status: Some(outcome.1),
            wait_result: None,
            message: outcome.2,
        })
    }
}

fn apply_wake_turn_budget(
    task: SubagentTaskSpec,
    previous_status: &SubagentStatusLabel,
    extra_model_turns: Option<u32>,
    default_max_model_turns: u32,
) -> SubagentTaskSpec {
    if let Some(turns) = extra_model_turns {
        return task
            .with_max_model_turns_unchecked(turns)
            .with_max_model_turns_explicit(true);
    }
    if !task.max_model_turns_is_explicit() {
        return task;
    }
    if *previous_status == SubagentStatusLabel::Blocked {
        return task
            .with_max_model_turns_unchecked(default_max_model_turns)
            .with_max_model_turns_explicit(false);
    }
    task
}

/// Synchronizes live parent model, context-window, and compaction settings onto
/// an idle retained child runtime before launching its next turn (zero race,
/// tool list and order remain untouched for prompt/KV cache stability).
async fn sync_hot_child_live_settings(
    launch: &mut ResumeChildLaunch,
    inherits_parent_primary_model: bool,
    pinned_reasoning_effort: Option<&ReasoningEffort>,
    parent_env: &LiveAgentEnv,
) {
    if inherits_parent_primary_model {
        launch
            .runtime
            .update_interactive_role_model(
                RuntimeModelRole::Primary,
                Some(InteractivePrimaryModel {
                    provider: Arc::clone(&parent_env.primary_provider),
                    model: parent_env.primary_model.clone(),
                    retry_policy: parent_env.primary_retry_policy,
                    reasoning_effort: None,
                    catalog_context_window: parent_env.primary_catalog_context_window,
                }),
            )
            .await;
        launch
            .runtime
            .update_interactive_context_window_tokens(parent_env.primary_context_window)
            .await;
        let mut synced_generation = parent_env.primary_generation_config.clone();
        if let Some(effort) = pinned_reasoning_effort.or_else(|| launch.task.reasoning_effort()) {
            synced_generation = synced_generation.with_reasoning_effort(Some(effort.clone()));
        }
        launch
            .runtime
            .update_interactive_generation_config(synced_generation.clone());
        launch.generation_config = synced_generation;
    }

    if let Some(compaction) = parent_env.automatic_compaction.clone() {
        launch
            .runtime
            .update_interactive_automatic_compaction(compaction)
            .await;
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
        let model = snapshot.as_ref().map(|snap| InteractivePrimaryModel {
            provider: Arc::clone(&snap.provider),
            model: snap.model.clone(),
            retry_policy: snap.retry_policy,
            reasoning_effort: snap.reasoning_effort.clone(),
            catalog_context_window: None,
        });
        launch
            .runtime
            .update_interactive_role_model(role, model)
            .await;
    }
}
