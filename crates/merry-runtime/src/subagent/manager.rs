use super::events::SubagentEventSink;
use super::manager_helpers::{
    default_wait_target_ids, selected_status_entries, wait_mode_satisfied,
};
use super::protocol::{WaitMode, WaitSubagentsOutput};
use super::slot_pool::{ChildSlotController, TreeActiveGuard, TreeSlotPool};
use super::{
    ChildAgentFactory, ChildWorkspaceScope, LiveAgentEnv, SubagentActivityHub, SubagentConfig,
    SubagentError, SubagentMessageDelivery, SubagentResultView, SubagentStatusLabel,
    SubagentStatusView, SubagentTaskSpec,
};
use crate::{
    Agent, AgentControl, AgentError, AgentInput, InterruptReason, PermissionActor, RuntimeError,
    SessionStore, TaskAnchor, UserMessageInput, runtime::RuntimeInner,
};
use merry_core::{ErrorInfo, SessionId, SubagentId, SubagentTaskId};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, OnceLock, Weak, atomic::AtomicU64},
    time::Duration,
};
use tokio::sync::{Mutex, Notify, broadcast, watch};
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
    pub(super) owner_agent_id: OnceLock<SubagentId>,
    pub(super) depth: u8,
    pub(super) max_depth: u8,
    pub(super) owner_runtime: OnceLock<Weak<RuntimeInner>>,
    pub(super) owner_workspace_scope: OnceLock<ChildWorkspaceScope>,
    pub(super) workspace_root: OnceLock<PathBuf>,
    pub(super) effective_working_dir: OnceLock<PathBuf>,
    pub(super) policy: StdMutex<(bool, SubagentConfig)>,
    pub(super) tree_slot_pool: Arc<TreeSlotPool>,
    pub(super) tree_settle_tx: Arc<watch::Sender<u64>>,
    pub(super) factory: Arc<dyn ChildAgentFactory>,
    pub(super) state: Mutex<SubagentManagerState>,
    pub(super) notify: Notify,
    pub(super) completion_notifications: Mutex<VecDeque<(u64, SubagentStatusView)>>,
    pub(super) completion_notify: Arc<Notify>,
    pub(super) next_id: AtomicU64,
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
    pub(super) handles: BTreeMap<SubagentId, tokio::task::JoinHandle<()>>,
}

/// Live input/control handles mounted while a child [`Agent`] turn is running.
#[derive(Clone)]
pub(super) struct ActiveChildRun {
    pub(super) input: AgentInput,
    pub(super) control: AgentControl,
    pub(super) segment_id: u64,
}

impl ActiveChildRun {
    pub(super) async fn deliver(
        &self,
        delivery: SubagentMessageDelivery,
        message: &str,
    ) -> Result<(), AgentError> {
        match delivery {
            SubagentMessageDelivery::Steer => self.input.steer(message).await.map(|_| ()),
            SubagentMessageDelivery::Queue => self.input.queue(message).await.map(|_| ()),
            SubagentMessageDelivery::Interrupt => match UserMessageInput::text_only(message) {
                Ok(user_msg) => {
                    self.control
                        .interrupt(InterruptReason::ParentRedirect, Some(user_msg))
                        .await
                }
                Err(_) => Ok(()),
            },
        }
    }
}

/// Live lifecycle state of a child [`Agent`] run slot on [`ManagedSubagent`].
#[derive(Clone)]
pub(super) enum ChildRunState {
    /// Child has not mounted an active run yet (or is idle/terminal between epochs).
    PendingStart,
    /// Child has mounted an active [`AgentRun`] accepting live `steer`/`queue`/`interrupt`.
    Active(ActiveChildRun),
    /// Child's event stream finished and its supervisor is running pre-terminal teardown.
    Draining,
    /// Exclusive terminal-persistence ownership claimed while persisting the final snapshot.
    CommittingTerminal,
}

