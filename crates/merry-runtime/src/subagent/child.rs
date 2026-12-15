use crate::{
    AgentLoopConfig, AgentRunMessage, Runtime, StepContext, StepInput, TaskAnchor,
    subagent::{
        ChildRuntimeInput, ChildWorkspaceScope, SubagentActivityHub, SubagentManager,
        SubagentPersistencePolicy, SubagentStatusLabel, SubagentTaskSpec,
        activity::SubagentActivityReducer,
        events::PersistedSubagentRecord,
        manager_helpers::{ReservedChildStart, ReservedChildStartError, ReservedChildStartOutcome},
    },
};
use merry_core::{ErrorInfo, SubagentId, SubagentTaskId};
use merry_llm::{GenerationConfig, ReasoningEffort};
pub(super) use projection::{ChildLoopProjection, apply_loop_result};
use settle::publish_terminal_activity;
pub(super) use settle::{finish_child_with_status, publish_terminal_activity_snapshot};
use std::{collections::VecDeque, sync::Arc};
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
    pub(super) runtime: Runtime,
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
    pub(super) runtime: Runtime,
    pub(super) generation_config: GenerationConfig,
    pub(super) event_tx: broadcast::Sender<merry_core::RuntimeEvent>,
    pub(super) prompt: String,
}

pub(super) struct PreparedChildBuild {
    pub(super) task: SubagentTaskSpec,
    pub(super) runtime: Runtime,
    pub(super) generation_config: GenerationConfig,
    pub(super) inherits_parent_primary_model: bool,
    pub(super) pinned_reasoning_effort: Option<ReasoningEffort>,
    pub(super) synced_parent_settings_epoch: u64,
    pub(super) activity_hub: Option<Arc<SubagentActivityHub>>,
}

/// Runs synchronous [`super::ChildRuntimeFactory::build_child_with_overrides`] on
/// Tokio's blocking pool so handoff file reads and workspace validation never
/// stall async worker threads or the single-threaded CLI/TUI executor.
pub(super) async fn build_child_offloaded(
    factory: Arc<dyn super::ChildRuntimeFactory>,
    input: ChildRuntimeInput,
) -> Result<super::BuiltChildRuntime, crate::RuntimeError> {
    tokio::task::spawn_blocking(move || factory.build_child_with_overrides(input))
        .await
        .map_err(|error| crate::RuntimeError::ChildRuntimeBuild {
            message: format!("child runtime factory task panicked: {error}"),
        })?
}

pub(super) enum PreparedChildStartMode {
    Initial,
    ColdWake { prompt: String },
}

impl SubagentManager {
    /// Builds one child runtime off the async worker pool using the live parent
    /// environment and returns the resolved runtime + execution metadata.
    pub(super) async fn build_child_runtime_prepared(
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
            ChildRuntimeInput {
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
            self.default_timeout_secs(),
            self.max_total_tokens(),
        );
        let generation_config = built.generation_config.unwrap_or(default_generation_config);
        Ok(PreparedChildBuild {
            task,
            runtime: built.runtime,
            generation_config,
            inherits_parent_primary_model: built.inherits_parent_primary_model,
            pinned_reasoning_effort: built.pinned_reasoning_effort,
            synced_parent_settings_epoch,
            activity_hub,
        })
    }

