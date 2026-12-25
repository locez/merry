//! Thin subagent supervisor driving unified [`crate::Agent::start_turn`] runs.

use crate::{
    Agent, AgentRunMessage, Runtime, StepContext, StepInput, TaskAnchor, TurnBudget, TurnRequest,
    subagent::{
        BuiltChildAgent, ChildAgentFactory, ChildAgentInput, ChildWorkspaceScope,
        SubagentActivityHub, SubagentManager, SubagentPersistencePolicy, SubagentStatusLabel,
        SubagentTaskSpec,
        activity::SubagentActivityReducer,
        manager::{ActiveChildRun, ChildRunState},
        manager_helpers::{QueuedChildStart, ReservedChildStart},
        slot_pool::{ChildSlotController, ClaimedWakePermit, LentTreeSlotPermit, TreeAcquireKind},
    },
};
use merry_core::{ModelUsage, SubagentId, SubagentTaskId};
use merry_llm::{GenerationConfig, ModelName, ReasoningEffort};
pub(super) use projection::{ChildLoopProjection, apply_loop_result};
use queued::spawn_queued_child_waiter;
pub(super) use settle::publish_terminal_activity_snapshot;
#[cfg(not(test))]
use settle::settle_child_loop_outcome;
use settle::{commit_terminal_transition, finish_start_failure};
#[cfg(test)]
pub(super) use settle::{finish_child_with_status, settle_child_loop_outcome};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

mod projection;
mod queued;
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
    pub(super) slot_controller: Option<Arc<ChildSlotController>>,
    pub(super) reported_usage_baseline: Option<ModelUsage>,
}

/// RAII scope attaching a [`ChildSlotController`] onto a child [`Runtime`] for
/// one epoch and permanently releasing its `(batch, tree)` permits on drop.
struct RuntimeSlotScope {
    runtime: Runtime,
    slot_controller: Arc<ChildSlotController>,
}

impl RuntimeSlotScope {
    fn attach(runtime: Runtime, slot_controller: Arc<ChildSlotController>) -> Self {
        runtime.set_slot_controller(Some(Arc::clone(&slot_controller)));
        Self {
            runtime,
            slot_controller,
        }
    }
}

impl Drop for RuntimeSlotScope {
    fn drop(&mut self) {
        self.runtime.set_slot_controller(None);
        self.slot_controller.release_permanently();
    }
}

pub(super) struct PreparedChildBuild {
    pub(super) task: SubagentTaskSpec,
    pub(super) agent: Agent,
    pub(super) generation_config: GenerationConfig,
    pub(super) resolved_model: Option<ModelName>,
    pub(super) context_window_tokens: Option<u64>,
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

pub(super) enum ChildSlotSource {
    Controller(Arc<ChildSlotController>),
    Wake(Option<ClaimedWakePermit>),
}

pub(super) enum ChildSpawnPayload {
    Prepared {
        agent_id: SubagentId,
        task_id: SubagentTaskId,
        run_epoch: u64,
        token: CancellationToken,
        prepared: Box<PreparedChildBuild>,
        cold_wake_prompt: Option<String>,
        slot_source: ChildSlotSource,
    },
    HotResume {
        launch: Box<ChildLoopLaunch>,
        claimed_permit: Option<ClaimedWakePermit>,
        synced_epoch_update: Option<u64>,
        synced_model_update: Option<(ModelName, Option<u64>)>,
    },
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
        let inherited_model = live_env.as_ref().map(|env| env.primary_model.clone());
        let inherited_context_window = live_env
            .as_ref()
            .and_then(super::LiveAgentEnv::effective_primary_context_window);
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
        built
            .agent
            .runtime()
            .set_delegation_depth_if_zero(self.inner.depth.saturating_add(1));
        let task = apply_built_task_overrides(
            task,
            &built,
            self.max_model_turns(),
            self.default_timeout_secs(),
            self.max_total_tokens(),
        );
        let generation_config = built.generation_config.unwrap_or(default_generation_config);
        let resolved_model = built.resolved_model.or_else(|| {
            built
                .inherits_parent_primary_model
                .then_some(inherited_model)
                .flatten()
        });
        let context_window_tokens = built.context_window_tokens.or_else(|| {
            built
                .inherits_parent_primary_model
                .then_some(inherited_context_window)
                .flatten()
        });
        Ok(PreparedChildBuild {
            task,
            agent: built.agent,
            generation_config,
            resolved_model,
            context_window_tokens,
            inherits_parent_primary_model: built.inherits_parent_primary_model,
            pinned_reasoning_effort: built.pinned_reasoning_effort,
            synced_parent_settings_epoch,
            activity_hub,
        })
    }