#[derive(Clone)]
pub(super) struct ManagedSubagent {
    pub(super) agent_id: SubagentId,
    pub(super) task_id: SubagentTaskId,
    pub(super) task: SubagentTaskSpec,
    pub(super) task_anchor: TaskAnchor,
    pub(super) status: SubagentStatusLabel,
    pub(super) summary: String,
    pub(super) result: Option<SubagentResultView>,
    pub(super) changed_paths: Vec<String>,
    pub(super) commands_run: Vec<super::SubagentCommandSummary>,
    pub(super) failed_tool_calls: u32,
    pub(super) diagnostics: Option<ErrorInfo>,
    pub(super) cancellation_token: CancellationToken,
    pub(super) completion_notification_acknowledged: bool,
    pub(super) agent: Option<Agent>,
    pub(super) run_state: ChildRunState,
    pub(super) active_guard: Option<Arc<TreeActiveGuard>>,
    pub(super) generation_config: Option<merry_llm::GenerationConfig>,
    pub(super) resolved_model: Option<merry_llm::ModelName>,
    pub(super) context_window_tokens: Option<u64>,
    pub(super) inherits_parent_primary_model: bool,
    pub(super) pinned_reasoning_effort: Option<merry_llm::ReasoningEffort>,
    pub(super) synced_parent_settings_epoch: u64,
    pub(super) event_tx: broadcast::Sender<merry_core::RuntimeEvent>,
    pub(super) pending_queued_messages: VecDeque<(SubagentMessageDelivery, String)>,
    pub(super) started_at: Option<tokio::time::Instant>,
    pub(super) turns_used: u32,
    pub(super) tool_calls: u32,
    pub(super) elapsed_ms: u64,
    pub(super) usage: Option<merry_core::ModelUsage>,
    pub(super) last_output_rate: Option<merry_core::ModelOutputRate>,
    pub(super) raw_output_bytes: u64,
    pub(super) run_epoch: u64,
}

impl SubagentManager {
    /// Creates a subagent manager for one parent session.
    #[must_use]
    pub fn new(
        parent_session_id: SessionId,
        config: SubagentConfig,
        factory: Arc<dyn ChildAgentFactory>,
    ) -> Self {
        Self::runtime_controlled(parent_session_id, config, factory, true)
    }

    /// Creates a manager whose spawn policy can be changed by interactive runtime control.
    #[must_use]
    pub fn runtime_controlled(
        parent_session_id: SessionId,
        config: SubagentConfig,
        factory: Arc<dyn ChildAgentFactory>,
        enabled: bool,
    ) -> Self {
        Self::runtime_controlled_at_depth(parent_session_id, config, factory, enabled, 0)
    }

    /// Creates a manager for a child runtime at a known delegation depth.
    #[must_use]
    pub fn runtime_controlled_at_depth(
        parent_session_id: SessionId,
        config: SubagentConfig,
        factory: Arc<dyn ChildAgentFactory>,
        enabled: bool,
        depth: u8,
    ) -> Self {
        let (tree_settle_tx, _) = watch::channel(0);
        Self::runtime_controlled_in_tree(
            parent_session_id,
            config,
            factory,
            enabled,
            depth,
            Arc::new(TreeSlotPool::new(config.max_threads())),
            Arc::new(tree_settle_tx),
        )
    }

    /// Creates a manager participating in an existing root tree's slot pool and
    /// settlement notifier.
    #[must_use]
    pub fn runtime_controlled_in_tree(
        parent_session_id: SessionId,
        config: SubagentConfig,
        factory: Arc<dyn ChildAgentFactory>,
        enabled: bool,
        depth: u8,
        tree_slot_pool: Arc<TreeSlotPool>,
        tree_settle_tx: Arc<watch::Sender<u64>>,
    ) -> Self {
        Self {
            inner: Arc::new(SubagentManagerInner {
                parent_session_id,
                owner_agent_id: OnceLock::new(),
                depth,
                max_depth: config.max_depth(),
                owner_runtime: OnceLock::new(),
                owner_workspace_scope: OnceLock::new(),
                workspace_root: OnceLock::new(),
                effective_working_dir: OnceLock::new(),
                policy: StdMutex::new((enabled, config)),
                tree_slot_pool,
                tree_settle_tx,
                factory,
                state: Mutex::new(SubagentManagerState::default()),
                notify: Notify::new(),
                completion_notifications: Mutex::new(VecDeque::new()),
                completion_notify: Arc::new(Notify::new()),
                next_id: AtomicU64::new(1),
                session_token: CancellationToken::new(),
            }),
        }
    }

