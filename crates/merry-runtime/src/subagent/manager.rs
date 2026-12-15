use super::child::{error_info, publish_terminal_activity_snapshot};
use super::events::{
    PersistedSubagentRecord, SubagentEventSink, emit_terminal_event_and_persist,
    to_public_subagent_status,
};
use super::manager_helpers::{
    ReservedChildStart, batch_running_child_count, default_wait_target_ids,
    ensure_scope_within_parent, ensure_working_dir_not_forbidden, initial_summary,
    intersect_scope_paths, paths_to_strings, reserve_queued_starts_locked, running_child_count,
    selected_statuses, wait_mode_satisfied,
};
use super::protocol::{
    RejectedSubagentView, SpawnSubagentsOutput, SpawnedSubagentStatusLabel, SpawnedSubagentView,
    WaitMode, WaitSubagentsOutput,
};
use super::{
    ChildRuntimeFactory, ChildWorkspaceScope, LiveAgentEnv, SubagentActivityHub, SubagentConfig,
    SubagentError, SubagentLimitBehavior, SubagentResultView, SubagentStatusLabel,
    SubagentStatusView, SubagentTaskSpec,
};
use crate::{FileSessionStore, RuntimeError, TaskAnchor, runtime::RuntimeInner};
use merry_core::{ErrorInfo, SessionId, SubagentActivityPhase, SubagentId, SubagentTaskId};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, Notify, broadcast};
use tokio_util::sync::CancellationToken;

pub(super) const SUBAGENT_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Lazy inspection handle returned when a product surface drills into a subagent.
pub struct SubagentInspectSession {
    /// Current compact status snapshot for the subagent.
    pub status: SubagentStatusView,
    /// Original delegated task prompt.
    pub task: String,
    /// Durable transcript items recorded in the child runtime so far.
    pub transcript: Vec<crate::SessionTranscriptItem>,
    /// Live runtime event stream emitted while the child executes.
    pub events: broadcast::Receiver<merry_core::RuntimeEvent>,
}

/// Shared runtime-owned state backing a [`SubagentManager`].
pub(super) struct SubagentManagerInner {
    pub(super) parent_session_id: SessionId,
    pub(super) depth: u8,
    pub(super) max_depth: u8,
    pub(super) owner_runtime: OnceLock<Weak<RuntimeInner>>,
    pub(super) owner_workspace_scope: OnceLock<ChildWorkspaceScope>,
    pub(super) workspace_root: OnceLock<PathBuf>,
    pub(super) effective_working_dir: OnceLock<PathBuf>,
    pub(super) enabled: AtomicBool,
    pub(super) max_threads: AtomicUsize,
    pub(super) min_model_turns: AtomicU32,
    pub(super) max_model_turns: AtomicU32,
    pub(super) default_timeout_secs: AtomicU64,
    pub(super) foreground_wait_budget_secs: AtomicU64,
    pub(super) max_total_tokens: AtomicU64,
    pub(super) limit_behavior: StdMutex<SubagentLimitBehavior>,
    pub(super) has_agents: AtomicBool,
    pub(super) factory: Arc<dyn ChildRuntimeFactory>,
    pub(super) state: Mutex<SubagentManagerState>,
    pub(super) notify: Notify,
    pub(super) completion_notifications: Mutex<VecDeque<SubagentStatusView>>,
    pub(super) completion_notify: Arc<Notify>,
    pub(super) next_id: AtomicU64,
    pub(super) next_batch_id: AtomicU64,
    pub(super) session_token: CancellationToken,
}

/// Runtime-owned manager for bounded child agent execution.
#[derive(Clone)]
pub struct SubagentManager {
    pub(super) inner: Arc<SubagentManagerInner>,
}

#[derive(Default)]
pub(super) struct SubagentManagerState {
    pub(super) agents: BTreeMap<SubagentId, ManagedSubagent>,
    pub(super) batches: BTreeMap<u64, SubagentBatch>,
    pub(super) handles: BTreeMap<SubagentId, tokio::task::JoinHandle<()>>,
}

#[derive(Debug, Clone)]
pub(super) struct SubagentBatch {
    pub(super) max_concurrency: usize,
}