    /// Atomically verifies liveness/epoch under `state`, commits a freshly built
    /// or hot-resumed child [`Agent`], spawns its supervisor, and inserts the task
    /// handle inside the same critical section (zero TOCTOU window with `cancel()`/`shutdown()`).
    pub(super) async fn commit_and_spawn_child(
        &self,
        payload: ChildSpawnPayload,
    ) -> (bool, Option<LentTreeSlotPermit>) {
        let mut state = self.inner.state.lock().await;
        let (agent_id, run_epoch, token_cancelled) = match &payload {
            ChildSpawnPayload::Prepared {
                agent_id,
                run_epoch,
                token,
                ..
            } => (agent_id.clone(), *run_epoch, token.is_cancelled()),
            ChildSpawnPayload::HotResume { launch, .. } => (
                launch.agent_id.clone(),
                launch.run_epoch,
                launch.token.is_cancelled(),
            ),
        };
        let still_running = state.agents.get(&agent_id).is_some_and(|agent| {
            agent.status == SubagentStatusLabel::Running
                && agent.run_epoch == run_epoch
                && matches!(agent.run_state, ChildRunState::PendingStart)
        });
        let can_spawn =
            !self.inner.session_token.is_cancelled() && !token_cancelled && still_running;
        if !can_spawn {
            let unused_lent = match payload {
                ChildSpawnPayload::Prepared {
                    prepared,
                    slot_source,
                    ..
                } => {
                    drop(state);
                    let _ = Box::pin(prepared.agent.close()).await;
                    match slot_source {
                        ChildSlotSource::Controller(ctrl) => {
                            ctrl.release_permanently();
                            None
                        }
                        ChildSlotSource::Wake(claimed) => {
                            claimed.and_then(ClaimedWakePermit::into_unused_lent)
                        }
                    }
                }
                ChildSpawnPayload::HotResume {
                    launch,
                    claimed_permit,
                    ..
                } => {
                    drop(state);
                    if still_running {
                        Box::pin(self.mark_cancelled_and_schedule(&agent_id, run_epoch)).await;
                    }
                    if let Some(ctrl) = launch.slot_controller {
                        ctrl.release_permanently();
                    }
                    claimed_permit.and_then(ClaimedWakePermit::into_unused_lent)
                }
            };
            return (false, unused_lent);
        }
        let Some(agent) = state.agents.get_mut(&agent_id) else {
            let unused_lent = match payload {
                ChildSpawnPayload::Prepared {
                    slot_source: ChildSlotSource::Wake(claimed),
                    ..
                }
                | ChildSpawnPayload::HotResume {
                    claimed_permit: claimed,
                    ..
                } => claimed.and_then(ClaimedWakePermit::into_unused_lent),
                ChildSpawnPayload::Prepared {
                    slot_source: ChildSlotSource::Controller(ctrl),
                    ..
                } => {
                    ctrl.release_permanently();
                    None
                }
            };
            return (false, unused_lent);
        };
        let launch = match payload {
            ChildSpawnPayload::Prepared {
                agent_id,
                task_id,
                run_epoch,
                token,
                prepared,
                cold_wake_prompt,
                slot_source,
            } => {
                let prompt = match cold_wake_prompt {
                    Some(prompt) => {
                        agent.summary = "handling follow-up".to_owned();
                        agent.diagnostics = None;
                        agent.completion_notification_acknowledged = false;
                        agent.started_at = Some(tokio::time::Instant::now());
                        agent.emit_wake_input_accepted(prompt.clone());
                        prompt
                    }
                    None => {
                        if agent.started_at.is_none() {
                            agent.started_at = Some(tokio::time::Instant::now());
                        }
                        prepared.task.task().to_owned()
                    }
                };
                agent.task = prepared.task.clone();
                agent.agent = Some(prepared.agent.clone());
                agent.generation_config = Some(prepared.generation_config.clone());
                agent.resolved_model = prepared.resolved_model;
                agent.context_window_tokens = prepared.context_window_tokens;
                agent.inherits_parent_primary_model = prepared.inherits_parent_primary_model;
                agent.pinned_reasoning_effort = prepared.pinned_reasoning_effort;
                agent.synced_parent_settings_epoch = prepared.synced_parent_settings_epoch;
                let slot_controller = match slot_source {
                    ChildSlotSource::Controller(ctrl) => Some(ctrl),
                    ChildSlotSource::Wake(claimed) => claimed
                        .map(|p| p.into_slot_controller(Arc::clone(&self.inner.tree_slot_pool))),
                };
                ChildLoopLaunch {
                    agent_id,
                    task_id,
                    run_epoch,
                    task: prepared.task,
                    prompt,
                    token,
                    agent: prepared.agent,
                    generation_config: prepared.generation_config,
                    activity_hub: prepared.activity_hub,
                    event_tx: agent.event_tx.clone(),
                    slot_controller,
                    reported_usage_baseline: agent.usage,
                }
            }
            ChildSpawnPayload::HotResume {
                mut launch,
                claimed_permit,
                synced_epoch_update,
                synced_model_update,
            } => {
                agent.task = launch.task.clone();
                agent.started_at = Some(tokio::time::Instant::now());
                if let Some(synced_epoch) = synced_epoch_update {
                    agent.synced_parent_settings_epoch = synced_epoch;
                    agent.generation_config = Some(launch.generation_config.clone());
                }
                if let Some((model, context_window)) = synced_model_update {
                    agent.resolved_model = Some(model);
                    agent.context_window_tokens = context_window;
                }
                if launch.slot_controller.is_none() {
                    launch.slot_controller = claimed_permit
                        .map(|p| p.into_slot_controller(Arc::clone(&self.inner.tree_slot_pool)));
                }
                *launch
            }
        };
        let handle_id = launch.agent_id.clone();
        let handle = spawn_child_loop(self.clone(), launch);
        state.handles.insert(handle_id, handle);
        (true, None)
    }

