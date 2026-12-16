//! Thin subagent supervisor driving unified [`crate::Agent::start_turn`] runs.

use crate::{
    Agent, AgentRunMessage, InterruptReason, StepContext, StepInput, TaskAnchor, TurnBudget,
    TurnRequest, UserMessageInput,
    subagent::{
        BuiltChildAgent, ChildAgentFactory, ChildAgentInput, ChildWorkspaceScope,
        SubagentActivityHub, SubagentManager, SubagentMessageDelivery, SubagentPersistencePolicy,
        SubagentStatusLabel, SubagentTaskSpec,
        activity::SubagentActivityReducer,
        events::PersistedSubagentRecord,
        manager::{ActiveChildRun, ChildRunState},
        manager_helpers::{ReservedChildStart, ReservedChildStartError, ReservedChildStartOutcome},
    },
};
use merry_core::{ErrorInfo, SubagentId, SubagentTaskId};
use merry_llm::{GenerationConfig, ReasoningEffort};
pub(super) use projection::{ChildLoopProjection, apply_loop_result};
#[cfg(test)]
pub(super) use settle::finish_child_with_status;
pub(super) use settle::publish_terminal_activity_snapshot;
use settle::{finish_start_failure, settle_child_loop_outcome};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

mod projection;
mod settle;

pub(super) struct ChildLoopLaunch {
    pub(super) agent_id: SubagentId,
    pub(super) task_id: SubagentTaskId,
    pub(super) run_epoch: u64,
    pub(super) task: SubagentTaskSpec,
    pub(super) prompt: String,
    pub(super) token: CancellationToken,
    pub(super) agent: Agent,
    pub(super) generation_config: GenerationConfig,
    pub(super) activity_hub: Option<Arc<SubagentActivityHub>>,
    pub(super) event_tx: broadcast::Sender<merry_core::RuntimeEvent>,
}

pub(super) struct ResumeChildLaunch {
    pub(super) agent_id: SubagentId,
    pub(super) task_id: SubagentTaskId,
    pub(super) run_epoch: u64,
    pub(super) task: SubagentTaskSpec,
    pub(super) token: CancellationToken,
    pub(super) agent: Agent,
    pub(super) generation_config: GenerationConfig,
    pub(super) event_tx: broadcast::Sender<merry_core::RuntimeEvent>,
    pub(super) prompt: String,
}

pub(super) struct PreparedChildBuild {
    pub(super) task: SubagentTaskSpec,
    pub(super) agent: Agent,
    pub(super) generation_config: GenerationConfig,
    pub(super) inherits_parent_primary_model: bool,
    pub(super) pinned_reasoning_effort: Option<ReasoningEffort>,
    pub(super) synced_parent_settings_epoch: u64,
    pub(super) activity_hub: Option<Arc<SubagentActivityHub>>,
}

/// Runs synchronous [`ChildAgentFactory::build_child_with_overrides`] on Tokio's
/// blocking pool so handoff file reads and workspace validation never stall async workers.
pub(super) async fn build_child_offloaded(
    factory: Arc<dyn ChildAgentFactory>,
    input: ChildAgentInput,
) -> Result<BuiltChildAgent, crate::RuntimeError> {
    tokio::task::spawn_blocking(move || factory.build_child_with_overrides(input))
        .await
        .map_err(|error| crate::RuntimeError::ChildRuntimeBuild {
            message: format!("child agent factory task panicked: {error}"),
        })?
}

pub(super) enum PreparedChildStartMode {
    Initial,
    ColdWake { prompt: String },
}

