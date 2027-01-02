use super::config::{CompactionConfig, HistoryRetention};
use crate::{
    AcceptedLocalWorkspaceProcessAdmission, ProcessRunner, RuntimeCapabilities, RuntimeModelRole,
    SessionStore,
    model_config::{ModelProviderConfig, RuntimeModelConfigs},
    permission::{
        LivePermissionGovernance, MAX_RECORDED_PERMISSION_DECISIONS, PermissionActor,
        PermissionAdmissionDecision, PermissionRequest, RecordedPermissionDecision,
        RuntimeTrustLevel,
    },
    process::{
        BackgroundProcessControl, PermissionedProcessRunnerFactory, ProcessSessionPermissions,
    },
    session::SessionState,
    subagent::{SubagentActivityHub, SubagentEventSink, SubagentManager},
    tool::ToolRegistry,
    trajectory::RuntimeObservability,
};
use merry_core::SessionId;
use std::{
    collections::{BTreeMap, VecDeque},
    num::{NonZeroU64, NonZeroUsize},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::sync::{Mutex, RwLock, watch};

/// Session durability, locking, and history retention settings owned by the runtime.
pub(super) struct SessionPersistenceState {
    pub(super) store: Option<Arc<dyn SessionStore>>,
    pub(super) write_lock: Arc<Mutex<()>>,
    pub(super) reservation: std::sync::Mutex<Option<crate::SessionReservation>>,
    pub(super) history_retention: HistoryRetention,
    pub(super) history_retention_explicit: bool,
    #[cfg(test)]
    pub(super) compaction_stage_pause: Option<crate::session_store::SessionStoreStagePause>,
}

/// Model provider routing, prompt composition, and context-compaction controls.
pub(super) struct ModelContextState {
    pub(super) prompt_cache_key: SessionId,
    pub(super) configs: RuntimeModelConfigs,
    pub(super) role_overrides:
        std::sync::RwLock<BTreeMap<RuntimeModelRole, Option<ModelProviderConfig>>>,
    pub(super) live_generation_config: std::sync::RwLock<merry_llm::GenerationConfig>,
    pub(super) settings_epoch: AtomicU64,
    pub(super) automatic_compaction: RwLock<CompactionConfig>,
    pub(super) context_window_tokens: RwLock<Option<NonZeroU64>>,
    pub(super) prompt_profile: crate::PromptProfile,
    pub(super) progress_commentary: bool,
}

impl ModelContextState {
    pub(super) fn live_generation_config_snapshot(&self) -> merry_llm::GenerationConfig {
        self.live_generation_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn set_live_generation_config(&self, config: merry_llm::GenerationConfig) -> bool {
        let mut guard = self
            .live_generation_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *guard == config {
            return false;
        }
        *guard = config;
        true
    }

    pub(super) fn bump_settings_epoch(&self) -> u64 {
        self.settings_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(super) fn settings_epoch(&self) -> u64 {
        self.settings_epoch.load(Ordering::Acquire)
    }

    pub(super) fn config_sync(&self, role: RuntimeModelRole) -> Option<ModelProviderConfig> {
        let overrides = self
            .role_overrides
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(override_entry) = overrides.get(&role) {
            return override_entry.clone();
        }
        self.configs.get(role)
    }

    pub(super) async fn config(&self, role: RuntimeModelRole) -> Option<ModelProviderConfig> {
        self.config_sync(role)
    }

    pub(super) async fn config_with_primary_fallback(
        &self,
        role: RuntimeModelRole,
    ) -> Option<ModelProviderConfig> {
        if role != RuntimeModelRole::Primary
            && let Some(config) = self.config(role).await
        {
            return Some(config);
        }
        self.config(RuntimeModelRole::Primary).await
    }

    pub(super) fn has_primary(&self) -> bool {
        self.configs.contains_role(RuntimeModelRole::Primary)
    }
}

/// Durable memory and background maintenance state.
pub(super) struct MemoryState {
    pub(super) durable: Option<Arc<crate::DurableMemory>>,
    pub(super) maintenance_enabled: bool,
    pub(super) frozen_context: Option<Arc<str>>,
    pub(super) close_token: tokio_util::sync::CancellationToken,
    pub(super) maintenance_tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// Registered tool surface, admission, concurrency, and hook routing state.
pub(super) struct ToolDispatchState {
    pub(super) registry: ToolRegistry,
    pub(super) admission: Option<crate::ToolAdmission>,
    pub(super) max_parallel_calls: AtomicUsize,
    pub(super) batch_active: AtomicBool,
    pub(super) allow_low_risk_workspace_patches: bool,
    pub(super) allow_permissioned_network_tools: bool,
    pub(super) hook_handler: Option<Arc<dyn crate::RuntimeHookHandler>>,
    pub(super) bridge_hook_subscriptions: crate::HookSubscriptions,
}

impl ToolDispatchState {
    pub(super) fn visible_specs(&self) -> Vec<merry_core::ToolSpec> {
        self.registry.tool_specs()
    }

    pub(super) fn begin_batch(&self) -> ToolBatchScope<'_> {
        debug_assert!(!self.batch_active.swap(true, Ordering::AcqRel));
        ToolBatchScope { tools: self }
    }

    pub(super) fn is_batch_active(&self) -> bool {
        self.batch_active.load(Ordering::Acquire)
    }

    pub(super) fn max_parallel_calls(&self) -> usize {
        self.max_parallel_calls.load(Ordering::Acquire).max(1)
    }
}

/// Injected host-process execution lanes.
#[derive(Clone, Default)]
pub(super) struct ProcessExecutionLanes {
    pub(super) low_risk_runner: Option<Arc<dyn ProcessRunner>>,
    pub(super) read_only_shell_runner: Option<Arc<dyn ProcessRunner>>,
    pub(super) accepted_local_workspace_runner: Option<AcceptedLocalWorkspaceProcessRunner>,
    pub(super) permissioned_runner_factory: Option<Arc<dyn PermissionedProcessRunnerFactory>>,
}

/// Permission trust level, live governance, and decision history.
pub(super) struct PermissionGovernanceState {
    pub(super) trust_level: RuntimeTrustLevel,
    pub(super) governance: LivePermissionGovernance,
    pub(super) review_workspace_root: Option<PathBuf>,
    pub(super) actor: PermissionActor,
    pub(super) recorded_decisions: RwLock<VecDeque<RecordedPermissionDecision>>,
    pub(super) session_permissions: ProcessSessionPermissions,
}

impl PermissionGovernanceState {
    pub(super) async fn recorded_decisions_snapshot(&self) -> Vec<RecordedPermissionDecision> {
        self.recorded_decisions
            .read()
            .await
            .iter()
            .cloned()
            .collect()
    }

    pub(super) fn review_guidance_snapshot(&self) -> Vec<crate::ReviewGuidanceEntry> {
        self.governance.review_guidance().snapshot()
    }

    pub(super) fn workspace_review_notes_snapshot(&self) -> Vec<String> {
        self.governance.workspace_review_notes().snapshot()
    }

    pub(super) async fn record_decision(
        &self,
        request: &PermissionRequest,
        decision: &PermissionAdmissionDecision,
    ) {
        if matches!(
            request.action(),
            crate::PermissionedAction::SessionHandoff { .. }
        ) && decision.is_approved()
        {
            return;
        }
        let already_in_workspace_notes = decision.is_approved()
            && decision
                .user_note()
                .is_some_and(|note| self.governance.workspace_review_notes().contains(note));
        if !already_in_workspace_notes {
            self.governance
                .review_guidance()
                .record_decision(request, decision);
        }
        let mut decisions = self.recorded_decisions.write().await;
        if decisions.len() >= MAX_RECORDED_PERMISSION_DECISIONS {
            decisions.pop_front();
        }
        decisions.push_back(RecordedPermissionDecision::from_request_and_decision(
            request, decision,
        ));
    }
}

#[derive(Debug, Default)]
pub(crate) struct PendingHandoffLatch {
    stop_turn: bool,
    launch: Option<crate::PendingSessionHandoff>,
}

impl RuntimeInner {
    pub(super) async fn has_plan_turn_pause(&self) -> bool {
        if self.has_pending_session_handoff_stop() {
            return true;
        }
        self.session
            .lock()
            .await
            .plan_state()
            .awaiting_approval_plan_id()
            .is_some()
    }

    pub(crate) fn stage_pending_session_handoff(&self, launch: crate::PendingSessionHandoff) {
        let mut latch = self
            .pending_handoff
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        latch.stop_turn = true;
        latch.launch = Some(launch);
    }

    pub(crate) fn has_pending_session_handoff_stop(&self) -> bool {
        self.pending_handoff
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stop_turn
    }

    pub(crate) fn take_pending_session_handoff_stop(&self) -> bool {
        let mut latch = self
            .pending_handoff
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut latch.stop_turn)
    }

    pub(crate) fn take_pending_session_handoff(&self) -> Option<crate::PendingSessionHandoff> {
        self.pending_handoff
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .launch
            .take()
    }

    pub(crate) fn clear_pending_session_handoff(&self) {
        let mut latch = self
            .pending_handoff
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        latch.stop_turn = false;
        latch.launch = None;
    }
}

/// Managed subagent orchestration handles and event/activity projections.
pub(super) struct SubagentState {
    pub(super) manager: Option<SubagentManager>,
    pub(super) activity_hub: Arc<SubagentActivityHub>,
    pub(super) event_sink: SubagentEventSink,
}

/// Pluggable multimodal media storage, adaptation, and remote file cache state.
pub(crate) struct MediaState {
    pub(crate) blob_store: Arc<dyn crate::MediaBlobStore>,
    pub(crate) processor: Arc<dyn crate::MediaProcessor>,
    pub(crate) file_cache: Arc<dyn crate::ProviderFileCache>,
}

pub(crate) struct RuntimeInner {
    pub(crate) session_id: SessionId,
    pub(crate) root_session_id: SessionId,
    pub(crate) delegation_depth: AtomicU8,
    pub(crate) session: Arc<Mutex<SessionState>>,
    pub(super) active_step: Arc<AtomicBool>,
    #[cfg(test)]
    pub(super) active_step_released: Arc<tokio::sync::Notify>,
    pub(crate) closed: AtomicBool,
    pub(super) event_buffer_size: NonZeroUsize,
    pub(super) capabilities: RuntimeCapabilities,
    pub(super) workspace_root: Option<PathBuf>,
    pub(super) workspace_writable: AtomicBool,
    pub(crate) session_handoff_supported: bool,
    pub(super) trajectory: Arc<RuntimeObservability>,
    pub(super) persistence: SessionPersistenceState,
    pub(crate) media: MediaState,
    pub(super) models: ModelContextState,
    pub(super) memory: MemoryState,
    pub(super) tools: ToolDispatchState,
    pub(super) process_lanes: RwLock<ProcessExecutionLanes>,
    pub(crate) background_control: Option<Arc<dyn BackgroundProcessControl>>,
    pub(crate) background_cursors: crate::process_background_tool::ModelBackgroundCursorTable,
    pub(super) permissions: PermissionGovernanceState,
    pub(super) subagents: SubagentState,
    pub(super) tree_settle_tx: Arc<watch::Sender<u64>>,
    pub(super) slot_controller: std::sync::Mutex<Option<Arc<crate::subagent::ChildSlotController>>>,
    pub(crate) pending_handoff: std::sync::Mutex<PendingHandoffLatch>,
    pub(crate) wait_tracker: Arc<super::wait_tracker::ExternalWaitTracker>,
}

impl RuntimeInner {
    pub(crate) fn permission_actor(&self) -> PermissionActor {
        self.permissions.actor.clone()
    }

    pub(crate) fn delegation_depth(&self) -> u8 {
        self.delegation_depth.load(Ordering::Acquire)
    }

    pub(crate) fn set_delegation_depth_if_zero(&self, depth: u8) {
        let _ =
            self.delegation_depth
                .compare_exchange(0, depth, Ordering::AcqRel, Ordering::Acquire);
    }

    pub(crate) fn slot_controller(&self) -> Option<Arc<crate::subagent::ChildSlotController>> {
        self.slot_controller
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_slot_controller(
        &self,
        controller: Option<Arc<crate::subagent::ChildSlotController>>,
    ) {
        *self
            .slot_controller
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = controller;
    }

    pub(crate) fn workspace_root(&self) -> Option<&std::path::Path> {
        self.workspace_root.as_deref()
    }

    pub(crate) fn workspace_writable(&self) -> bool {
        self.workspace_writable.load(Ordering::Acquire)
    }

    pub(crate) async fn ensure_merry_git_excludes(&self) {
        if !self.workspace_writable() {
            return;
        }
        let Some(root) = self.workspace_root.clone() else {
            return;
        };
        crate::workspace_exclude::ensure_workspace_merry_git_excludes_async(root, true).await;
    }

    pub(super) async fn model_config(&self, role: RuntimeModelRole) -> Option<ModelProviderConfig> {
        self.models.config(role).await
    }

    pub(crate) async fn model_config_with_primary_fallback(
        &self,
        role: RuntimeModelRole,
    ) -> Option<ModelProviderConfig> {
        self.models.config_with_primary_fallback(role).await
    }

    pub(crate) async fn context_window_override_tokens(&self) -> Option<u64> {
        self.models
            .context_window_tokens
            .read()
            .await
            .map(NonZeroU64::get)
    }

    pub(super) fn visible_tool_specs(&self) -> Vec<merry_core::ToolSpec> {
        self.tools.visible_specs()
    }

    pub(crate) fn delegatable_tool_names(&self) -> Vec<merry_core::ToolName> {
        let mut names = self.tools.registry.delegatable_tool_names();
        if let Some(admission) = self.tools.admission.as_ref() {
            names.retain(|name| admission.allows(name));
        }
        names
    }

    pub(crate) fn subagent_activity_hub(&self) -> Arc<SubagentActivityHub> {
        Arc::clone(&self.subagents.activity_hub)
    }

    pub(crate) fn subagent_event_sink(&self) -> SubagentEventSink {
        self.subagents.event_sink.clone()
    }

    pub(crate) fn child_session_store(&self) -> Option<Arc<dyn SessionStore>> {
        self.persistence
            .store
            .as_ref()
            .and_then(|store| store.subagents_store(&self.session_id))
    }

    pub(crate) async fn export_live_agent_env(
        &self,
        depth: u8,
        workspace_root: Option<PathBuf>,
        effective_working_dir: PathBuf,
        workspace_scope: crate::ChildWorkspaceScope,
    ) -> Option<crate::LiveAgentEnv> {
        let workspace_root = workspace_root
            .or_else(|| self.workspace_root.clone())
            .or_else(|| self.permissions.review_workspace_root.clone())
            .unwrap_or_else(|| PathBuf::from("."));

        const MAX_SNAPSHOT_ATTEMPTS: usize = 3;
        for attempt in 0..MAX_SNAPSHOT_ATTEMPTS {
            let start_epoch = self.models.settings_epoch();
            let primary = self.models.config_sync(RuntimeModelRole::Primary)?;
            let primary_context_window = *self.models.context_window_tokens.read().await;
            let automatic_compaction = Some(self.models.automatic_compaction.read().await.clone());
            let primary_generation_config = self.models.live_generation_config_snapshot();
            let compaction_role = self
                .models
                .config_sync(RuntimeModelRole::ContextCompaction)
                .map(|cfg| {
                    let mut snap = crate::RoleProviderSnapshot::from_model_config(cfg);
                    snap.retry_policy = snap.retry_policy.without_quota_wait();
                    snap
                });
            let approval_review_role = self
                .models
                .config_sync(RuntimeModelRole::ApprovalReview)
                .map(|cfg| {
                    let mut snap = crate::RoleProviderSnapshot::from_model_config(cfg);
                    snap.retry_policy = snap.retry_policy.without_quota_wait();
                    snap
                });
            // Never export RuntimeModelRole::SummaryMemory to descendants.
            if self.models.settings_epoch() != start_epoch && attempt + 1 < MAX_SNAPSHOT_ATTEMPTS {
                continue;
            }
            let tree_slot_pool = self
                .subagents
                .manager
                .as_ref()
                .map(|mgr| Arc::clone(mgr.tree_slot_pool()))
                .unwrap_or_else(|| {
                    Arc::new(crate::TreeSlotPool::new(
                        crate::SubagentConfig::default().max_threads(),
                    ))
                });
            let tree_settle_tx = self
                .subagents
                .manager
                .as_ref()
                .map(|mgr| Arc::clone(mgr.tree_settle_tx()))
                .unwrap_or_else(|| Arc::clone(&self.tree_settle_tx));
            return Some(crate::LiveAgentEnv {
                owner_session_id: self.session_id.clone(),
                root_session_id: self.root_session_id.clone(),
                depth,
                workspace_root,
                effective_working_dir,
                primary_provider: primary.provider(),
                primary_model: primary.model().clone(),
                primary_context_window,
                primary_catalog_context_window: primary.catalog_context_window(),
                primary_retry_policy: primary.retry_policy().without_quota_wait(),
                primary_generation_config,
                compaction_role,
                approval_review_role,
                automatic_compaction,
                history_retention: self.persistence.history_retention,
                history_retention_explicit: self.persistence.history_retention_explicit,
                permission_governance: self.permissions.governance.derive_for_child(),
                workspace_scope,
                delegatable_tools: self.delegatable_tool_names(),
                native_hooks: self.tools.hook_handler.clone(),
                child_session_store: self.child_session_store(),
                tree_slot_pool,
                tree_settle_tx,
                settings_epoch: start_epoch,
            });
        }
        None
    }

    pub(super) fn resolve_final_output_contract(
        &self,
        contract: &crate::FinalOutputContract,
    ) -> Result<crate::final_output::ResolvedFinalOutputContract, crate::RuntimeError> {
        let has_regular_tools = !self.visible_tool_specs().is_empty();
        let mode = match contract.mode() {
            crate::StructuredOutputMode::Tool => {
                crate::final_output::ResolvedStructuredOutputMode::Tool
            }
            crate::StructuredOutputMode::Auto => {
                let supports_native = self
                    .models
                    .config_sync(RuntimeModelRole::Primary)
                    .is_some_and(|cfg| cfg.provider().capabilities().supports_structured_output());
                if !has_regular_tools && supports_native {
                    crate::final_output::ResolvedStructuredOutputMode::NativeSchema
                } else {
                    crate::final_output::ResolvedStructuredOutputMode::Tool
                }
            }
            mode @ (crate::StructuredOutputMode::NativeSchema
            | crate::StructuredOutputMode::JsonObject) => {
                if has_regular_tools {
                    return Err(crate::RuntimeError::AgentLoopConfig {
                        source: crate::AgentLoopConfigError::NativeStructuredOutputWithTools {
                            mode,
                        },
                    });
                }
                match mode {
                    crate::StructuredOutputMode::NativeSchema => {
                        crate::final_output::ResolvedStructuredOutputMode::NativeSchema
                    }
                    crate::StructuredOutputMode::JsonObject => {
                        crate::final_output::ResolvedStructuredOutputMode::JsonObject
                    }
                    _ => unreachable!("matched only NativeSchema or JsonObject"),
                }
            }
        };
        Ok(crate::final_output::ResolvedFinalOutputContract::new(
            contract.clone(),
            mode,
        ))
    }
}

pub(super) struct ToolBatchScope<'a> {
    tools: &'a ToolDispatchState,
}

impl Drop for ToolBatchScope<'_> {
    fn drop(&mut self) {
        debug_assert!(self.tools.batch_active.swap(false, Ordering::AcqRel));
    }
}

#[derive(Clone)]
pub(super) struct AcceptedLocalWorkspaceProcessRunner {
    pub(super) admission: AcceptedLocalWorkspaceProcessAdmission,
    pub(super) runner: Arc<dyn ProcessRunner>,
}