    pub(super) async fn commit_pre_start_status(
        &self,
        agent_id: &SubagentId,
        expected_run_epoch: u64,
        status: SubagentStatusLabel,
        summary: &str,
        diagnostics: merry_core::ErrorInfo,
    ) {
        let sink = self.attached_event_sink();
        commit_terminal_transition(
            self,
            agent_id,
            expected_run_epoch,
            sink.as_ref(),
            None,
            0,
            |agent, elapsed_ms| {
                agent.elapsed_ms = elapsed_ms;
                agent.status = status.clone();
                agent.summary = summary.to_owned();
                agent.diagnostics = Some(diagnostics.clone());
            },
        )
        .await;
    }

    #[cfg(test)]
    pub(super) async fn mark_failed_and_schedule(
        &self,
        agent_id: &SubagentId,
        expected_run_epoch: u64,
        summary: &str,
        diagnostics: merry_core::ErrorInfo,
    ) {
        self.commit_pre_start_status(
            agent_id,
            expected_run_epoch,
            SubagentStatusLabel::Failed,
            summary,
            diagnostics,
        )
        .await;
    }

    pub(super) async fn mark_cancelled_and_schedule(
        &self,
        agent_id: &SubagentId,
        expected_run_epoch: u64,
    ) {
        self.commit_pre_start_status(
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
    }

    pub(super) async fn spawn_queued_waiters(&self, queued: Vec<QueuedChildStart>) {
        if queued.is_empty() {
            return;
        }
        let mut state = self.inner.state.lock().await;
        for item in queued {
            let can_wait = !self.inner.session_token.is_cancelled()
                && !item.cancellation_token.is_cancelled()
                && state.agents.get(&item.agent_id).is_some_and(|agent| {
                    agent.status == SubagentStatusLabel::Queued
                        && agent.run_epoch == item.run_epoch
                        && matches!(agent.run_state, ChildRunState::PendingStart)
                });
            if !can_wait {
                drop(item);
                continue;
            }
            let agent_id = item.agent_id.clone();
            let handle = spawn_queued_child_waiter(self.clone(), item);
            state.handles.insert(agent_id, handle);
        }
    }

    pub(super) async fn start_reserved_children(&self, starts: Vec<ReservedChildStart>) {
        for start in starts {
            let agent_id = start.agent_id.clone();
            let run_epoch = start.run_epoch;
            let (status, summary, diagnostics) = match self.try_spawn_reserved_child(start).await {
                Ok(true) => continue,
                Ok(false) => (
                    SubagentStatusLabel::Cancelled,
                    "child cancelled before runtime start",
                    error_info(
                        "subagent_cancelled",
                        "child cancellation requested before runtime start",
                    ),
                ),
                Err(error) => (
                    SubagentStatusLabel::Failed,
                    "child runtime start failed",
                    error_info("subagent_start_error", error.to_string()),
                ),
            };
            self.commit_pre_start_status(&agent_id, run_epoch, status, summary, diagnostics)
                .await;
        }
    }

    async fn try_spawn_reserved_child(
        &self,
        start: ReservedChildStart,
    ) -> Result<bool, crate::RuntimeError> {
        if self.inner.session_token.is_cancelled() || start.cancellation_token.is_cancelled() {
            start.slot_controller.release_permanently();
            return Ok(false);
        }
        let prepared = match self
            .build_child_agent_prepared(
                &start.agent_id,
                start.task.clone(),
                start.task_anchor.clone(),
                None,
            )
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                start.slot_controller.release_permanently();
                return Err(error);
            }
        };
        let (spawned, _unused) = self
            .commit_and_spawn_child(ChildSpawnPayload::Prepared {
                agent_id: start.agent_id,
                task_id: start.task_id,
                run_epoch: start.run_epoch,
                token: start.cancellation_token,
                prepared: Box::new(prepared),
                cold_wake_prompt: None,
                slot_source: ChildSlotSource::Controller(start.slot_controller),
            })
            .await;
        Ok(spawned)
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
    tokio::spawn(run_child_loop_body(manager, launch))
}