impl SubagentManager {
    /// Builds one child [`Agent`] off the async worker pool using the live parent environment.
    pub(super) async fn build_child_agent_prepared(
        &self,
        agent_id: &SubagentId,
        task: SubagentTaskSpec,
        task_anchor: TaskAnchor,
        loaded_session: Option<super::ResumableChildSession>,
    ) -> Result<PreparedChildBuild, crate::RuntimeError> {
        let child_session_id = super::events::child_session_id_for_agent(agent_id);
        let live_env = self.live_env().await;
        let synced_parent_settings_epoch = live_env.as_ref().map_or(0, |env| env.settings_epoch);
        let parent_generation_config = live_env
            .as_ref()
            .map(|env| env.primary_generation_config.clone())
            .unwrap_or_default();
        let default_generation_config =
            generation_config_for_child_task_with_parent(&task, &parent_generation_config);
        let activity_hub = self.attached_activity_hub();
        let child_session_store = match task.persistence() {
            SubagentPersistencePolicy::InheritParent => live_env
                .as_ref()
                .and_then(|env| env.child_session_store.clone())
                .or_else(|| self.attached_child_session_store()),
            SubagentPersistencePolicy::Ephemeral => None,
        };
        let built = build_child_offloaded(
            Arc::clone(&self.inner.factory),
            ChildAgentInput {
                parent_session_id: self.inner.parent_session_id.clone(),
                agent_id: Some(agent_id.clone()),
                session_id: child_session_id,
                session_store: child_session_store,
                loaded_session,
                task_anchor,
                task: task.clone(),
                allowed_tools: task.allowed_tools().to_vec(),
                workspace_scope: ChildWorkspaceScope::from_task(&task),
                depth: self.inner.depth.saturating_add(1),
                generation_config: default_generation_config.clone(),
                live_env,
                activity_hub: activity_hub.clone(),
            },
        )
        .await?;
        let task = apply_built_task_overrides(
            task,
            &built,
            self.max_model_turns(),
            self.default_timeout_secs(),
            self.max_total_tokens(),
        );
        let generation_config = built.generation_config.unwrap_or(default_generation_config);
        Ok(PreparedChildBuild {
            task,
            agent: built.agent,
            generation_config,
            inherits_parent_primary_model: built.inherits_parent_primary_model,
            pinned_reasoning_effort: built.pinned_reasoning_effort,
            synced_parent_settings_epoch,
            activity_hub,
        })
    }

    /// Atomically verifies liveness/epoch under `state`, commits a freshly built
    /// child [`Agent`], spawns its supervisor, and inserts the task handle inside the
    /// same critical section (zero TOCTOU window with `cancel()`/`shutdown()`).
    pub(super) async fn commit_and_spawn_prepared_child(
        &self,
        agent_id: SubagentId,
        task_id: SubagentTaskId,
        run_epoch: u64,
        token: CancellationToken,
        prepared: PreparedChildBuild,
        mode: PreparedChildStartMode,
    ) -> bool {
        let mut state = self.inner.state.lock().await;
        let can_spawn = !self.inner.session_token.is_cancelled()
            && !token.is_cancelled()
            && state.agents.get(&agent_id).is_some_and(|agent| {
                agent.status == SubagentStatusLabel::Running && agent.run_epoch == run_epoch
            });
        if !can_spawn {
            drop(state);
            let _ = Box::pin(prepared.agent.close()).await;
            return false;
        }
        let Some(agent) = state.agents.get_mut(&agent_id) else {
            drop(state);
            let _ = Box::pin(prepared.agent.close()).await;
            return false;
        };
        let prompt = match mode {
            PreparedChildStartMode::ColdWake { prompt } => {
                agent.summary = "handling follow-up".to_owned();
                agent.diagnostics = None;
                agent.completion_notification_acknowledged = false;
                agent.started_at = Some(tokio::time::Instant::now());
                let _ = agent
                    .event_tx
                    .send(merry_core::RuntimeEvent::QueuedInputAccepted {
                        inputs: vec![merry_core::QueuedInputView {
                            id: 0,
                            text: prompt.clone(),
                            position: 0,
                        }],
                    });
                prompt
            }
            PreparedChildStartMode::Initial => {
                if agent.started_at.is_none() {
                    agent.started_at = Some(tokio::time::Instant::now());
                }
                prepared.task.task().to_owned()
            }
        };
        agent.task = prepared.task.clone();
        agent.agent = Some(prepared.agent.clone());
        agent.generation_config = Some(prepared.generation_config.clone());
        agent.inherits_parent_primary_model = prepared.inherits_parent_primary_model;
        agent.pinned_reasoning_effort = prepared.pinned_reasoning_effort;
        agent.synced_parent_settings_epoch = prepared.synced_parent_settings_epoch;
        let event_tx = agent.event_tx.clone();
        let handle = spawn_child_loop(
            self.clone(),
            ChildLoopLaunch {
                agent_id: agent_id.clone(),
                task_id,
                run_epoch,
                task: prepared.task,
                prompt,
                token,
                agent: prepared.agent,
                generation_config: prepared.generation_config,
                activity_hub: prepared.activity_hub,
                event_tx,
            },
        );
        state.handles.insert(agent_id, handle);
        true
    }