    /// Records the owning child subagent ID for hierarchical descendant ID naming
    /// (`{parent}.{n}` / `task-{parent_suffix}.{n}`).
    #[must_use]
    pub fn with_owner_agent_id(self, owner_agent_id: Option<SubagentId>) -> Self {
        if let Some(id) = owner_agent_id {
            let _ = self.inner.owner_agent_id.set(id);
        }
        self
    }

    /// Returns this manager's delegation depth (`0` for root).
    #[must_use]
    pub(crate) fn depth(&self) -> u8 {
        self.inner.depth
    }

    /// Returns the tree-shared concurrency slot pool owned or inherited by this manager.
    #[must_use]
    pub(crate) fn tree_slot_pool(&self) -> &Arc<TreeSlotPool> {
        &self.inner.tree_slot_pool
    }

    /// Returns the tree-shared settlement counter sender owned or inherited by this manager.
    #[must_use]
    pub(crate) fn tree_settle_tx(&self) -> &Arc<watch::Sender<u64>> {
        &self.inner.tree_settle_tx
    }

    /// Subscribes to monotonic tree-wide descendant settlement notifications.
    #[must_use]
    pub(crate) fn subscribe_tree_settle(&self) -> watch::Receiver<u64> {
        self.inner.tree_settle_tx.subscribe()
    }