    /// Atomically verifies liveness/epoch under `state`, commits a freshly built
    /// child runtime, spawns its loop, and inserts the task handle inside the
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
            let _ = Box::pin(prepared.runtime.close()).await;
            return false;
        }
        let Some(agent) = state.agents.get_mut(&agent_id) else {
            drop(state);
            let _ = Box::pin(prepared.runtime.close()).await;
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
        agent.runtime = Some(prepared.runtime.clone());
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
                runtime: prepared.runtime,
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
            self.mark_cancelled_and_schedule(&agent_id).await;
            return;
        }
        let prepared = match self
            .build_child_runtime_prepared(&agent_id, task, task_anchor, None)
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                self.mark_failed_and_schedule(
                    &agent_id,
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
            self.mark_cancelled_and_schedule(&agent_id).await;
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
            let to_start = self.reserve_queued_starts_locked(&mut state);
            drop(state);
            self.start_reserved_children(to_start).await;
            return false;
        }
        if let Some(synced_epoch) = synced_epoch_update
            && let Some(agent) = state.agents.get_mut(&launch.agent_id)
        {
            agent.synced_parent_settings_epoch = synced_epoch;
            agent.generation_config = Some(launch.generation_config.clone());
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
                runtime: launch.runtime,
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
        summary: &str,
        diagnostics: ErrorInfo,
    ) {
        let mut state = self.inner.state.lock().await;
        let mut terminal_activity = None;
        let mut terminal_notification = None;
        let mut terminal_record = None;
        if let Some(agent) = state.agents.get_mut(agent_id) {
            if agent.status.is_terminal() {
                return;
            }
            agent.status = SubagentStatusLabel::Failed;
            agent.summary = summary.to_owned();
            agent.diagnostics = Some(diagnostics);
            terminal_activity = terminal_activity_for_agent(agent);
            terminal_record = Some(PersistedSubagentRecord::from_managed(agent));
            terminal_notification = Some(agent.status_view());
        }
        let to_start = self.reserve_queued_starts_locked(&mut state);
        drop(state);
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
        if let (Some(status), Some(record)) = (terminal_notification, terminal_record) {
            let sink = self.attached_event_sink();
            super::events::emit_terminal_event_and_persist(sink.as_ref(), record, &status).await;
            self.enqueue_completion_notification(status).await;
        }
        self.inner.notify.notify_waiters();
        self.start_reserved_children(to_start).await;
    }

    pub(super) async fn mark_cancelled_and_schedule(&self, agent_id: &SubagentId) {
        let mut state = self.inner.state.lock().await;
        let mut terminal_activity = None;
        let mut terminal_notification = None;
        let mut terminal_record = None;
        if let Some(agent) = state.agents.get_mut(agent_id)
            && !agent.status.is_terminal()
        {
            agent.status = SubagentStatusLabel::Cancelled;
            agent.summary = "child cancelled before runtime start".to_owned();
            agent.diagnostics = Some(error_info(
                "subagent_cancelled",
                "child cancellation requested before runtime start",
            ));
            terminal_activity = terminal_activity_for_agent(agent);
            terminal_record = Some(PersistedSubagentRecord::from_managed(agent));
            terminal_notification = Some(agent.status_view());
        }
        let to_start = self.reserve_queued_starts_locked(&mut state);
        drop(state);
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
        if let (Some(status), Some(record)) = (terminal_notification, terminal_record) {
            let sink = self.attached_event_sink();
            super::events::emit_terminal_event_and_persist(sink.as_ref(), record, &status).await;
            self.enqueue_completion_notification(status).await;
        }
        self.inner.notify.notify_waiters();
        self.start_reserved_children(to_start).await;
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
        .build_child_runtime_prepared(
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
        let mut reported_usage = launch.runtime.usage().await.map(|u| u.total);

        let input = match StepInput::user_text(&launch.prompt) {
            Ok(input) => input,
            Err(error) => {
                let cancelled = launch.token.is_cancelled();
                finish_child_with_status(
                    manager,
                    &launch,
                    &mut activity_reducer,
                    if cancelled {
                        SubagentStatusLabel::Cancelled
                    } else {
                        SubagentStatusLabel::Failed
                    },
                    if cancelled {
                        "child cancelled before runtime stream"
                    } else {
                        "child task input was rejected"
                    },
                    if cancelled {
                        error_info(
                            "subagent_cancelled",
                            "child cancellation requested before runtime stream",
                        )
                    } else {
                        error_info("subagent_input_error", error.to_string())
                    },
                )
                .await;
                return;
            }
        };
        let config = match AgentLoopConfig::new(launch.task.max_model_turns() as usize) {
            Ok(config) => config,
            Err(error) => {
                let cancelled = launch.token.is_cancelled();
                finish_child_with_status(
                    manager,
                    &launch,
                    &mut activity_reducer,
                    if cancelled {
                        SubagentStatusLabel::Cancelled
                    } else {
                        SubagentStatusLabel::Failed
                    },
                    if cancelled {
                        "child cancelled before runtime stream"
                    } else {
                        "child loop configuration was rejected"
                    },
                    if cancelled {
                        error_info(
                            "subagent_cancelled",
                            "child cancellation requested before runtime stream",
                        )
                    } else {
                        error_info("subagent_config_error", error.to_string())
                    },
                )
                .await;
                return;
            }
        };

        // If waking/resuming after a turn limit, timeout, or cancellation left
        // unresolved tool calls in the child session, settle them cleanly so
        // the next provider turn never sends an orphaned tool_use block.
        let dangling = launch.runtime.pending_tool_calls().await;
        for call in dangling {
            let output = crate::ToolOutput::text(
                "previous subagent turn ended before this tool call executed; continue with the coordinator's follow-up instruction",
            );
            let result = merry_core::ToolCallResult::failed(
                call.id().clone(),
                error_info(
                    "subagent_turn_interrupted",
                    "previous subagent turn ended before this tool call executed",
                ),
            );
            let _ = launch.runtime.submit_tool_result(result, output).await;
        }

        let loop_token = launch.token.clone();
        let mut stream = match launch.runtime.run_agent_loop_stream(
            input,
            StepContext::new(loop_token.clone())
                .with_generation_config(launch.generation_config.clone()),
            config,
        ) {
            Ok(stream) => stream,
            Err(error) => {
                let cancelled = loop_token.is_cancelled();
                finish_child_with_status(
                    manager,
                    &launch,
                    &mut activity_reducer,
                    if cancelled {
                        SubagentStatusLabel::Cancelled
                    } else {
                        SubagentStatusLabel::Failed
                    },
                    if cancelled {
                        "child cancelled before runtime stream"
                    } else {
                        "child runtime stream failed to start"
                    },
                    if cancelled {
                        error_info(
                            "subagent_cancelled",
                            "child cancellation requested before runtime stream",
                        )
                    } else {
                        error_info("subagent_stream_start_error", error.to_string())
                    },
                )
                .await;
                return;
            }
        };

        let timeout_deadline = launch
            .task
            .timeout_secs()
            .map(|secs| tokio::time::Instant::now() + std::time::Duration::from_secs(secs));
        let mut timed_out = false;
        let mut token_budget_exceeded = false;
        let mut bridge_request = None;
        loop {
            let next_msg = match timeout_deadline {
                Some(deadline) => {
                    match tokio::time::timeout_at(deadline, stream.next_message()).await {
                        Ok(msg) => msg,
                        Err(_) => {
                            timed_out = true;
                            loop_token.cancel();
                            break;
                        }
                    }
                }
                None => stream.next_message().await,
            };
            let Ok(Some(message)) = next_msg else {
                break;
            };
            match message {
                AgentRunMessage::Event(event) => {
                    if let merry_core::RuntimeEvent::UsageUpdated { usage, .. } = &event {
                        super::events::fold_incremental_child_usage(
                            sink.as_ref(),
                            &mut reported_usage,
                            usage.total,
                        )
                        .await;
                        if let Some(limit) = launch.task.max_total_tokens()
                            && usage
                                .total
                                .input_tokens
                                .saturating_add(usage.total.output_tokens)
                                > limit
                        {
                            token_budget_exceeded = true;
                            loop_token.cancel();
                        }
                    }
                    let delta_bytes = observed_event_output_bytes(&event);
                    if delta_bytes > 0 {
                        let mut guard = manager.inner.state.lock().await;
                        if let Some(agent) = guard.agents.get_mut(&launch.agent_id) {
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
                    if token_budget_exceeded {
                        break;
                    }
                }
                AgentRunMessage::ToolInvocations { batch } => {
                    bridge_request = batch.calls().first().cloned();
                    break;
                }
                AgentRunMessage::HookInvocation { .. } => {
                    break;
                }
            }
        }
        let (loop_result, loop_error) = if timed_out || token_budget_exceeded {
            drop(stream);
            (None, None)
        } else if let Some(call) = bridge_request.as_ref() {
            tracing::warn!(
                subagent_id = %launch.agent_id,
                task_id = %launch.task_id,
                tool_name = %call.name(),
                "child runtime has no bridge host for requested tool"
            );
            drop(stream);
            (None, None)
        } else {
            match stream.result().await {
                Ok(result) => (Some(result), None),
                Err(error) => (None, Some(error)),
            }
        };
        let child_projection = match loop_result.as_ref() {
            Some(result) => ChildLoopProjection::from_result(&launch.runtime, result).await,
            None => ChildLoopProjection::default(),
        };

        let mut state_guard = manager.inner.state.lock().await;
        if state_guard
            .agents
            .get(&launch.agent_id)
            .is_some_and(|agent| agent.status == SubagentStatusLabel::Cancelled)
        {
            state_guard.handles.remove(&launch.agent_id);
            let to_start = manager.reserve_queued_starts_locked(&mut state_guard);
            drop(state_guard);
            if let Some(child_manager) = launch.runtime.subagent_manager() {
                Box::pin(child_manager.cancel_active_children()).await;
            }
            launch.runtime.shutdown_background_processes();
            manager.inner.notify.notify_waiters();
            manager.start_reserved_children(to_start).await;
            return;
        }
        let next_follow_up = state_guard
            .agents
            .get_mut(&launch.agent_id)
            .and_then(|agent| {
                if loop_token.is_cancelled() || agent.status == SubagentStatusLabel::Cancelled {
                    None
                } else {
                    let prompt = agent.pending_follow_ups.pop_front()?;
                    let turn_override = agent.resume_turn_override.take();
                    Some((prompt, turn_override))
                }
            });
        if let Some((next_prompt, turn_override)) = next_follow_up {
            if let Some(agent) = state_guard.agents.get_mut(&launch.agent_id) {
                if let Some(result) = loop_result.as_ref() {
                    apply_loop_result(agent, result, child_projection);
                }
                agent.status = SubagentStatusLabel::Running;
                agent.summary = "handling follow-up".to_owned();
                agent.diagnostics = None;
            }
            let handle_id = launch.agent_id.clone();
            let mut next_task = launch.task;
            if let Some(extra_turns) = turn_override {
                next_task = next_task.with_max_model_turns_unchecked(extra_turns);
            }
            let handle = spawn_child_loop(
                manager.clone(),
                ChildLoopLaunch {
                    task: next_task,
                    prompt: next_prompt,
                    ..launch
                },
            );
            state_guard.handles.insert(handle_id, handle);
            drop(state_guard);
            return;
        }
        if let Some(agent) = state_guard.agents.get_mut(&launch.agent_id) {
            if let Some(started) = agent.started_at {
                agent.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            }
            if token_budget_exceeded {
                let limit = launch.task.max_total_tokens().unwrap_or(0);
                agent.usage = reported_usage.or(agent.usage);
                agent.status = SubagentStatusLabel::Blocked;
                agent.summary = format!(
                    "child exceeded max_total_tokens budget ({limit}); inspect partial progress before continuing"
                );
                agent.result = None;
                agent.diagnostics = Some(error_info(
                    "subagent_token_budget_exceeded",
                    format!("child exceeded configured max_total_tokens budget ({limit})"),
                ));
            } else if timed_out {
                let secs = launch.task.timeout_secs().unwrap_or(0);
                agent.status = SubagentStatusLabel::Blocked;
                agent.summary = format!(
                    "child timed out after {secs}s; resume with send_subagent_message if more time is needed"
                );
                agent.result = None;
                agent.diagnostics = Some(error_info(
                    "subagent_timeout",
                    format!(
                        "child exceeded wall-clock timeout of {secs}s. Call send_subagent_message(agent_id=\"{}\") to continue with its retained transcript.",
                        launch.agent_id.as_str()
                    ),
                ));
            } else if let Some(error) = loop_error {
                agent.status = SubagentStatusLabel::Failed;
                agent.summary = "child runtime stream failed".to_owned();
                agent.result = None;
                agent.diagnostics = Some(error_info("subagent_stream_error", error));
            } else {
                match loop_result {
                    Some(result) => {
                        apply_loop_result(agent, &result, child_projection);
                        if let (Some(limit), Some(usage)) =
                            (launch.task.max_total_tokens(), agent.usage)
                            && usage.input_tokens.saturating_add(usage.output_tokens) > limit
                            && agent.status != SubagentStatusLabel::Completed
                        {
                            agent.status = SubagentStatusLabel::Blocked;
                            agent.summary = format!(
                                "child exceeded max_total_tokens budget ({limit}); inspect partial progress before continuing"
                            );
                            agent.diagnostics = Some(error_info(
                                "subagent_token_budget_exceeded",
                                format!(
                                    "child exceeded configured max_total_tokens budget ({limit})"
                                ),
                            ));
                        }
                    }
                    None if loop_token.is_cancelled() => {
                        agent.status = SubagentStatusLabel::Cancelled;
                        agent.summary = "child cancelled before stream result".to_owned();
                        agent.result = None;
                        agent.diagnostics = Some(error_info(
                            "subagent_cancelled",
                            "child stream ended after cancellation without a result",
                        ));
                    }
                    None if bridge_request.is_some() => {
                        let call = bridge_request
                            .as_ref()
                            .expect("bridge request guard ensures a call is present");
                        agent.status = SubagentStatusLabel::Failed;
                        agent.summary =
                            format!("child bridge tool {} has no host", call.name().as_str());
                        agent.result = None;
                        agent.diagnostics = Some(error_info(
                            "subagent_bridge_unavailable",
                            format!(
                                "child bridge tool {} requested without a bridge host",
                                call.name().as_str()
                            ),
                        ));
                    }
                    None => {
                        agent.status = SubagentStatusLabel::Failed;
                        agent.summary = "child runtime stream ended without result".to_owned();
                        agent.result = None;
                        agent.diagnostics = Some(error_info(
                            "subagent_stream_result_missing",
                            "child runtime stream ended without a durable result",
                        ));
                    }
                }
            }
        }
        state_guard.handles.remove(&launch.agent_id);
        let (terminal_activity, terminal_notification, terminal_record, final_usage) = state_guard
            .agents
            .get(&launch.agent_id)
            .map(|agent| {
                let is_terminal = agent.status.is_terminal();
                (
                    terminal_activity_for_agent(agent),
                    is_terminal.then(|| agent.status_view()),
                    is_terminal.then(|| PersistedSubagentRecord::from_managed(agent)),
                    agent.usage,
                )
            })
            .unwrap_or((None, None, None, None));
        let to_start = manager.reserve_queued_starts_locked(&mut state_guard);
        drop(state_guard);
        if launch.token.is_cancelled()
            || terminal_notification
                .as_ref()
                .is_some_and(|view| view.status == SubagentStatusLabel::Cancelled)
        {
            if let Some(child_manager) = launch.runtime.subagent_manager() {
                Box::pin(child_manager.cancel_active_children()).await;
            }
            launch.runtime.shutdown_background_processes();
        }
        if let Some((_task_id, _run_epoch, phase, summary)) = terminal_activity {
            publish_terminal_activity(
                launch.activity_hub.as_deref(),
                &mut activity_reducer,
                phase,
                &summary,
            );
        }
        if let (Some(status), Some(record)) = (terminal_notification, terminal_record) {
            super::events::teardown_child_runtime(
                sink.as_ref(),
                &launch.runtime,
                reported_usage,
                final_usage,
                record,
                &status,
            )
            .await;
            manager.enqueue_completion_notification(status).await;
        }
        manager.inner.notify.notify_waiters();
        manager.start_reserved_children(to_start).await;
    })
}

pub(super) use super::manager_helpers::{
    apply_built_task_overrides, error_info, generation_config_for_child_task_with_parent,
    observed_event_output_bytes, terminal_activity_for_agent,
};

impl SubagentManager {
    pub(super) async fn start_reserved_children(&self, starts: Vec<ReservedChildStart>) {
        let mut pending = VecDeque::from(starts);
        while let Some(start) = pending.pop_front() {
            match spawn_reserved_child(self.clone(), &start).await {
                Ok(ReservedChildStartOutcome::Started) => {}
                Ok(ReservedChildStartOutcome::Cancelled) => {
                    self.finish_reserved_child_start(
                        &start,
                        &mut pending,
                        SubagentStatusLabel::Cancelled,
                        "child cancelled before runtime start",
                        error_info(
                            "subagent_cancelled",
                            "child cancellation requested before runtime start",
                        ),
                    )
                    .await;
                }
                Err(error) => {
                    let (summary, diagnostics) = error.failure_details();
                    self.finish_reserved_child_start(
                        &start,
                        &mut pending,
                        SubagentStatusLabel::Failed,
                        summary,
                        diagnostics,
                    )
                    .await;
                }
            }
        }
    }

    async fn finish_reserved_child_start(
        &self,
        start: &ReservedChildStart,
        pending: &mut VecDeque<ReservedChildStart>,
        status: SubagentStatusLabel,
        summary: &'static str,
        diagnostics: ErrorInfo,
    ) {
        let mut state_guard = self.inner.state.lock().await;
        let mut terminal_activity = None;
        let mut terminal_notification = None;
        let mut terminal_record = None;
        if let Some(agent) = state_guard.agents.get_mut(&start.agent_id)
            && !agent.status.is_terminal()
        {
            agent.status = status;
            agent.summary = summary.to_owned();
            agent.diagnostics = Some(diagnostics);
            terminal_activity = terminal_activity_for_agent(agent);
            terminal_record = Some(PersistedSubagentRecord::from_managed(agent));
            terminal_notification = Some(agent.status_view());
        }
        pending.extend(self.reserve_queued_starts_locked(&mut state_guard));
        drop(state_guard);
        if let Some((task_id, run_epoch, phase, summary)) = terminal_activity {
            publish_terminal_activity_snapshot(
                self.attached_activity_hub(),
                start.agent_id.clone(),
                task_id,
                run_epoch,
                phase,
                &summary,
            );
        }
        if let (Some(status), Some(record)) = (terminal_notification, terminal_record) {
            let sink = self.attached_event_sink();
            super::events::emit_terminal_event_and_persist(sink.as_ref(), record, &status).await;
            self.enqueue_completion_notification(status).await;
        }
        self.inner.notify.notify_waiters();
    }
}