    pub(super) async fn start_child(
        &self,
        agent_id: SubagentId,
        task_id: SubagentTaskId,
        run_epoch: u64,
        task: SubagentTaskSpec,
        task_anchor: TaskAnchor,
        token: CancellationToken,
    ) {
        if self.inner.session_token.is_cancelled() || token.is_cancelled() {
            self.mark_cancelled_and_schedule(&agent_id, run_epoch).await;
            return;
        }
        let prepared = match self
            .build_child_agent_prepared(&agent_id, task, task_anchor, None)
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                self.mark_failed_and_schedule(
                    &agent_id,
                    run_epoch,
                    "child runtime factory failed",
                    error_info("subagent_factory_error", error.to_string()),
                )
                .await;
                return;
            }
        };
        if !self
            .commit_and_spawn_prepared_child(
                agent_id.clone(),
                task_id,
                run_epoch,
                token,
                prepared,
                PreparedChildStartMode::Initial,
            )
            .await
        {
            self.mark_cancelled_and_schedule(&agent_id, run_epoch).await;
        }
    }

    pub(super) async fn resume_child(
        &self,
        launch: ResumeChildLaunch,
        synced_epoch_update: Option<u64>,
    ) -> bool {
        let activity_hub = self.attached_activity_hub();
        let mut state = self.inner.state.lock().await;
        let can_spawn = !self.inner.session_token.is_cancelled()
            && !launch.token.is_cancelled()
            && state.agents.get(&launch.agent_id).is_some_and(|agent| {
                agent.status == SubagentStatusLabel::Running && agent.run_epoch == launch.run_epoch
            });
        if !can_spawn {
            let still_running = state.agents.get(&launch.agent_id).is_some_and(|agent| {
                agent.status == SubagentStatusLabel::Running && agent.run_epoch == launch.run_epoch
            });
            let to_start = if still_running {
                Vec::new()
            } else {
                self.reserve_queued_starts_locked(&mut state)
            };
            drop(state);
            if still_running {
                self.mark_cancelled_and_schedule(&launch.agent_id, launch.run_epoch)
                    .await;
            } else {
                self.start_reserved_children(to_start).await;
            }
            return false;
        }
        if let Some(agent) = state.agents.get_mut(&launch.agent_id) {
            agent.task = launch.task.clone();
            agent.started_at = Some(tokio::time::Instant::now());
            if let Some(synced_epoch) = synced_epoch_update {
                agent.synced_parent_settings_epoch = synced_epoch;
                agent.generation_config = Some(launch.generation_config.clone());
            }
        }
        let handle_id = launch.agent_id.clone();
        let handle = spawn_child_loop(
            self.clone(),
            ChildLoopLaunch {
                agent_id: launch.agent_id,
                task_id: launch.task_id,
                run_epoch: launch.run_epoch,
                task: launch.task,
                prompt: launch.prompt,
                token: launch.token,
                agent: launch.agent,
                generation_config: launch.generation_config,
                activity_hub,
                event_tx: launch.event_tx,
            },
        );
        state.handles.insert(handle_id, handle);
        true
    }

    pub(super) async fn mark_failed_and_schedule(
        &self,
        agent_id: &SubagentId,
        expected_run_epoch: u64,
        summary: &str,
        diagnostics: ErrorInfo,
    ) {
        let to_start = self
            .mark_pre_start_terminal_step(
                agent_id,
                expected_run_epoch,
                SubagentStatusLabel::Failed,
                summary,
                diagnostics,
            )
            .await;
        self.start_reserved_children(to_start).await;
    }

    pub(super) async fn mark_cancelled_and_schedule(
        &self,
        agent_id: &SubagentId,
        expected_run_epoch: u64,
    ) {
        let to_start = self
            .mark_pre_start_terminal_step(
                agent_id,
                expected_run_epoch,
                SubagentStatusLabel::Cancelled,
                "child cancelled before runtime start",
                error_info(
                    "subagent_cancelled",
                    "child cancellation requested before runtime start",
                ),
            )
            .await;
        self.start_reserved_children(to_start).await;
    }

    async fn mark_pre_start_terminal_step(
        &self,
        agent_id: &SubagentId,
        expected_run_epoch: u64,
        status: SubagentStatusLabel,
        summary: &str,
        diagnostics: ErrorInfo,
    ) -> Vec<ReservedChildStart> {
        let sink = self.attached_event_sink();
        // Phase 1: Claim exclusive `CommittingTerminal` and persist preview while still non-terminal.
        let preview = {
            let mut state = self.inner.state.lock().await;
            if let Some(agent) = state.agents.get_mut(agent_id)
                && agent.run_epoch == expected_run_epoch
                && !agent.status.is_terminal()
                && !matches!(agent.run_state, ChildRunState::CommittingTerminal)
            {
                agent.run_state = ChildRunState::CommittingTerminal;
                let elapsed_ms = agent
                    .started_at
                    .map(|s| u64::try_from(s.elapsed().as_millis()).unwrap_or(u64::MAX))
                    .unwrap_or(agent.elapsed_ms);
                let mut preview_agent = agent.clone();
                preview_agent.elapsed_ms = elapsed_ms;
                preview_agent.status = status.clone();
                preview_agent.summary = summary.to_owned();
                preview_agent.diagnostics = Some(diagnostics.clone());
                Some((
                    elapsed_ms,
                    PersistedSubagentRecord::from_managed(&preview_agent),
                ))
            } else {
                None
            }
        };
        let Some((elapsed_ms, record)) = preview else {
            return Vec::new();
        };
        super::events::persist_terminal_record(sink.as_ref(), record).await;

        // Phase 2: Atomically commit terminal state under canonical lock order.
        let (claimed, terminal_activity, terminal_view, to_start) = {
            let mut notifications = self.inner.completion_notifications.lock().await;
            let mut state = self.inner.state.lock().await;
            let mut claimed = false;
            let mut terminal_activity = None;
            let mut terminal_view = None;
            if let Some(agent) = state.agents.get_mut(agent_id)
                && agent.run_epoch == expected_run_epoch
                && !agent.status.is_terminal()
            {
                claimed = true;
                agent.run_state = ChildRunState::PendingStart;
                agent.pending_queued_messages.clear();
                agent.elapsed_ms = elapsed_ms;
                agent.status = status;
                agent.summary = summary.to_owned();
                agent.diagnostics = Some(diagnostics);
                terminal_activity = terminal_activity_for_agent(agent);
                let view = agent.status_view();
                if !agent.completion_notification_acknowledged {
                    notifications.push_back(view.clone());
                }
                terminal_view = Some(view);
            }
            let to_start = self.reserve_queued_starts_locked(&mut state);
            (claimed, terminal_activity, terminal_view, to_start)
        };

        // Phase 3: Emit real-time journal event, activity snapshot, and wake waiters only if claimed.
        if claimed {
            if let Some(view) = terminal_view.as_ref() {
                super::events::emit_terminal_journal_event(sink.as_ref(), view).await;
            }
            if let Some((task_id, run_epoch, phase, summary)) = terminal_activity {
                publish_terminal_activity_snapshot(
                    self.attached_activity_hub(),
                    agent_id.clone(),
                    task_id,
                    run_epoch,
                    phase,
                    &summary,
                );
            }
            self.inner.completion_notify.notify_waiters();
            self.inner.notify.notify_waiters();
        }
        to_start
    }

    pub(super) async fn start_reserved_children(&self, starts: Vec<ReservedChildStart>) {
        let mut pending = VecDeque::from(starts);
        while let Some(start) = pending.pop_front() {
            match spawn_reserved_child(self.clone(), &start).await {
                Ok(ReservedChildStartOutcome::Started) => {}
                Ok(ReservedChildStartOutcome::Cancelled) => {
                    pending.extend(
                        self.mark_pre_start_terminal_step(
                            &start.agent_id,
                            start.run_epoch,
                            SubagentStatusLabel::Cancelled,
                            "child cancelled before runtime start",
                            error_info(
                                "subagent_cancelled",
                                "child cancellation requested before runtime start",
                            ),
                        )
                        .await,
                    );
                }
                Err(error) => {
                    let (summary, diagnostics) = error.failure_details();
                    pending.extend(
                        self.mark_pre_start_terminal_step(
                            &start.agent_id,
                            start.run_epoch,
                            SubagentStatusLabel::Failed,
                            summary,
                            diagnostics,
                        )
                        .await,
                    );
                }
            }
        }
    }
}