    /// Bumps the tree-shared monotonic settlement counter so ancestors awaiting
    /// active descendants wake immediately.
    pub(super) fn notify_tree_settle(&self) {
        self.inner
            .tree_settle_tx
            .send_modify(|v| *v = v.wrapping_add(1));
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
        if let Some(upgraded) = owner.upgrade()
            && let PermissionActor::Subagent { agent_id, .. } = upgraded.permission_actor()
        {
            let _ = self.inner.owner_agent_id.set(agent_id);
        }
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

    pub(super) fn owner_slot_controller(&self) -> Option<Arc<ChildSlotController>> {
        self.upgrade_owner()?.slot_controller()
    }

    fn upgrade_owner(&self) -> Option<Arc<RuntimeInner>> {
        self.inner.owner_runtime.get().and_then(Weak::upgrade)
    }

    fn owner_workspace_scope(&self) -> ChildWorkspaceScope {
        self.inner
            .owner_workspace_scope
            .get()
            .cloned()
            .unwrap_or_else(ChildWorkspaceScope::workspace_root)
    }

    pub(super) fn policy(&self) -> (bool, SubagentConfig) {
        *self
            .inner
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Pulls the current live inheritable environment directly from the owning
    /// `RuntimeInner` via `Weak::upgrade()`.
    pub async fn live_env(&self) -> Option<LiveAgentEnv> {
        let owner = self.upgrade_owner()?;
        let workspace_scope = self.owner_workspace_scope();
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

    pub(super) fn attached_child_session_store(&self) -> Option<Arc<dyn SessionStore>> {
        self.upgrade_owner()
            .and_then(|owner| owner.child_session_store())
    }

    /// Returns the optional default per-child cumulative token circuit breaker.
    pub(crate) fn max_total_tokens(&self) -> Option<u64> {
        self.policy().1.max_total_tokens()
    }

    /// Returns the optional default wall-clock timeout in seconds for child tasks.
    pub(crate) fn default_timeout_secs(&self) -> Option<u64> {
        self.policy().1.default_timeout_secs()
    }

    /// Returns the configured foreground wait budget before handing off to background.
    pub(crate) fn foreground_wait_budget(&self) -> Duration {
        Duration::from_secs(self.policy().1.foreground_wait_budget_secs().max(1))
    }

    /// Returns the session-scoped cancellation token that owns all children
    /// spawned through runtime tools, decoupled from any single tool phase.
    #[must_use]
    pub(crate) fn session_token(&self) -> &CancellationToken {
        &self.inner.session_token
    }

    /// Returns true while any managed direct child is queued or running.
    pub async fn has_active_agents(&self) -> bool {
        let state = self.inner.state.lock().await;
        state
            .agents
            .values()
            .any(|agent| !agent.status.is_terminal())
    }

    /// Returns true while any direct child or nested descendant is non-terminal.
    pub async fn has_active_descendants(&self) -> bool {
        let (has_direct, child_managers) = {
            let state = self.inner.state.lock().await;
            let has_direct = state
                .agents
                .values()
                .any(|agent| !agent.status.is_terminal());
            let child_managers = state
                .agents
                .values()
                .filter_map(|agent| {
                    agent
                        .agent
                        .as_ref()
                        .and_then(|child| child.runtime().subagent_manager().cloned())
                })
                .collect::<Vec<_>>();
            (has_direct, child_managers)
        };
        if has_direct {
            return true;
        }
        for child_mgr in child_managers {
            if Box::pin(child_mgr.has_active_descendants()).await {
                return true;
            }
        }
        false
    }

    /// Counts all non-terminal children and nested descendants owned under this manager.
    pub async fn active_descendant_count(&self) -> usize {
        let (direct, child_managers) = {
            let state = self.inner.state.lock().await;
            let direct = state
                .agents
                .values()
                .filter(|agent| !agent.status.is_terminal())
                .count();
            let child_managers = state
                .agents
                .values()
                .filter_map(|agent| {
                    agent
                        .agent
                        .as_ref()
                        .and_then(|child| child.runtime().subagent_manager().cloned())
                })
                .collect::<Vec<_>>();
            (direct, child_managers)
        };
        let mut total = direct;
        for child_mgr in child_managers {
            total = total.saturating_add(Box::pin(child_mgr.active_descendant_count()).await);
        }
        total
    }

    /// Collects the deduplicated union of `changed_paths` across all direct children
    /// and nested descendants owned under this manager.
    pub(crate) async fn descendant_changed_paths(&self) -> Vec<String> {
        let (mut paths, child_managers) = {
            let state = self.inner.state.lock().await;
            let mut paths = BTreeSet::new();
            let mut child_managers = Vec::new();
            for agent in state.agents.values() {
                paths.extend(agent.changed_paths.iter().cloned());
                if let Some(child_mgr) = agent
                    .agent
                    .as_ref()
                    .and_then(|child| child.runtime().subagent_manager().cloned())
                {
                    child_managers.push(child_mgr);
                }
            }
            (paths, child_managers)
        };
        for child_mgr in child_managers {
            paths.extend(Box::pin(child_mgr.descendant_changed_paths()).await);
        }
        paths.into_iter().collect()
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
            let writable = task.writable() && !is_read_only_role;
            return Ok(task.with_writable(writable));
        };

        let parent_tools = owner.delegatable_tool_names();
        let parent_scope = self.owner_workspace_scope();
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

        let writable = task.writable() && parent_scope.writable() && !is_read_only_role;
        Ok(task.with_writable(writable))
    }

    /// Clamps a restored child task against the current (possibly tightened)
    /// parent session capabilities before cold-waking after a session resume.
    pub(super) fn intersect_with_parent_capabilities(
        &self,
        mut task: SubagentTaskSpec,
    ) -> Result<SubagentTaskSpec, SubagentError> {
        let is_read_only_role = self.inner.factory.is_read_only_role(task.role());
        let Some(owner) = self.upgrade_owner() else {
            let writable = task.writable() && !is_read_only_role;
            return Ok(task.with_writable(writable));
        };
        let parent_tools = owner.delegatable_tool_names();
        let parent_scope = self.owner_workspace_scope();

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

        let writable = task.writable() && parent_scope.writable() && !is_read_only_role;
        Ok(task.with_writable(writable))
    }

    pub(crate) async fn update_policy(
        &self,
        enabled: bool,
        config: SubagentConfig,
    ) -> Result<(), RuntimeError> {
        *self
            .inner
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (enabled, config);
        if enabled {
            self.inner.tree_slot_pool.resize(config.max_threads()).await;
        }
        Ok(())
    }

    /// Returns compact status views for all managed children.
    pub async fn snapshot(&self) -> Vec<SubagentStatusView> {
        let entries = {
            let state = self.inner.state.lock().await;
            state
                .agents
                .values()
                .map(|agent| {
                    let child_mgr = agent
                        .agent
                        .as_ref()
                        .and_then(|child| child.runtime().subagent_manager().cloned());
                    (agent.status_view(), child_mgr)
                })
                .collect::<Vec<_>>()
        };
        populate_active_children(entries).await
    }

    /// Returns the optional configured maximum model-turn budget for explicit
    /// child task inputs and the fallback for omitted budgets (`None` = unbounded).
    pub(crate) fn max_model_turns(&self) -> Option<u32> {
        self.policy().1.max_model_turns()
    }

    /// Returns the notification primitive used to wake a parent continuation
    /// when a child reaches a terminal state.
    pub(crate) fn completion_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.completion_notify)
    }