#[derive(Clone)]
pub(super) struct ManagedSubagent {
    pub(super) batch_id: u64,
    pub(super) agent_id: SubagentId,
    pub(super) task_id: SubagentTaskId,
    pub(super) task: SubagentTaskSpec,
    pub(super) task_anchor: TaskAnchor,
    pub(super) status: SubagentStatusLabel,
    pub(super) summary: String,
    pub(super) result: Option<SubagentResultView>,
    pub(super) output_paths: Vec<String>,
    pub(super) changed_paths: Vec<String>,
    pub(super) diagnostics: Option<ErrorInfo>,
    pub(super) cancellation_token: CancellationToken,
    pub(super) completion_notification_acknowledged: bool,
    pub(super) runtime: Option<crate::Runtime>,
    pub(super) generation_config: Option<merry_llm::GenerationConfig>,
    pub(super) inherits_parent_primary_model: bool,
    pub(super) pinned_reasoning_effort: Option<merry_llm::ReasoningEffort>,
    pub(super) synced_parent_settings_epoch: u64,
    pub(super) event_tx: broadcast::Sender<merry_core::RuntimeEvent>,
    pub(super) pending_follow_ups: VecDeque<String>,
    pub(super) resume_turn_override: Option<u32>,
    pub(super) started_at: Option<tokio::time::Instant>,
    pub(super) turns_used: u32,
    pub(super) tool_calls: u32,
    pub(super) elapsed_ms: u64,
    pub(super) usage: Option<merry_core::ModelUsage>,
    pub(super) raw_output_bytes: u64,
    pub(super) run_epoch: u64,
}

impl SubagentManager {
    /// Creates a subagent manager for one parent session.
    #[must_use]
    pub fn new(
        parent_session_id: SessionId,
        config: SubagentConfig,
        factory: Arc<dyn ChildRuntimeFactory>,
    ) -> Self {
        Self::runtime_controlled(parent_session_id, config, factory, true)
    }

    /// Creates a manager whose spawn policy can be changed by interactive runtime control.
    #[must_use]
    pub fn runtime_controlled(
        parent_session_id: SessionId,
        config: SubagentConfig,
        factory: Arc<dyn ChildRuntimeFactory>,
        enabled: bool,
    ) -> Self {
        Self::runtime_controlled_at_depth(parent_session_id, config, factory, enabled, 0)
    }

    /// Creates a manager for a child runtime at a known delegation depth.
    #[must_use]
    pub fn runtime_controlled_at_depth(
        parent_session_id: SessionId,
        config: SubagentConfig,
        factory: Arc<dyn ChildRuntimeFactory>,
        enabled: bool,
        depth: u8,
    ) -> Self {
        Self {
            inner: Arc::new(SubagentManagerInner {
                parent_session_id,
                depth,
                max_depth: config.max_depth(),
                owner_runtime: OnceLock::new(),
                owner_workspace_scope: OnceLock::new(),
                workspace_root: OnceLock::new(),
                effective_working_dir: OnceLock::new(),
                enabled: AtomicBool::new(enabled),
                max_threads: AtomicUsize::new(config.max_threads()),
                min_model_turns: AtomicU32::new(config.min_model_turns()),
                max_model_turns: AtomicU32::new(config.max_model_turns()),
                default_timeout_secs: AtomicU64::new(config.default_timeout_secs().unwrap_or(0)),
                foreground_wait_budget_secs: AtomicU64::new(config.foreground_wait_budget_secs()),
                max_total_tokens: AtomicU64::new(config.max_total_tokens().unwrap_or(0)),
                limit_behavior: StdMutex::new(config.limit_behavior()),
                has_agents: AtomicBool::new(false),
                factory,
                state: Mutex::new(SubagentManagerState::default()),
                notify: Notify::new(),
                completion_notifications: Mutex::new(VecDeque::new()),
                completion_notify: Arc::new(Notify::new()),
                next_id: AtomicU64::new(1),
                next_batch_id: AtomicU64::new(1),
                session_token: CancellationToken::new(),
            }),
        }
    }

    /// One-time attachment of the owning `RuntimeInner` weak pointer and
    /// immutable layer metadata after `Arc<RuntimeInner>` is constructed.
    pub(crate) fn attach_owner_runtime(
        &self,
        owner: Weak<RuntimeInner>,
        workspace_root: Option<PathBuf>,
        owner_workspace_scope: ChildWorkspaceScope,
    ) {
        let effective_dir = owner_workspace_scope
            .working_dir()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let attached = self.inner.owner_runtime.set(owner).is_ok();
        debug_assert!(
            attached,
            "SubagentManager::attach_owner_runtime must only be called once per manager"
        );
        let _ = self.inner.owner_workspace_scope.set(owner_workspace_scope);
        if let Some(root) = workspace_root {
            let _ = self.inner.workspace_root.set(root);
        }
        let _ = self.inner.effective_working_dir.set(effective_dir);
    }