pub(super) async fn spawn_reserved_child(
    manager: SubagentManager,
    start: &ReservedChildStart,
) -> Result<ReservedChildStartOutcome, ReservedChildStartError> {
    if manager.inner.session_token.is_cancelled() || start.cancellation_token.is_cancelled() {
        return Ok(ReservedChildStartOutcome::Cancelled);
    }
    let prepared = manager
        .build_child_agent_prepared(
            &start.agent_id,
            start.task.clone(),
            start.task_anchor.clone(),
            None,
        )
        .await
        .map_err(ReservedChildStartError::Factory)?;
    let spawned = manager
        .commit_and_spawn_prepared_child(
            start.agent_id.clone(),
            start.task_id.clone(),
            start.run_epoch,
            start.cancellation_token.clone(),
            prepared,
            PreparedChildStartMode::Initial,
        )
        .await;
    if spawned {
        Ok(ReservedChildStartOutcome::Started)
    } else {
        Ok(ReservedChildStartOutcome::Cancelled)
    }
}

fn turn_budget_for_segment(
    max_model_turns: Option<u32>,
    remaining_timeout: Option<Duration>,
    remaining_tokens: Option<u64>,
) -> TurnBudget {
    let mut budget = TurnBudget::default();
    if let Some(turns) = max_model_turns {
        budget = budget.with_max_model_turns(turns as usize);
    }
    if let Some(timeout) = remaining_timeout {
        budget = budget.with_active_timeout(timeout);
    }
    if let Some(max_tokens) = remaining_tokens {
        budget = budget.with_max_total_tokens(max_tokens);
    }
    budget
}

