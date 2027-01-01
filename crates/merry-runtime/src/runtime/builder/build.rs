use super::RuntimeBuilder;
use crate::{
    LivePermissionGovernance, Runtime, RuntimeError,
    plan::tools::coordinator_plan_registered_tools,
    runtime::state::{
        MemoryState, ModelContextState, PermissionGovernanceState, ProcessExecutionLanes,
        RuntimeInner, SessionPersistenceState, SubagentState, ToolDispatchState,
    },
    session::{JournalCursor, SessionState, TrackedStoreKey},
    subagent::{ChildWorkspaceScope, SUBAGENT_WORKSPACE_SCOPE_CONTEXT_ID},
    todo::todo_registered_tool,
    tool::{ToolRegistry, ToolRegistryError},
    trajectory::RuntimeObservability,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize},
    },
};
use tokio::sync::{Mutex, RwLock, watch};

impl RuntimeBuilder {
    /// Builds the runtime.
    ///
    /// Duplicate tool names are rejected before the runtime is constructed.
    pub fn build(self) -> Result<Runtime, RuntimeError> {
        let mut reservation = None;
        self.build_with_reservation(&mut reservation)
    }

    /// Builds the runtime, transferring an already-acquired exclusive
    /// [`crate::SessionReservation`] into the constructed runtime only after
    /// all configuration and session validation succeeds.
    pub fn build_with_reservation(
        self,
        reservation: &mut Option<crate::SessionReservation>,
    ) -> Result<Runtime, RuntimeError> {
        self.validate_store_retention_compatibility(self.session_store.as_ref())?;
        let mut registered_tools = self.registered_tools;
        if self.coordinator_plan_tools {
            registered_tools
                .extend(coordinator_plan_registered_tools().map_err(RuntimeError::from)?);
            registered_tools.push(todo_registered_tool().map_err(RuntimeError::from)?);
        }
        let tool_registry =
            ToolRegistry::from_registered(registered_tools).map_err(|error| match error {
                ToolRegistryError::DuplicateName { name } => {
                    RuntimeError::DuplicateToolRegistration { name }
                }
                ToolRegistryError::ReservedName { name } => RuntimeError::ReservedToolName { name },
                ToolRegistryError::InvalidToolInputSchema { name, message } => {
                    RuntimeError::InvalidToolInputSchema { name, message }
                }
            })?;
        if !self.allow_bridge_tools
            && let Some(name) = tool_registry.first_bridge_tool_name()
        {
            return Err(RuntimeError::BridgeToolsNotAllowed { name: name.clone() });
        }

        let effective_subagent_scope = self.subagent_parent_scope.clone().or_else(|| {
            self.subagent_manager
                .as_ref()
                .map(|_| ChildWorkspaceScope::workspace_root())
        });

        let external_tool_catalog = tool_registry.external_tool_catalog()?;
        let mut session = match self.loaded_session {
            Some(mut session) => {
                session.set_external_tool_catalog(external_tool_catalog);
                session
            }
            None => {
                let mut session = SessionState::with_external_tool_catalog(
                    self.session_id.clone(),
                    external_tool_catalog,
                );
                if let Some(checkpoint) = self.compacted_checkpoint {
                    session.set_compacted_checkpoint(checkpoint);
                }
                session
            }
        };
        if let Some(store) = self.session_store.as_ref() {
            let target_key = TrackedStoreKey::from_arc(store);
            if !session
                .tracked_store()
                .is_some_and(|tracked| tracked.matches_key(&target_key))
            {
                session.replace_journal_cursor(JournalCursor::untracked());
            }
            session.set_tracked_store(target_key);
        }
        if session.session_id() != &self.session_id {
            return Err(RuntimeError::SessionStore {
                source: crate::SessionStoreError::SessionIdMismatch {
                    path: None,
                    requested: self.session_id.clone(),
                    actual: session.session_id().clone(),
                },
            });
        }
        // Scope is runtime/session-specific dynamic context; keep it out of
        // the stable provider prefix and out of the user task text.
        if let Some(scope) = effective_subagent_scope.as_ref() {
            let scope_text = scope.prompt_declaration();
            session.reconcile_construction_context_seed(
                SUBAGENT_WORKSPACE_SCOPE_CONTEXT_ID,
                &scope_text,
            )?;
        }
        for id in self.retired_context_summaries {
            session.remove_construction_context_seed(&id);
        }
        for (id, text) in self.initial_context_summaries {
            session.reconcile_construction_context_seed(&id, &text)?;
        }
        let trajectory =
            RuntimeObservability::new(self.session_id.clone(), tool_registry.tool_specs());
        trajectory.seed_prompt_profile(
            &self.prompt_profile,
            self.progress_commentary,
            self.skill_catalog.as_ref(),
            self.global_instructions.as_ref(),
            self.project_rules.as_ref(),
        );
        if let Some(global_instructions) = self.global_instructions {
            session.set_global_instructions(global_instructions);
        }
        if let Some(project_rules) = self.project_rules {
            session.set_project_rules(project_rules);
        }
        if let Some(skill_catalog) = self.skill_catalog {
            session.set_skill_catalog(skill_catalog);
        }
        if let Some(task_anchor) = self.task_anchor {
            session.set_task_anchor(task_anchor);
        }

        trajectory.seed_from_session(&session);

        let memory_context = match &self.durable_memory {
            Some(memory) => match memory.render_context() {
                Ok(text) => Some(Arc::<str>::from(text)),
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "durable memory context was not injected"
                    );
                    None
                }
            },
            None => None,
        };
        let persisted_subagents = session.persisted_subagents().to_vec();
        let session = Arc::new(Mutex::new(session));
        let write_lock = Arc::new(Mutex::new(()));
        let subagent_event_sink = crate::subagent::SubagentEventSink::new(
            Arc::clone(&session),
            self.session_store.clone(),
            Arc::clone(&write_lock),
            Arc::clone(&trajectory),
            self.event_buffer_size.get().max(64),
        );
        let governance = match self.live_permission_governance {
            Some(inherited) => {
                if self.permission_review_mode_explicit {
                    inherited.with_narrowed_review_mode(self.permission_review_mode)
                } else {
                    inherited
                }
            }
            None => LivePermissionGovernance::new(
                self.permission_review_mode,
                self.permission_admission_source,
                self.permission_review_rules,
                self.permission_review_guidance.unwrap_or_default(),
                self.workspace_review_notes.unwrap_or_default(),
            ),
        };
        let subagent_workspace_root = self
            .subagent_workspace_root
            .or_else(|| self.workspace_root.clone())
            .or_else(|| self.permission_review_workspace_root.clone());

        let effective_delegation_depth = self
            .subagent_manager
            .as_ref()
            .map_or(self.delegation_depth, |mgr| {
                self.delegation_depth.max(mgr.depth())
            });
        let tree_settle_tx = self
            .subagent_manager
            .as_ref()
            .map(|mgr| Arc::clone(mgr.tree_settle_tx()))
            .unwrap_or_else(|| Arc::new(watch::channel(0).0));

        let media_blobs = self
            .media_blob_store
            .unwrap_or_else(|| crate::media::default_media_blob_store(self.session_store.as_ref()));
        let media_processor = self
            .media_processor
            .unwrap_or_else(|| Arc::new(crate::DefaultMediaProcessor));
        let provider_file_cache = self.provider_file_cache.unwrap_or_else(|| {
            Arc::new(crate::DefaultProviderFileCache::new(
                self.session_id.clone(),
                Arc::clone(&media_blobs),
            ))
        });

        let inner = Arc::new(RuntimeInner {
            session_id: self.session_id.clone(),
            root_session_id: self
                .root_session_id
                .unwrap_or_else(|| self.session_id.clone()),
            delegation_depth: AtomicU8::new(effective_delegation_depth),
            session,
            active_step: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            active_step_released: Arc::new(tokio::sync::Notify::new()),
            closed: AtomicBool::new(false),
            event_buffer_size: self.event_buffer_size,
            capabilities: self.capabilities,
            workspace_root: self.workspace_root,
            workspace_writable: AtomicBool::new(self.workspace_writable),
            session_handoff_supported: self.session_handoff_supported,
            trajectory,
            persistence: SessionPersistenceState {
                store: self.session_store,
                write_lock,
                reservation: std::sync::Mutex::new(None),
                history_retention: self.history_retention,
                history_retention_explicit: self.history_retention_explicit,
                #[cfg(test)]
                compaction_stage_pause: self.compaction_stage_pause,
            },
            media: super::super::state::MediaState {
                blob_store: media_blobs,
                processor: media_processor,
                file_cache: provider_file_cache,
            },
            models: ModelContextState {
                prompt_cache_key: self
                    .prompt_cache_key
                    .unwrap_or_else(|| self.session_id.clone()),
                configs: self.model_configs,
                role_overrides: std::sync::RwLock::new(BTreeMap::new()),
                live_generation_config: std::sync::RwLock::new(
                    merry_llm::GenerationConfig::default(),
                ),
                settings_epoch: AtomicU64::new(0),
                automatic_compaction: RwLock::new(self.automatic_compaction),
                context_window_tokens: RwLock::new(self.context_window_tokens),
                prompt_profile: self.prompt_profile,
                progress_commentary: self.progress_commentary,
            },
            memory: MemoryState {
                durable: self.durable_memory,
                maintenance_enabled: self.memory_maintenance,
                frozen_context: memory_context,
                close_token: tokio_util::sync::CancellationToken::new(),
                maintenance_tasks: std::sync::Mutex::new(Vec::new()),
            },
            tools: ToolDispatchState {
                registry: tool_registry,
                admission: self.tool_admission,
                max_parallel_calls: AtomicUsize::new(self.max_parallel_tool_calls.get()),
                batch_active: AtomicBool::new(false),
                allow_low_risk_workspace_patches: self.allow_low_risk_apply_patches,
                allow_permissioned_network_tools: self.allow_permissioned_network_tools,
                hook_handler: self.hook_handler,
                bridge_hook_subscriptions: self.bridge_hook_subscriptions,
            },
            process_lanes: RwLock::new(ProcessExecutionLanes {
                low_risk_runner: self.low_risk_process_runner,
                read_only_shell_runner: self.read_only_shell_process_runner,
                accepted_local_workspace_runner: self.accepted_local_workspace_process_runner,
                permissioned_runner_factory: self.permissioned_process_runner_factory,
            }),
            background_control: self.background_process_control,
            background_cursors: crate::process_background_tool::ModelBackgroundCursorTable::default(
            ),
            permissions: PermissionGovernanceState {
                trust_level: self.runtime_trust_level,
                governance,
                review_workspace_root: self.permission_review_workspace_root,
                actor: self.permission_actor,
                recorded_decisions: RwLock::new(VecDeque::new()),
                session_permissions: self.session_permissions.unwrap_or_default(),
            },
            subagents: SubagentState {
                manager: self.subagent_manager,
                activity_hub: self.activity_hub,
                event_sink: subagent_event_sink,
            },
            tree_settle_tx,
            slot_controller: std::sync::Mutex::new(None),
            pending_handoff: std::sync::Mutex::new(
                super::super::state::PendingHandoffLatch::default(),
            ),
            wait_tracker: Arc::new(crate::runtime::ExternalWaitTracker::new()),
        });

        if let Some(manager) = inner.subagents.manager.as_ref() {
            let parent_scope =
                effective_subagent_scope.unwrap_or_else(ChildWorkspaceScope::workspace_root);
            manager.attach_owner_runtime(
                Arc::downgrade(&inner),
                subagent_workspace_root,
                parent_scope,
            );
            if !persisted_subagents.is_empty() {
                manager.hydrate_persisted(persisted_subagents)?;
            }
        }

        // Transfer or acquire reservation only after all fallible validation/hydration succeeds.
        let owned = match reservation.take() {
            Some(existing) => Some(existing),
            None if self.session_lock => match inner.persistence.store.as_ref() {
                Some(store) => Some(
                    store
                        .try_reserve_session_sync(&inner.session_id)
                        .ok_or_else(|| RuntimeError::SessionStore {
                            source: crate::SessionStoreError::AsyncLockRequired {
                                session_id: inner.session_id.clone(),
                            },
                        })??,
                ),
                None => None,
            },
            None => None,
        };
        if let Some(owned) = owned {
            *inner
                .persistence
                .reservation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(owned);
        }

        Ok(Runtime { inner })
    }
}