    fn upgrade_owner(&self) -> Option<Arc<RuntimeInner>> {
        self.inner.owner_runtime.get().and_then(Weak::upgrade)
    }

    /// Pulls the current live inheritable environment directly from the owning
    /// `RuntimeInner` via `Weak::upgrade()`.
    pub async fn live_env(&self) -> Option<LiveAgentEnv> {
        let owner = self.upgrade_owner()?;
        let workspace_scope = self
            .inner
            .owner_workspace_scope
            .get()
            .cloned()
            .unwrap_or_else(ChildWorkspaceScope::workspace_root);
        let workspace_root = self.inner.workspace_root.get().cloned();
        let effective_working_dir = self
            .inner
            .effective_working_dir
            .get()
            .cloned()
            .unwrap_or_else(|| PathBuf::from("."));
        owner
            .export_live_agent_env(
                self.inner.depth,
                workspace_root,
                effective_working_dir,
                workspace_scope,
            )
            .await
    }

    pub(super) fn attached_activity_hub(&self) -> Option<Arc<SubagentActivityHub>> {
        self.upgrade_owner()
            .map(|owner| owner.subagent_activity_hub())
    }

    pub(super) fn attached_event_sink(&self) -> Option<SubagentEventSink> {
        self.upgrade_owner()
            .map(|owner| owner.subagent_event_sink())
    }

    pub(super) fn attached_child_session_store(&self) -> Option<FileSessionStore> {
        self.upgrade_owner()
            .and_then(|owner| owner.child_session_store())
    }

    /// Returns the optional default per-child cumulative token circuit breaker.
    pub(crate) fn max_total_tokens(&self) -> Option<u64> {
        match self.inner.max_total_tokens.load(Ordering::Acquire) {
            0 => None,
            limit => Some(limit),
        }
    }

    fn effective_limit_behavior(&self) -> SubagentLimitBehavior {
        *self
            .inner
            .limit_behavior
            .lock()
            .expect("subagent limit behavior mutex is not poisoned")
    }

    /// Returns the optional default wall-clock timeout in seconds for child tasks.
    pub(crate) fn default_timeout_secs(&self) -> Option<u64> {
        match self.inner.default_timeout_secs.load(Ordering::Acquire) {
            0 => None,
            secs => Some(secs),
        }
    }

    /// Returns the configured foreground wait budget before handing off to background.
    pub(crate) fn foreground_wait_budget(&self) -> Duration {
        Duration::from_secs(
            self.inner
                .foreground_wait_budget_secs
                .load(Ordering::Acquire)
                .max(1),
        )
    }

    /// Returns the session-scoped cancellation token that owns all children
    /// spawned through runtime tools, decoupled from any single tool phase.
    #[must_use]
    pub(crate) fn session_token(&self) -> &CancellationToken {
        &self.inner.session_token
    }

    /// Returns true while any managed child is queued or running.
    pub async fn has_active_agents(&self) -> bool {
        let state = self.inner.state.lock().await;
        state
            .agents
            .values()
            .any(|agent| !agent.status.is_terminal())
    }

    /// Returns whether the requested role resolves to a read-only workspace policy.
    #[must_use]
    pub(crate) fn is_read_only_role(&self, role: Option<&str>) -> bool {
        self.inner.factory.is_read_only_role(role)
    }