async fn run_child_loop_body(manager: SubagentManager, mut launch: ChildLoopLaunch) {
    let mut activity_reducer = SubagentActivityReducer::new(
        launch.agent_id.clone(),
        launch.task_id.clone(),
        launch.run_epoch,
    );
    let slot_controller = match launch.slot_controller.take() {
        Some(ctrl) => ctrl,
        None => {
            let wait_tracker = launch.agent.runtime().wait_tracker();
            let Some(tree_permit) = manager
                .inner
                .tree_slot_pool
                .acquire_tree_cancellable(
                    &launch.token,
                    Some(&manager.inner.session_token),
                    Some(&wait_tracker),
                    TreeAcquireKind::NonStartup,
                )
                .await
            else {
                finish_start_failure(
                    manager,
                    &launch,
                    &mut activity_reducer,
                    "child cancelled while waiting for execution slot",
                    "subagent_cancelled",
                    "child cancellation requested while waiting for execution slot".to_owned(),
                )
                .await;
                return;
            };
            ChildSlotController::new(Arc::clone(&manager.inner.tree_slot_pool), None, tree_permit)
        }
    };
    let _slot_scope = RuntimeSlotScope::attach(launch.agent.runtime().clone(), slot_controller);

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
    // Seed from the parent's last reported usage baseline (not `runtime().usage()`)
    // so delayed descendant usage accumulated while this child was idle/Blocked
    // is reconciled into the parent on wake rather than evaporated.
    let mut reported_usage = launch.reported_usage_baseline;
    let initial_tokens = launch
        .agent
        .runtime()
        .usage()
        .await
        .map_or(0, |u| u.total.total_tokens);
    let epoch_started_at = tokio::time::Instant::now();

    let total_max_turns = launch.task.max_model_turns();
    let total_timeout = launch.task.timeout_secs().map(Duration::from_secs);
    let total_max_tokens = launch.task.max_total_tokens();
    let mut current_prompt = launch.prompt.clone();
    let mut remaining_buffered = VecDeque::new();
    let mut segment_id: u64 = 0;
    let mut accumulated_turns: u32 = 0;
    let mut accumulated_tool_calls: u32 = 0;
    let mut accumulated_failed_tool_calls: u32 = 0;
    let mut accumulated_changed_paths = std::collections::BTreeSet::new();
    let mut accumulated_commands_run = Vec::new();
    let (turn_result, final_result) = loop {
        segment_id = segment_id.saturating_add(1);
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
        let started_run = StepInput::user_text(&current_prompt)
            .map_err(|error| {
                (
                    crate::AgentError::from(error),
                    "child task input was rejected",
                    "subagent_input_error",
                )
            })
            .and_then(|input| {
                let mut step_context = StepContext::new(launch.token.clone())
                    .with_generation_config(launch.generation_config.clone());
                if let Some(contract) = launch.task.final_output_contract() {
                    step_context = step_context.with_final_output_contract(contract.clone());
                }
                let turn_request = TurnRequest::new(input, step_context).with_budget(
                    turn_budget_for_segment(remaining_turns, remaining_timeout, remaining_tokens),
                );
                launch.agent.start_turn(turn_request).map_err(|error| {
                    (
                        error,
                        "child agent run failed to start",
                        "subagent_stream_start_error",
                    )
                })
            });
        let (mut stream, active_run) = match started_run {
            Ok(run) => {
                let (stream, input, control) = run.split();
                (
                    stream,
                    ActiveChildRun {
                        input,
                        control,
                        segment_id,
                    },
                )
            }
            Err((error, summary, code)) => {
                if segment_id == 1 {
                    finish_start_failure(
                        manager,
                        &launch,
                        &mut activity_reducer,
                        summary,
                        code,
                        error.to_string(),
                    )
                    .await;
                    return;
                }
                break (Err(error), None);
            }
        };

        let mounted = {
            let mut state = manager.inner.state.lock().await;
            if let Some(agent) = state.agents.get_mut(&launch.agent_id)
                && agent.run_epoch == launch.run_epoch
                && !agent.status.is_terminal()
                && !matches!(agent.run_state, ChildRunState::CommittingTerminal)
            {
                agent.run_state = ChildRunState::Active(active_run.clone());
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
                    match active_run.deliver(*delivery, msg).await {
                        Err(crate::AgentError::RunClosed) => break,
                        Ok(()) | Err(_) => {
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
                            if let merry_core::RuntimeEvent::UsageUpdated { usage, .. } = &event {
                                super::events::fold_incremental_child_usage(
                                    sink.as_ref(),
                                    &mut reported_usage,
                                    usage.total,
                                )
                                .await;
                            }
                            let measurable_rate = match &event {
                                merry_core::RuntimeEvent::ModelOutputRateUpdated {
                                    rate: Some(rate),
                                    ..
                                } if rate.tokens_per_second().is_some() => Some(*rate),
                                _ => None,
                            };
                            let delta_bytes = observed_event_output_bytes(&event);
                            if delta_bytes > 0 || measurable_rate.is_some() {
                                let mut guard = manager.inner.state.lock().await;
                                if let Some(agent) = guard.agents.get_mut(&launch.agent_id)
                                    && agent.run_epoch == launch.run_epoch
                                    && !agent.status.is_terminal()
                                {
                                    if delta_bytes > 0 {
                                        agent.raw_output_bytes =
                                            agent.raw_output_bytes.saturating_add(delta_bytes);
                                    }
                                    if let Some(rate) = measurable_rate {
                                        agent.last_output_rate = Some(rate);
                                    }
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
            Ok(result) => ChildLoopProjection::from_result(launch.agent.runtime(), result).await,
            Err(_) => ChildLoopProjection::default(),
        };
        accumulated_turns = accumulated_turns.saturating_add(segment_projection.turns_used);
        accumulated_tool_calls =
            accumulated_tool_calls.saturating_add(segment_projection.tool_calls);
        accumulated_failed_tool_calls =
            accumulated_failed_tool_calls.saturating_add(segment_projection.failed_tool_calls);
        accumulated_changed_paths.extend(segment_projection.changed_paths);
        accumulated_commands_run.extend(segment_projection.commands_run);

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
                crate::AgentLoopStatus::Completed | crate::AgentLoopStatus::StoppedByHook { .. }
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

        break (segment_result, segment_projection.result);
    };
    super::receipt::finalize_commands_run(&mut accumulated_commands_run);
    let child_projection = ChildLoopProjection {
        result: final_result,
        changed_paths: accumulated_changed_paths.into_iter().collect(),
        commands_run: accumulated_commands_run,
        failed_tool_calls: accumulated_failed_tool_calls,
        tool_calls: accumulated_tool_calls,
        turns_used: accumulated_turns,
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
}

pub(super) use super::manager_helpers::{
    apply_built_task_overrides, error_info, generation_config_for_child_task_with_parent,
    observed_event_output_bytes,
};