fn spawn_child_loop(
    manager: SubagentManager,
    launch: ChildLoopLaunch,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut activity_reducer = SubagentActivityReducer::new(
            launch.agent_id.clone(),
            launch.task_id.clone(),
            launch.run_epoch,
        );
        if let Some(hub) = launch.activity_hub.as_deref() {
            hub.publish(activity_reducer.starting(crate::plan::unix_time_ms()));
        }
        let sink = manager.attached_event_sink();
        if let Some(sink) = sink.as_ref() {
            sink.emit_journal_payload(merry_core::RuntimeJournalPayload::SubagentStarted {
                agent_id: launch.agent_id.clone(),
                task_id: launch.task_id.clone(),
            })
            .await;
        }
        let mut reported_usage = launch.agent.runtime().usage().await.map(|u| u.total);
        let initial_tokens = reported_usage.map_or(0, |u| u.total_tokens);
        let epoch_started_at = tokio::time::Instant::now();

        let total_max_turns = launch.task.max_model_turns();
        let total_timeout = launch.task.timeout_secs().map(Duration::from_secs);
        let total_max_tokens = launch.task.max_total_tokens();
        let mut current_prompt = launch.prompt.clone();
        let mut remaining_buffered = VecDeque::new();
        let mut segment_id: u64 = 0;
        let mut accumulated_turns: u32 = 0;
        let mut accumulated_tool_calls: u32 = 0;
        let mut accumulated_changed_paths = std::collections::BTreeSet::new();
        let (turn_result, child_projection) = loop {
            segment_id = segment_id.saturating_add(1);
            let input = match StepInput::user_text(&current_prompt) {
                Ok(input) => input,
                Err(error) => {
                    if segment_id == 1 {
                        finish_start_failure(
                            manager,
                            &launch,
                            &mut activity_reducer,
                            "child task input was rejected",
                            "subagent_input_error",
                            error.to_string(),
                        )
                        .await;
                        return;
                    }
                    break (
                        Err(crate::AgentError::from(error)),
                        ChildLoopProjection {
                            result: None,
                            changed_paths: accumulated_changed_paths.into_iter().collect(),
                            tool_calls: accumulated_tool_calls,
                            turns_used: accumulated_turns,
                        },
                    );
                }
            };
            let remaining_turns =
                total_max_turns.map(|limit| limit.saturating_sub(accumulated_turns).max(1));
            let remaining_timeout = total_timeout.map(|t| {
                t.saturating_sub(epoch_started_at.elapsed())
                    .max(Duration::from_millis(1))
            });
            let used_tokens = reported_usage
                .map_or(0, |u| u.total_tokens)
                .saturating_sub(initial_tokens);
            let remaining_tokens = total_max_tokens.map(|t| t.saturating_sub(used_tokens).max(1));
            let mut step_context = StepContext::new(launch.token.clone())
                .with_generation_config(launch.generation_config.clone());
            if let Some(contract) = launch.task.final_output_contract() {
                step_context = step_context.with_final_output_contract(contract.clone());
            }
            let turn_request = TurnRequest::new(input, step_context).with_budget(
                turn_budget_for_segment(remaining_turns, remaining_timeout, remaining_tokens),
            );

            let (mut stream, agent_input, agent_control) =
                match launch.agent.start_turn(turn_request) {
                    Ok(run) => run.split(),
                    Err(error) => {
                        if segment_id == 1 {
                            finish_start_failure(
                                manager,
                                &launch,
                                &mut activity_reducer,
                                "child agent run failed to start",
                                "subagent_stream_start_error",
                                error.to_string(),
                            )
                            .await;
                            return;
                        }
                        break (
                            Err(error),
                            ChildLoopProjection {
                                result: None,
                                changed_paths: accumulated_changed_paths.into_iter().collect(),
                                tool_calls: accumulated_tool_calls,
                                turns_used: accumulated_turns,
                            },
                        );
                    }
                };

            let mounted = {
                let mut state = manager.inner.state.lock().await;
                if let Some(agent) = state.agents.get_mut(&launch.agent_id)
                    && agent.run_epoch == launch.run_epoch
                    && !agent.status.is_terminal()
                    && !matches!(agent.run_state, ChildRunState::CommittingTerminal)
                {
                    agent.run_state = ChildRunState::Active(ActiveChildRun {
                        input: agent_input.clone(),
                        control: agent_control.clone(),
                        segment_id,
                    });
                    remaining_buffered.extend(std::mem::take(&mut agent.pending_queued_messages));
                    true
                } else {
                    false
                }
            };
            if !mounted {
                stream.request_cancel();
                stream
                    .cancel_and_wait_with_grace(Duration::from_secs(1))
                    .await;
                return;
            }
            if segment_id > 1 {
                manager.inner.notify.notify_waiters();
            }

            let mut stream_error = None;
            {
                let mut delivery_done = remaining_buffered.is_empty();
                let deliver_buffered = async {
                    while let Some((delivery, msg)) = remaining_buffered.front() {
                        let delivered = match delivery {
                            SubagentMessageDelivery::Steer => {
                                agent_input.steer(msg).await.map(|_| ())
                            }
                            SubagentMessageDelivery::Queue => {
                                agent_input.queue(msg).await.map(|_| ())
                            }
                            SubagentMessageDelivery::Interrupt => {
                                match UserMessageInput::text_only(msg) {
                                    Ok(user_msg) => {
                                        agent_control
                                            .interrupt(
                                                InterruptReason::ParentRedirect,
                                                Some(user_msg),
                                            )
                                            .await
                                    }
                                    Err(_) => Ok(()),
                                }
                            }
                        };
                        match delivered {
                            Ok(()) => {
                                remaining_buffered.pop_front();
                            }
                            Err(crate::AgentError::RunClosed) => break,
                            Err(_) => {
                                remaining_buffered.pop_front();
                            }
                        }
                    }
                };
                tokio::pin!(deliver_buffered);

                loop {
                    let next = tokio::select! {
                        biased;
                        () = &mut deliver_buffered, if !delivery_done => {
                            delivery_done = true;
                            continue;
                        }
                        msg = stream.next_message() => msg,
                    };
                    match next {
                        Ok(Some(message)) => {
                            if let AgentRunMessage::Event(event) = message {
                                if let merry_core::RuntimeEvent::UsageUpdated { usage, .. } = &event
                                {
                                    super::events::fold_incremental_child_usage(
                                        sink.as_ref(),
                                        &mut reported_usage,
                                        usage.total,
                                    )
                                    .await;
                                }
                                let delta_bytes = observed_event_output_bytes(&event);
                                if delta_bytes > 0 {
                                    let mut guard = manager.inner.state.lock().await;
                                    if let Some(agent) = guard.agents.get_mut(&launch.agent_id)
                                        && agent.run_epoch == launch.run_epoch
                                        && !agent.status.is_terminal()
                                    {
                                        agent.raw_output_bytes =
                                            agent.raw_output_bytes.saturating_add(delta_bytes);
                                    }
                                }
                                let _ = launch.event_tx.send(event.clone());
                                if let Some(hub) = launch.activity_hub.as_deref()
                                    && let Some(snapshot) =
                                        activity_reducer.reduce(&event, crate::plan::unix_time_ms())
                                {
                                    hub.publish(snapshot);
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            stream_error = Some(error);
                            break;
                        }
                    }
                }
            }

            let segment_result = match stream_error {
                Some(error) => Err(error),
                None => stream.result().await,
            };
            let segment_projection = match segment_result.as_ref() {
                Ok(result) => {
                    ChildLoopProjection::from_result(launch.agent.runtime(), result).await
                }
                Err(_) => ChildLoopProjection::default(),
            };
            accumulated_turns = accumulated_turns.saturating_add(segment_projection.turns_used);
            accumulated_tool_calls =
                accumulated_tool_calls.saturating_add(segment_projection.tool_calls);
            accumulated_changed_paths.extend(segment_projection.changed_paths);

            let within_time_budget =
                total_timeout.is_none_or(|limit| epoch_started_at.elapsed() < limit);
            let within_token_budget = total_max_tokens.is_none_or(|limit| {
                reported_usage
                    .map_or(0, |u| u.total_tokens)
                    .saturating_sub(initial_tokens)
                    < limit
            });
            let should_continue = segment_result.as_ref().is_ok_and(|result| {
                matches!(
                    result.status(),
                    crate::AgentLoopStatus::Completed
                        | crate::AgentLoopStatus::StoppedByHook { .. }
                )
            }) && !launch.token.is_cancelled()
                && !remaining_buffered.is_empty()
                && total_max_turns.is_none_or(|limit| limit > accumulated_turns)
                && within_time_budget
                && within_token_budget;

            if should_continue && let Some((_delivery, next_msg)) = remaining_buffered.pop_front() {
                current_prompt = next_msg;
                continue;
            }

            break (
                segment_result,
                ChildLoopProjection {
                    result: segment_projection.result,
                    changed_paths: accumulated_changed_paths.into_iter().collect(),
                    tool_calls: accumulated_tool_calls,
                    turns_used: accumulated_turns,
                },
            );
        };

        settle_child_loop_outcome(
            manager,
            &launch,
            &mut activity_reducer,
            sink.as_ref(),
            reported_usage,
            turn_result,
            child_projection,
        )
        .await;
    })
}

pub(super) use super::manager_helpers::{
    apply_built_task_overrides, error_info, generation_config_for_child_task_with_parent,
    observed_event_output_bytes, terminal_activity_for_agent,
};