    pub(super) fn apply_parent_capabilities(
        &self,
        mut task: SubagentTaskSpec,
    ) -> Result<SubagentTaskSpec, SubagentError> {
        let is_read_only_role = self.inner.factory.is_read_only_role(task.role());
        let Some(owner) = self.upgrade_owner() else {
            if is_read_only_role {
                task = task.with_write_scope(Vec::<PathBuf>::new())?;
            } else if !task.write_scope_is_explicit()
                && let Some(working_dir) = task.working_dir().map(Path::to_path_buf)
            {
                task = task.with_write_scope(vec![working_dir])?;
            }
            ensure_working_dir_not_forbidden(task.working_dir(), task.forbidden_paths())?;
            return Ok(task);
        };

        let parent_tools = owner.delegatable_tool_names();
        let parent_scope = self
            .inner
            .owner_workspace_scope
            .get()
            .cloned()
            .unwrap_or_else(ChildWorkspaceScope::workspace_root);
        let parent_working_dir = self
            .inner
            .effective_working_dir
            .get()
            .map(PathBuf::as_path)
            .unwrap_or_else(|| Path::new("."));

        if let Some(composed_working_dir) =
            ChildWorkspaceScope::compose_working_dir(parent_working_dir, task.working_dir())
        {
            task = task.with_working_dir(Some(composed_working_dir))?;
        }

        if task.allowed_tools_are_explicit() {
            for tool in task.allowed_tools() {
                if !parent_tools.contains(tool) {
                    return Err(SubagentError::CapabilityExpansion {
                        field: "allowed_tools",
                        value: tool.to_string(),
                    });
                }
            }
        } else {
            task = task.with_inherited_allowed_tools(parent_tools);
        }

        if task.read_scope_is_explicit() {
            ensure_scope_within_parent("read_scope", task.read_scope(), parent_scope.read_scope())?;
        } else {
            task = task.with_read_scope(parent_scope.read_scope().to_vec())?;
        }

        if is_read_only_role {
            task = task.with_write_scope(Vec::<PathBuf>::new())?;
        } else if task.write_scope_is_explicit() {
            ensure_scope_within_parent(
                "write_scope",
                task.write_scope(),
                parent_scope.write_scope(),
            )?;
        } else if let Some(working_dir) = task.working_dir().map(Path::to_path_buf) {
            let narrowed = intersect_scope_paths(
                std::slice::from_ref(&working_dir),
                parent_scope.write_scope(),
            );
            task = task.with_write_scope(narrowed)?;
        } else {
            task = task.with_write_scope(parent_scope.write_scope().to_vec())?;
        }

        let inherited_forbidden = parent_scope.forbidden_paths();
        if task.forbidden_paths_are_explicit() {
            let mut forbidden = inherited_forbidden.to_vec();
            forbidden.extend(task.forbidden_paths().iter().cloned());
            forbidden.sort();
            forbidden.dedup();
            task = task.with_forbidden_paths(forbidden)?;
        } else {
            task = task.with_forbidden_paths(inherited_forbidden.to_vec())?;
        }

        ensure_working_dir_not_forbidden(task.working_dir(), task.forbidden_paths())?;
        Ok(task)
    }

    /// Clamps a restored child task against the current (possibly tightened)
    /// parent session capabilities before cold-waking after a session resume.
    pub(super) fn intersect_with_parent_capabilities(
        &self,
        mut task: SubagentTaskSpec,
    ) -> Result<SubagentTaskSpec, SubagentError> {
        let Some(owner) = self.upgrade_owner() else {
            ensure_working_dir_not_forbidden(task.working_dir(), task.forbidden_paths())?;
            return Ok(task);
        };
        let parent_tools = owner.delegatable_tool_names();
        let parent_scope = self
            .inner
            .owner_workspace_scope
            .get()
            .cloned()
            .unwrap_or_else(ChildWorkspaceScope::workspace_root);

        if task.allowed_tools_are_explicit() {
            let clamped_tools = task
                .allowed_tools()
                .iter()
                .filter(|tool| parent_tools.contains(tool))
                .cloned()
                .collect::<Vec<_>>();
            task = task.with_allowed_tools(clamped_tools);
        } else {
            task = task.with_inherited_allowed_tools(parent_tools);
        }

        let clamped_read = intersect_scope_paths(task.read_scope(), parent_scope.read_scope());
        task = task.with_read_scope(clamped_read)?;

        let clamped_write = intersect_scope_paths(task.write_scope(), parent_scope.write_scope());
        task = task.with_write_scope(clamped_write)?;

        let mut forbidden = parent_scope.forbidden_paths().to_vec();
        forbidden.extend(task.forbidden_paths().iter().cloned());
        forbidden.sort();
        forbidden.dedup();
        task = task.with_forbidden_paths(forbidden)?;

        ensure_working_dir_not_forbidden(task.working_dir(), task.forbidden_paths())?;
        Ok(task)
    }

    pub(crate) async fn update_policy(
        &self,
        enabled: bool,
        config: SubagentConfig,
    ) -> Result<(), RuntimeError> {
        self.inner
            .max_threads
            .store(config.max_threads(), Ordering::Release);
        self.inner
            .min_model_turns
            .store(config.min_model_turns(), Ordering::Release);
        self.inner
            .max_model_turns
            .store(config.max_model_turns(), Ordering::Release);
        self.inner.default_timeout_secs.store(
            config.default_timeout_secs().unwrap_or(0),
            Ordering::Release,
        );
        self.inner
            .foreground_wait_budget_secs
            .store(config.foreground_wait_budget_secs(), Ordering::Release);
        self.inner
            .max_total_tokens
            .store(config.max_total_tokens().unwrap_or(0), Ordering::Release);
        *self
            .inner
            .limit_behavior
            .lock()
            .expect("subagent limit behavior mutex is not poisoned") = config.limit_behavior();
        self.inner.enabled.store(enabled, Ordering::Release);
        if enabled {
            let mut state = self.inner.state.lock().await;
            let starts = self.reserve_queued_starts_locked(&mut state);
            drop(state);
            self.start_reserved_children(starts).await;
        }
        Ok(())
    }