    /// Peeks unread terminal child notifications without consuming or acknowledging them,
    /// returning both the status views and their exact `(agent_id, run_epoch)` ack keys.
    pub(crate) async fn peek_completion_notifications(
        &self,
    ) -> (Vec<SubagentStatusView>, Vec<(SubagentId, u64)>) {
        let notifications = self.inner.completion_notifications.lock().await;
        let mut views = Vec::with_capacity(notifications.len());
        let mut keys = Vec::with_capacity(notifications.len());
        for (epoch, view) in notifications.iter() {
            views.push(view.clone());
            keys.push((view.agent_id.clone(), *epoch));
        }
        (views, keys)
    }

    /// Transactionally acknowledges terminal child notifications strictly matching
    /// `(agent_id, run_epoch)` under canonical lock order (`completion_notifications` -> `state`).
    pub(crate) async fn acknowledge_completion_notifications(&self, keys: &[(SubagentId, u64)]) {
        if keys.is_empty() {
            return;
        }
        let mut notifications = self.inner.completion_notifications.lock().await;
        notifications.retain(|(epoch, status)| {
            !keys
                .iter()
                .any(|(id, expected_epoch)| status.agent_id == *id && *epoch == *expected_epoch)
        });
        let mut state = self.inner.state.lock().await;
        for (agent_id, expected_epoch) in keys {
            if let Some(agent) = state.agents.get_mut(agent_id)
                && agent.run_epoch == *expected_epoch
                && agent.status.is_terminal()
            {
                agent.completion_notification_acknowledged = true;
            }
        }
    }

    /// Immediately consumes and acknowledges all queued terminal child notifications
    /// (used on `FinalOutput` preemption where the notification is durably written into
    /// the tool result).
    pub(crate) async fn take_completion_notifications(&self) -> Vec<SubagentStatusView> {
        let mut notifications = self.inner.completion_notifications.lock().await;
        let drained = notifications.drain(..).collect::<Vec<_>>();
        if drained.is_empty() {
            return Vec::new();
        }
        let mut state = self.inner.state.lock().await;
        let mut statuses = Vec::with_capacity(drained.len());
        for (expected_epoch, status) in drained {
            if let Some(agent) = state.agents.get_mut(&status.agent_id)
                && agent.run_epoch == expected_epoch
                && agent.status.is_terminal()
            {
                agent.completion_notification_acknowledged = true;
            }
            statuses.push(status);
        }
        statuses
    }

    pub(crate) async fn has_completion_notifications(&self) -> bool {
        !self.inner.completion_notifications.lock().await.is_empty()
    }

    async fn acknowledge_waited_agent_ids(&self, agent_ids: &[SubagentId]) {
        if agent_ids.is_empty() {
            return;
        }
        let mut notifications = self.inner.completion_notifications.lock().await;
        notifications.retain(|(_, status)| !agent_ids.contains(&status.agent_id));

        let mut state = self.inner.state.lock().await;
        for agent_id in agent_ids {
            if let Some(agent) = state.agents.get_mut(agent_id)
                && agent.status.is_terminal()
            {
                agent.completion_notification_acknowledged = true;
            }
        }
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

    pub(super) async fn status_for(&self, agent_ids: &[SubagentId]) -> Vec<SubagentStatusView> {
        let entries = {
            let state = self.inner.state.lock().await;
            selected_status_entries(&state, agent_ids)
        };
        populate_active_children(entries).await
    }

    pub(super) async fn status_for_default(&self) -> Vec<SubagentStatusView> {
        let entries = {
            let state = self.inner.state.lock().await;
            let ids = default_wait_target_ids(&state);
            selected_status_entries(&state, &ids)
        };
        populate_active_children(entries).await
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
        self.acknowledge_waited_agent_ids(&agent_ids).await;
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

async fn populate_active_children(
    entries: Vec<(SubagentStatusView, Option<SubagentManager>)>,
) -> Vec<SubagentStatusView> {
    let mut views = Vec::with_capacity(entries.len());
    for (mut view, child_mgr) in entries {
        if let Some(mgr) = child_mgr {
            view.active_children = mgr.active_descendant_count().await;
        }
        views.push(view);
    }
    views
}