    pub(super) fn effective_max_threads(&self) -> usize {
        if self.inner.enabled.load(Ordering::Acquire) {
            self.inner.max_threads.load(Ordering::Acquire)
        } else {
            0
        }
    }

    /// Returns compact status views for all managed children.
    pub async fn snapshot(&self) -> Vec<SubagentStatusView> {
        let state = self.inner.state.lock().await;
        state
            .agents
            .values()
            .map(ManagedSubagent::status_view)
            .collect()
    }

    /// Returns the configured minimum model-turn budget for explicit child task inputs.
    pub(crate) fn min_model_turns(&self) -> u32 {
        self.inner.min_model_turns.load(Ordering::Acquire)
    }

    /// Returns the configured maximum model-turn budget for explicit child task
    /// inputs and the default for omitted budgets.
    pub(crate) fn max_model_turns(&self) -> u32 {
        self.inner.max_model_turns.load(Ordering::Acquire)
    }

    /// Returns the notification primitive used to wake a parent continuation
    /// when a child reaches a terminal state.
    pub(crate) fn completion_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.completion_notify)
    }

    /// Drains terminal child notifications for delivery to the parent model.
    pub(crate) async fn take_completion_notifications(&self) -> Vec<SubagentStatusView> {
        let mut notifications = self.inner.completion_notifications.lock().await;
        let statuses = notifications.drain(..).collect::<Vec<_>>();
        if statuses.is_empty() {
            return statuses;
        }

        let mut state = self.inner.state.lock().await;
        for status in &statuses {
            if let Some(agent) = state.agents.get_mut(&status.agent_id) {
                agent.completion_notification_acknowledged = true;
            }
        }
        statuses
    }

    pub(crate) async fn has_completion_notifications(&self) -> bool {
        !self.inner.completion_notifications.lock().await.is_empty()
    }

    pub(super) async fn enqueue_completion_notification(&self, status: SubagentStatusView) {
        // Queue and acknowledgement paths all take these locks in this order.
        // The state check closes the race where wait() observes a terminal
        // child just before its completion notification is enqueued.
        let mut notifications = self.inner.completion_notifications.lock().await;
        let state_guard = self.inner.state.lock().await;
        if state_guard
            .agents
            .get(&status.agent_id)
            .is_some_and(|agent| agent.completion_notification_acknowledged)
        {
            return;
        }
        notifications.push_back(status);
        drop(state_guard);
        drop(notifications);
        self.inner.completion_notify.notify_waiters();
    }

    async fn acknowledge_completion_notifications(&self, agent_ids: &[SubagentId]) {
        let mut notifications = self.inner.completion_notifications.lock().await;
        notifications.retain(|status| !agent_ids.contains(&status.agent_id));

        let mut state = self.inner.state.lock().await;
        for agent_id in agent_ids {
            if let Some(agent) = state.agents.get_mut(agent_id)
                && agent.status.is_terminal()
            {
                agent.completion_notification_acknowledged = true;
            }
        }
    }

    /// Accepts a batch of child tasks, starting only the initial bounded slice.
    pub async fn spawn(
        &self,
        tasks: Vec<SubagentTaskSpec>,
        max_concurrency: Option<usize>,
        parent_token: CancellationToken,
    ) -> Result<SpawnSubagentsOutput, RuntimeError> {
        if self.inner.depth >= self.inner.max_depth {
            return Ok(SpawnSubagentsOutput {
                spawned: Vec::new(),
                rejected: (0..tasks.len())
                    .map(|task_index| RejectedSubagentView {
                        task_index,
                        reason: "maximum subagent delegation depth reached".to_owned(),
                    })
                    .collect(),
                wait_result: None,
                background_handoff: None,
            });
        }
        if !self.inner.enabled.load(Ordering::Acquire) {
            return Ok(SpawnSubagentsOutput {
                spawned: Vec::new(),
                rejected: (0..tasks.len())
                    .map(|task_index| RejectedSubagentView {
                        task_index,
                        reason: "subagent spawning is disabled".to_owned(),
                    })
                    .collect(),
                wait_result: None,
                background_handoff: None,
            });
        }
        let mut inherited_tasks = Vec::with_capacity(tasks.len());
        let mut rejected = Vec::new();
        for (task_index, task) in tasks.into_iter().enumerate() {
            if let Err(error) = super::spec::validate_task_max_model_turns(
                task.max_model_turns(),
                self.min_model_turns(),
                self.max_model_turns(),
            ) {
                rejected.push(RejectedSubagentView {
                    task_index,
                    reason: error.to_string(),
                });
                continue;
            }
            match self.apply_parent_capabilities(task) {
                Ok(task) => inherited_tasks.push((task_index, task)),
                Err(error) => rejected.push(RejectedSubagentView {
                    task_index,
                    reason: error.to_string(),
                }),
            }
        }
        let conflict_tasks = inherited_tasks
            .iter()
            .map(|(_, task)| task.clone())
            .collect::<Vec<_>>();
        if let Err(error) = super::spec::validate_no_write_scope_conflicts(&conflict_tasks) {
            let reason = error.to_string();
            rejected.extend(
                inherited_tasks
                    .iter()
                    .map(|(task_index, _)| RejectedSubagentView {
                        task_index: *task_index,
                        reason: reason.clone(),
                    }),
            );
            return Ok(SpawnSubagentsOutput {
                spawned: Vec::new(),
                rejected,
                wait_result: None,
                background_handoff: None,
            });
        }

        let task_inputs = inherited_tasks
            .into_iter()
            .map(|(task_index, task)| {
                TaskAnchor::new(task.task())
                    .map(|task_anchor| (task_index, task, task_anchor))
                    .map_err(RuntimeError::from)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut accepted_tasks = Vec::with_capacity(task_inputs.len());
        let batch_id = self.inner.next_batch_id.fetch_add(1, Ordering::SeqCst);
        for (task_index, task, task_anchor) in task_inputs {
            let number = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
            let agent_id = SubagentId::new(&format!("agent-{number}"))?;
            let task_id = SubagentTaskId::new(&format!("task-{number}"))?;
            accepted_tasks.push((task_index, agent_id, task_id, task, task_anchor));
        }

        if accepted_tasks.is_empty() {
            return Ok(SpawnSubagentsOutput {
                spawned: Vec::new(),
                rejected,
                wait_result: None,
                background_handoff: None,
            });
        }

        self.inner.has_agents.store(true, Ordering::Release);
        let batch_max_concurrency = max_concurrency
            .unwrap_or(accepted_tasks.len())
            .min(accepted_tasks.len());
        let mut spawned = Vec::with_capacity(accepted_tasks.len());
        let mut to_start = Vec::new();
        let mut state = self.inner.state.lock().await;
        state.batches.insert(
            batch_id,
            SubagentBatch {
                max_concurrency: batch_max_concurrency,
            },
        );

        for (task_index, agent_id, task_id, task, task_anchor) in accepted_tasks {
            let child_token = parent_token.child_token();
            let starts_now = running_child_count(&state) < self.effective_max_threads()
                && batch_running_child_count(&state, batch_id) < batch_max_concurrency;
            if !starts_now && self.effective_limit_behavior() == SubagentLimitBehavior::Fail {
                rejected.push(RejectedSubagentView {
                    task_index,
                    reason: format!(
                        "maximum concurrent subagents ({}) reached (limit_behavior = fail)",
                        self.effective_max_threads()
                    ),
                });
                continue;
            }
            let managed_status = if starts_now {
                SubagentStatusLabel::Running
            } else {
                SubagentStatusLabel::Queued
            };

            let (event_tx, _) = broadcast::channel(SUBAGENT_EVENT_CHANNEL_CAPACITY);
            let managed = ManagedSubagent {
                batch_id,
                agent_id: agent_id.clone(),
                task_id: task_id.clone(),
                task: task.clone(),
                task_anchor: task_anchor.clone(),
                status: managed_status.clone(),
                summary: initial_summary(managed_status),
                result: None,
                output_paths: Vec::new(),
                changed_paths: Vec::new(),
                diagnostics: None,
                cancellation_token: child_token.clone(),
                completion_notification_acknowledged: false,
                runtime: None,
                generation_config: None,
                inherits_parent_primary_model: true,
                pinned_reasoning_effort: None,
                synced_parent_settings_epoch: 0,
                event_tx,
                pending_follow_ups: VecDeque::new(),
                resume_turn_override: None,
                started_at: starts_now.then(tokio::time::Instant::now),
                turns_used: 0,
                tool_calls: 0,
                elapsed_ms: 0,
                usage: None,
                raw_output_bytes: 0,
                run_epoch: 1,
            };
            state.agents.insert(agent_id.clone(), managed);

            spawned.push(SpawnedSubagentView {
                agent_id: agent_id.clone(),
                task_id: task_id.clone(),
                display_name: task.display_name().map(str::to_owned),
                role: task.role().map(str::to_owned),
                status: if starts_now {
                    SpawnedSubagentStatusLabel::Running
                } else {
                    SpawnedSubagentStatusLabel::Queued
                },
                task_anchor: task.task().to_owned(),
                read_scope: paths_to_strings(task.read_scope()),
                write_scope: paths_to_strings(task.write_scope()),
            });

            if starts_now {
                to_start.push((agent_id, task_id, 1_u64, task, task_anchor, child_token));
            }
        }
        let spawned_records = spawned
            .iter()
            .filter_map(|view| {
                let agent = state.agents.get(&view.agent_id)?;
                Some((view.clone(), PersistedSubagentRecord::from_managed(agent)))
            })
            .collect::<Vec<_>>();
        drop(state);

        if let Some(sink) = self.attached_event_sink() {
            for (view, record) in spawned_records {
                sink.emit_journal_payload(merry_core::RuntimeJournalPayload::SubagentSpawned {
                    agent_id: view.agent_id.clone(),
                    task_id: view.task_id.clone(),
                    task_anchor: view.task_anchor.clone(),
                    display_name: view.display_name.clone(),
                    role: view.role.clone(),
                })
                .await;
                if matches!(view.status, SpawnedSubagentStatusLabel::Queued) {
                    sink.emit_journal_payload(
                        merry_core::RuntimeJournalPayload::SubagentStatusChanged {
                            agent_id: view.agent_id.clone(),
                            task_id: view.task_id.clone(),
                            status: to_public_subagent_status(&SubagentStatusLabel::Queued),
                        },
                    )
                    .await;
                }
                sink.upsert_persisted_subagent(record).await;
            }
        }

        for (agent_id, task_id, run_epoch, task, task_anchor, child_token) in to_start {
            self.start_child(agent_id, task_id, run_epoch, task, task_anchor, child_token)
                .await;
        }

        Ok(SpawnSubagentsOutput {
            spawned,
            rejected,
            wait_result: None,
            background_handoff: None,
        })
    }

    /// Waits for all active children plus any terminal children whose completion
    /// has not yet been acknowledged via `wait_subagents` or `<subagent-notification>`.
    pub async fn wait_default(
        &self,
        mode: WaitMode,
        timeout: Option<Duration>,
    ) -> Result<WaitSubagentsOutput, RuntimeError> {
        let target_ids = {
            let state = self.inner.state.lock().await;
            default_wait_target_ids(&state)
        };
        if target_ids.is_empty() {
            return Ok(WaitSubagentsOutput::with_wait_state(
                Vec::new(),
                true,
                false,
            ));
        }
        self.wait(&target_ids, mode, timeout).await
    }

    /// Waits for selected children or returns their latest compact statuses on timeout.
    pub async fn wait(
        &self,
        agent_ids: &[SubagentId],
        mode: WaitMode,
        timeout: Option<Duration>,
    ) -> Result<WaitSubagentsOutput, RuntimeError> {
        if agent_ids.is_empty() {
            return Err(RuntimeError::InvalidSubagentSelection {
                operation: "wait_subagents",
            });
        }
        let deadline =
            timeout.and_then(|duration| tokio::time::Instant::now().checked_add(duration));
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let agents = self.status_for(agent_ids).await;
            if wait_mode_satisfied(mode, &agents) {
                self.acknowledge_waited_statuses(&agents).await;
                return Ok(WaitSubagentsOutput::with_wait_state(agents, true, false));
            }

            match deadline {
                Some(deadline) => {
                    if tokio::time::Instant::now() >= deadline {
                        self.acknowledge_waited_statuses(&agents).await;
                        return Ok(WaitSubagentsOutput::with_wait_state(agents, false, true));
                    }
                    if tokio::time::timeout_at(deadline, notified.as_mut())
                        .await
                        .is_err()
                    {
                        let agents = self.status_for(agent_ids).await;
                        self.acknowledge_waited_statuses(&agents).await;
                        return Ok(WaitSubagentsOutput::with_wait_state(agents, false, true));
                    }
                }
                None => notified.as_mut().await,
            }
        }
    }

    /// Cancels selected children and returns their compact statuses.
    pub async fn cancel(
        &self,
        agent_ids: &[SubagentId],
    ) -> Result<WaitSubagentsOutput, RuntimeError> {
        if agent_ids.is_empty() {
            return Err(RuntimeError::InvalidSubagentSelection {
                operation: "cancel_subagents",
            });
        }
        let mut state = self.inner.state.lock().await;
        let mut terminal_activities = Vec::new();
        let mut cancelled_events = Vec::new();
        let mut cascade_runtimes = Vec::new();
        for agent_id in agent_ids {
            if let Some(agent) = state.agents.get_mut(agent_id) {
                if let Some(runtime) = agent.runtime.clone() {
                    cascade_runtimes.push(runtime);
                }
                if agent.status.is_terminal() {
                    continue;
                }
                agent.cancellation_token.cancel();
                agent.status = SubagentStatusLabel::Cancelled;
                agent.summary = "child cancelled by parent".to_owned();
                agent.diagnostics = Some(error_info(
                    "subagent_cancelled",
                    "child cancellation requested by parent",
                ));
                agent.completion_notification_acknowledged = true;
                terminal_activities.push((
                    agent.agent_id.clone(),
                    agent.task_id.clone(),
                    agent.run_epoch,
                    SubagentActivityPhase::Cancelled,
                    agent.summary.clone(),
                ));
                cancelled_events.push((
                    PersistedSubagentRecord::from_managed(agent),
                    agent.status_view(),
                ));
            }
        }
        let agents = selected_statuses(&state, agent_ids);
        let to_start = self.reserve_queued_starts_locked(&mut state);
        drop(state);
        let activity_hub = self.attached_activity_hub();
        for (agent_id, task_id, run_epoch, phase, summary) in terminal_activities {
            publish_terminal_activity_snapshot(
                activity_hub.clone(),
                agent_id,
                task_id,
                run_epoch,
                phase,
                &summary,
            );
        }
        let sink = self.attached_event_sink();
        for (record, view) in cancelled_events {
            emit_terminal_event_and_persist(sink.as_ref(), record, &view).await;
        }
        for child_runtime in cascade_runtimes {
            if let Some(child_manager) = child_runtime.subagent_manager() {
                Box::pin(child_manager.cancel_active_children()).await;
            }
            child_runtime.shutdown_background_processes();
        }
        self.acknowledge_waited_statuses(&agents).await;
        self.inner.notify.notify_waiters();
        self.inner.completion_notify.notify_waiters();
        self.start_reserved_children(to_start).await;
        Ok(WaitSubagentsOutput::new(agents))
    }

    pub(super) fn reserve_queued_starts_locked(
        &self,
        state: &mut SubagentManagerState,
    ) -> Vec<ReservedChildStart> {
        if self.inner.session_token.is_cancelled() {
            return Vec::new();
        }
        reserve_queued_starts_locked(state, self.effective_max_threads())
    }

    pub(super) async fn status_for(&self, agent_ids: &[SubagentId]) -> Vec<SubagentStatusView> {
        let state = self.inner.state.lock().await;
        selected_statuses(&state, agent_ids)
    }

    pub(super) async fn status_for_default(&self) -> Vec<SubagentStatusView> {
        let state = self.inner.state.lock().await;
        let ids = default_wait_target_ids(&state);
        selected_statuses(&state, &ids)
    }

    pub(super) fn owner_wait_tracker(&self) -> Option<Arc<crate::runtime::ExternalWaitTracker>> {
        self.upgrade_owner()
            .map(|owner| Arc::clone(&owner.wait_tracker))
    }

    pub(super) async fn acknowledge_waited_statuses(&self, agents: &[SubagentStatusView]) {
        let agent_ids = agents
            .iter()
            .filter(|agent| agent.is_terminal())
            .map(|agent| agent.agent_id.clone())
            .collect::<Vec<_>>();
        self.acknowledge_completion_notifications(&agent_ids).await;
    }

    #[cfg(test)]
    pub(super) async fn cancellation_token_for_test(
        &self,
        agent_id: &SubagentId,
    ) -> Option<CancellationToken> {
        let state = self.inner.state.lock().await;
        state
            .agents
            .get(agent_id)
            .map(|agent| agent.cancellation_token.clone())
    }
}
