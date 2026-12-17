#[path = "runtime_config.rs"]
mod configured;
#[path = "runtime_helpers.rs"]
mod helpers;

use crate::cli_error::{CliError, unexpected, usage_error};
use crate::coding::{
    AutoFallback, CodingRuntimeError, ConfiguredWorkspaceRequest, PermissionMode,
    PreparedWorkspaceInputs, SandboxMode, coding_agent_process_admission,
    prepare_configured_workspace_inputs,
};
use crate::config::{EnvProviderConfig, MerryConfig};
use crate::provider_config::{RuntimePrimaryProviderConfig, RuntimeProviderBundle, SiwcStorePool};
use crate::runtime_selection::{
    ResolvedConfigProviderSelection, automatic_compaction_with_preferences,
    max_parallel_tool_calls_with_preferences, resolve_config_provider_selection_async,
    subagents_with_preferences,
};
use crate::tui::config::{TuiFlagOverrides, TuiProviderConfig};
use crate::tui::preferences::{TuiPermissionPreferences, TuiPreferences};
use crate::tui::session_list::{TuiSessionMetadata, TuiSessionStore, now_unix_ms};
use crate::tui::session_picker::SessionPickerSelection;
use crate::tui::state::SessionModel;
use crate::workspace_permissions::{WorkspacePermissions, WorkspacePermissionsStore};
pub(crate) use configured::start_tui_runtime_session_with_config;
#[cfg(test)]
pub(crate) use helpers::configured_primary_provider_with_preferences;
pub(crate) use helpers::tier_kind_for_param;
use helpers::{
    MemoryRootMode, PreparedSessionStart, open_tui_runtime_session, permission_review_view,
};
use merry::coding::{
    AgentControl, AgentEventStream, AgentInput, CodingSession, CodingSessionHandle,
    CodingSessionResumeFailure, InputDelivery, RuntimeAgentError,
};
use merry::events::{SessionId, SessionTranscriptItem, SkillMetadata};
use merry::mcp::McpServerDiagnostic;
use merry::observability::SubagentActivityReceiver;
use merry::permissions::{ChannelPermissionAdmissionSource, PermissionReviewRequest};
use merry::process::LiveProcessBackend;
use std::{collections::VecDeque, path::PathBuf, sync::Arc};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ActiveSandboxSnapshot {
    sandbox_mode: SandboxMode,
    network: Option<merry::permissions::CapabilityPolicy>,
    ssh_agent: Option<merry::permissions::CapabilityPolicy>,
    gpg_agent: Option<merry::permissions::CapabilityPolicy>,
    dbus: Option<merry::permissions::CapabilityPolicy>,
}

impl ActiveSandboxSnapshot {
    pub(super) const fn from_effective(
        sandbox_mode: SandboxMode,
        permissions: &TuiPermissionPreferences,
    ) -> Self {
        Self {
            sandbox_mode,
            network: permissions.network,
            ssh_agent: permissions.ssh_agent,
            gpg_agent: permissions.gpg_agent,
            dbus: permissions.dbus,
        }
    }
}

enum TuiProviderSource {
    CliConfig(Box<MerryConfig>),
    Configured {
        config: Arc<TuiProviderConfig>,
        primary: Arc<dyn merry::providers::ModelProvider>,
        catalog: Option<Arc<dyn merry::providers::ModelCatalogProvider>>,
    },
}

enum LocalProcessController {
    CliConfig {
        live_process_backend: Arc<LiveProcessBackend>,
        active_sandbox: ActiveSandboxSnapshot,
        sandbox_config_dirty: bool,
    },
    Direct {
        live_process_backend: Arc<LiveProcessBackend>,
        base_options: Box<merry::process::ProcessBackendOptions>,
        active_sandbox: ActiveSandboxSnapshot,
    },
}

pub(crate) struct TuiRuntimeSession {
    pub(crate) workspace_root: PathBuf,
    workspace_writable: bool,
    state_dir: PathBuf,
    denied_secret_paths: Vec<PathBuf>,
    skip_workspace_trust: bool,
    pub(crate) model_label: String,
    pub(crate) reasoning_effort_label: Option<String>,
    /// Effective context window the runtime resolved for the current model.
    context_window_tokens: Option<u64>,
    pub(crate) metadata: TuiSessionMetadata,
    metadata_written: bool,
    pub(crate) resumed: bool,
    pub(crate) startup_warnings: Vec<McpServerDiagnostic>,
    session: CodingSession,
    session_store: TuiSessionStore,
    pub(crate) stream: AgentEventStream,
    pub(crate) subagent_activity: SubagentActivityReceiver,
    pub(crate) input: AgentInput,
    pub(crate) control: AgentControl,
    pub(crate) skills: Vec<SkillMetadata>,
    flag_overrides: TuiFlagOverrides,
    configured_sandbox_mode: SandboxMode,
    configured_permission_mode: PermissionMode,
    configured_auto_fallback: AutoFallback,
    provider_source: TuiProviderSource,
    local_process: Option<LocalProcessController>,
    host_path_policy: merry::paths::HostPathPolicy,
    workspace_permissions_store: WorkspacePermissionsStore,
    workspace_permissions: WorkspacePermissions,
    last_applied_preferences: TuiPreferences,
    permission_source: Arc<ChannelPermissionAdmissionSource>,
    pub(crate) permission_requests: mpsc::Receiver<PermissionReviewRequest>,
    pending_permission_reviews: VecDeque<PermissionReviewRequest>,
    siwc_pool: SiwcStorePool,
    model_cards: Arc<merry_app::model_cards::ModelCardRegistry>,
    xdg_paths: Option<crate::config::XdgPaths>,
    active_provider_alias: String,
    active_provider_capabilities: Option<u64>,
}

/// Outcome of applying updated TUI preferences to the live runtime.
#[derive(Debug, Default)]
pub(crate) struct ApplyPreferencesOutcome {
    /// Optional informational notice to display in the Settings footer
    /// (for example when enabling the workspace sandbox on an untrusted
    /// directory enters read-only mode).
    pub(crate) notice: Option<String>,
}

/// Outcome of resolving one pending permission review in the TUI runtime.
pub(crate) struct PermissionResolutionOutcome {
    /// Next queued permission review to present, when more are waiting.
    pub(crate) next_view: Option<crate::permission_prompt::PermissionReviewView>,
    /// Optional non-fatal warning when workspace persistence failed while
    /// falling back to session approval.
    pub(crate) warning: Option<String>,
}

pub(crate) struct TuiSessionLaunch {
    pub(crate) sandbox_mode: SandboxMode,
    pub(crate) configured_sandbox_mode: SandboxMode,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) auto_fallback: AutoFallback,
    pub(crate) configured_permission_mode: PermissionMode,
    pub(crate) configured_auto_fallback: AutoFallback,
    pub(crate) flag_overrides: TuiFlagOverrides,
    pub(crate) workspace_root: PathBuf,
    pub(crate) workspace_writable: bool,
    pub(crate) siwc_pool: SiwcStorePool,
    pub(crate) model_cards: Arc<merry_app::model_cards::ModelCardRegistry>,
}

pub(crate) type ResumeFailureKind = CodingSessionResumeFailure;

pub(crate) enum TuiSessionStartError {
    ResumeUnavailable {
        kind: ResumeFailureKind,
        session_id: SessionId,
        session_dir: PathBuf,
    },
    Fatal(CliError),
}

impl From<CliError> for TuiSessionStartError {
    fn from(error: CliError) -> Self {
        Self::Fatal(error)
    }
}

impl From<crate::coding::CodingRuntimeError> for TuiSessionStartError {
    fn from(error: crate::coding::CodingRuntimeError) -> Self {
        Self::Fatal(CliError::from(error))
    }
}

pub(crate) async fn start_tui_runtime_session(
    merry_config: Option<&MerryConfig>,
    session_store: TuiSessionStore,
    selection: SessionPickerSelection,
    preferences: &TuiPreferences,
    launch: TuiSessionLaunch,
) -> Result<TuiRuntimeSession, TuiSessionStartError> {
    let TuiSessionLaunch {
        sandbox_mode,
        configured_sandbox_mode,
        permission_mode,
        auto_fallback,
        configured_permission_mode,
        configured_auto_fallback,
        flag_overrides,
        workspace_root,
        workspace_writable,
        siwc_pool,
        model_cards,
    } = launch;
    let _admission = coding_agent_process_admission(sandbox_mode);
    let owned_config = merry_config.cloned().ok_or_else(|| {
        usage_error("Merry XDG provider config is required for runtime".to_owned())
    })?;
    let xdg_paths = crate::config::XdgPaths::from_env().map_err(unexpected)?;

    let ResolvedConfigProviderSelection {
        provider_alias: active_provider_alias,
        bundle:
            RuntimeProviderBundle {
                primary: RuntimePrimaryProviderConfig { provider, model },
                context_compaction,
                approval_review,
                retry_policy,
            },
        generation,
        context_window_tokens,
        catalog_context_window,
    } = resolve_config_provider_selection_async(
        owned_config.clone(),
        Some(preferences.clone()),
        Some(Arc::clone(&model_cards)),
        Some(xdg_paths.clone()),
        siwc_pool.clone(),
        usage_error,
    )
    .await?;

    // Desktop `workspace-trust.json` lives under `$XDG_DATA_HOME/merry/settings`,
    // distinct from `XdgPaths::state_dir()` (logs).
    let trust_store_dir = xdg_paths.settings_dir();
    let denied_secret_paths =
        EnvProviderConfig::denied_secret_paths_from_env(owned_config.home(), Some(&workspace_root));
    let subagents = subagents_with_preferences(Some(&owned_config), Some(preferences), true)?;
    let PreparedWorkspaceInputs {
        workspace_permissions_store,
        workspace_permissions,
        host_path_policy,
        backend_options,
        mcp_tools,
        coding_subagents,
        skill_roots,
        permission_review_rules,
    } = prepare_configured_workspace_inputs(
        ConfiguredWorkspaceRequest {
            merry_config: Some(&owned_config),
            paths: &xdg_paths,
            workspace_root: &workspace_root,
            workspace_writable,
            sandbox_mode,
            permission_preferences: &preferences.permissions,
            denied_secret_paths: &denied_secret_paths,
            subagents: &subagents,
            runtime_controlled_subagents: true,
            preferences: Some(preferences),
            model_cards: Some(model_cards.as_ref()),
            siwc_pool: &siwc_pool,
        },
        usage_error,
    )
    .await?;
    let live_process_backend = Arc::new(
        LiveProcessBackend::new(
            &workspace_root,
            sandbox_mode.backend_mode(),
            backend_options,
        )
        .map_err(CodingRuntimeError::from)?,
    );
    let process_backend =
        Arc::clone(&live_process_backend) as Arc<dyn merry::process::ProcessBackend>;
    let automatic_compaction =
        automatic_compaction_with_preferences(Some(&owned_config), Some(preferences))?;
    let history_retention =
        crate::runtime_config::history_retention_config(Some(&owned_config)).map_err(unexpected)?;
    let max_parallel_tool_calls =
        max_parallel_tool_calls_with_preferences(Some(&owned_config), Some(preferences))?;

    open_tui_runtime_session(
        PreparedSessionStart {
            workspace_root,
            workspace_writable,
            state_dir: trust_store_dir,
            denied_secret_paths,
            skip_workspace_trust: false,
            active_provider_alias,
            provider,
            model,
            generation,
            retry_policy,
            context_compaction,
            approval_review,
            context_window_tokens,
            catalog_context_window,
            automatic_compaction,
            history_retention,
            max_parallel_tool_calls,
            skill_roots,
            host_path_policy,
            coding_subagents,
            permission_review_rules,
            mcp_tools,
            process_backend,
            local_process: Some(LocalProcessController::CliConfig {
                live_process_backend,
                active_sandbox: ActiveSandboxSnapshot::from_effective(
                    sandbox_mode,
                    &preferences.permissions,
                ),
                sandbox_config_dirty: false,
            }),
            workspace_permissions_store,
            workspace_permissions,
            flag_overrides,
            configured_sandbox_mode,
            effective_permission_mode: permission_mode,
            effective_auto_fallback: auto_fallback,
            configured_permission_mode,
            configured_auto_fallback,
            provider_source: TuiProviderSource::CliConfig(Box::new(owned_config)),
            siwc_pool,
            model_cards,
            xdg_paths: Some(xdg_paths),
            memory_root: MemoryRootMode::FromEnv,
        },
        session_store,
        selection,
        preferences,
    )
    .await
}

impl TuiRuntimeSession {
    /// Model identity the TUI mirrors into its state: label, reasoning effort,
    /// and the effective context window the runtime resolved for it.
    pub(crate) fn model_identity(&self) -> SessionModel {
        SessionModel {
            label: self.model_label.clone(),
            reasoning_effort_label: self.reasoning_effort_label.clone(),
            context_window_tokens: self.context_window_tokens,
        }
    }

    pub(crate) fn handle(&self) -> CodingSessionHandle {
        self.session.handle()
    }

    pub(crate) fn pending_permission_review_count(&self) -> usize {
        self.pending_permission_reviews.len()
    }

    pub(crate) fn permission_review_presentation(
        &self,
    ) -> crate::permission_prompt::PermissionReviewPresentation {
        let sandbox_mode = match self.local_process.as_ref() {
            Some(
                LocalProcessController::CliConfig { active_sandbox, .. }
                | LocalProcessController::Direct { active_sandbox, .. },
            ) => active_sandbox.sandbox_mode,
            None => crate::tui::resolve_effective_sandbox(
                self.flag_overrides,
                &self.last_applied_preferences,
                self.configured_sandbox_mode,
            ),
        };
        let effective_permission_mode = crate::tui::resolve_effective_permission_mode(
            self.flag_overrides,
            &self.last_applied_preferences,
            self.configured_permission_mode,
        );
        crate::permission_prompt::PermissionReviewPresentation::new(
            Some(
                crate::permission_prompt::PermissionSandboxSummary::from_mode(
                    sandbox_mode,
                    self.workspace_writable,
                ),
            ),
            matches!(effective_permission_mode, PermissionMode::Auto),
        )
        .with_workspace_persistence(self.local_process.is_some())
    }

    pub(crate) fn is_workspace_read_only_sandbox(&self) -> bool {
        let sandbox_mode = match self.local_process.as_ref() {
            Some(
                LocalProcessController::CliConfig { active_sandbox, .. }
                | LocalProcessController::Direct { active_sandbox, .. },
            ) => active_sandbox.sandbox_mode,
            None => return false,
        };
        sandbox_mode == SandboxMode::Workspace && !self.workspace_writable
    }

    pub(crate) fn active_permission_grants(&self) -> merry::permissions::ActivePermissionGrants {
        self.session.handle().active_permission_grants()
    }

    pub(crate) fn saved_workspace_permissions(&self) -> &WorkspacePermissions {
        &self.workspace_permissions
    }

    pub(crate) fn revoke_session_grant(
        &self,
        id: merry::permissions::SessionGrantId,
    ) -> Result<bool, CliError> {
        self.session
            .handle()
            .revoke_session_grant(id)
            .map_err(unexpected)
    }

    pub(crate) fn clear_session_grants(&self) -> Result<(), CliError> {
        self.session
            .handle()
            .clear_session_grants()
            .map_err(unexpected)
    }

    pub(crate) fn revoke_review_guidance(&self, id: merry::permissions::ReviewGuidanceId) -> bool {
        self.session.handle().revoke_review_guidance(id)
    }

    pub(crate) fn take_pending_session_handoff(&self) -> Option<merry::PendingSessionHandoff> {
        self.session.handle().take_pending_session_handoff()
    }

    pub(crate) async fn remove_saved_workspace_extra_path(
        &mut self,
        path: &std::path::Path,
    ) -> Result<(), CliError> {
        let updated = self
            .workspace_permissions_store
            .remove_extra_path_async(self.workspace_root.clone(), path.to_path_buf())
            .await?;
        let _ = self.reload_workspace_permissions(updated).await?;
        Ok(())
    }

    pub(crate) async fn clear_saved_workspace_network(&mut self) -> Result<(), CliError> {
        let updated = self
            .workspace_permissions_store
            .clear_network_async(self.workspace_root.clone())
            .await?;
        let _ = self.reload_workspace_permissions(updated).await?;
        Ok(())
    }

    pub(crate) async fn remove_saved_workspace_domain(
        &mut self,
        domain: &str,
    ) -> Result<(), CliError> {
        let updated = self
            .workspace_permissions_store
            .remove_allowed_domain_async(self.workspace_root.clone(), domain.to_owned())
            .await?;
        let _ = self.reload_workspace_permissions(updated).await?;
        Ok(())
    }

    pub(crate) async fn remove_saved_workspace_review_note(
        &mut self,
        note: &str,
    ) -> Result<(), CliError> {
        let updated = self
            .workspace_permissions_store
            .remove_review_note_async(self.workspace_root.clone(), note.to_owned())
            .await?;
        // Review notes only affect AI reviewer context; avoid rebuilding
        // LiveProcessBackend or touching process sandbox state.
        self.session
            .handle()
            .set_workspace_review_notes(updated.review_notes.clone());
        self.workspace_permissions = updated;
        Ok(())
    }

    pub(crate) fn enqueue_permission_review(
        &mut self,
        request: PermissionReviewRequest,
    ) -> Option<crate::permission_prompt::PermissionReviewView> {
        if request.is_cancelled() {
            return None;
        }
        let presentation = self.permission_review_presentation();
        let should_open = self.pending_permission_reviews.is_empty();
        self.pending_permission_reviews.push_back(request);
        let total = self.pending_permission_reviews.len();
        should_open
            .then(|| {
                self.pending_permission_reviews
                    .front()
                    .map(|front| permission_review_view(front, total, presentation))
            })
            .flatten()
    }

    pub(crate) fn prune_cancelled_permission_reviews(
        &mut self,
    ) -> Option<Option<crate::permission_prompt::PermissionReviewView>> {
        let mut pruned = false;
        while self
            .pending_permission_reviews
            .front()
            .is_some_and(PermissionReviewRequest::is_cancelled)
        {
            self.pending_permission_reviews.pop_front();
            pruned = true;
        }
        pruned.then(|| {
            let presentation = self.permission_review_presentation();
            let total = self.pending_permission_reviews.len();
            self.pending_permission_reviews
                .front()
                .map(|front| permission_review_view(front, total, presentation))
        })
    }

    pub(crate) async fn resolve_permission_review(
        &mut self,
        approval_id: &str,
        action: crate::permission_prompt::PermissionOptionAction,
        note: Option<String>,
    ) -> Result<PermissionResolutionOutcome, CliError> {
        let Some(request) = self.pending_permission_reviews.pop_front() else {
            return Ok(PermissionResolutionOutcome {
                next_view: None,
                warning: None,
            });
        };
        if request.approval_id() != approval_id {
            self.pending_permission_reviews.push_front(request);
            return Err(unexpected(
                "permission review overlay did not match pending request",
            ));
        }
        let mut warning = None;
        let result = match action {
            crate::permission_prompt::PermissionOptionAction::AllowOnce => request
                .approve_with_scope_and_note(
                    merry::permissions::ApprovalScope::Once,
                    "Approved once by the Merry permission review UI.",
                    note,
                ),
            crate::permission_prompt::PermissionOptionAction::AllowSession => request
                .approve_with_scope_and_note(
                    merry::permissions::ApprovalScope::Session,
                    "Approved for session by the Merry permission review UI.",
                    note,
                ),
            crate::permission_prompt::PermissionOptionAction::AllowWorkspace => {
                match self
                    .workspace_permissions_store
                    .record_approved_request_async(
                        self.workspace_root.clone(),
                        request.request().clone(),
                        request.host_fallback_reason().cloned(),
                        note.clone(),
                        self.host_path_policy.clone(),
                    )
                    .await
                {
                    Ok(updated) => match self.reload_workspace_permissions(updated).await {
                        Ok(true) => request.approve_with_scope_and_note(
                            merry::permissions::ApprovalScope::Once,
                            "Approved and saved for this workspace by the Merry permission review UI.",
                            None,
                        ),
                        Ok(false) => request.approve_with_scope_and_note(
                            merry::permissions::ApprovalScope::Session,
                            "Approved and saved for this workspace by the Merry permission review UI.",
                            None,
                        ),
                        Err(error) => {
                            warning = Some(format!(
                                "Saved to workspace-permissions.json, but live sandbox reload failed (falling back to session grant): {error}"
                            ));
                            request.approve_with_scope_and_note(
                                merry::permissions::ApprovalScope::Session,
                                "Approved for session by the Merry permission review UI.",
                                note,
                            )
                        }
                    },
                    Err(error) => {
                        warning = Some(format!(
                            "Could not save workspace permission (approved for this session only): {error}"
                        ));
                        request.approve_with_scope_and_note(
                            merry::permissions::ApprovalScope::Session,
                            "Approved for session by the Merry permission review UI.",
                            note,
                        )
                    }
                }
            }
            crate::permission_prompt::PermissionOptionAction::Deny => {
                request.deny_with_note("Rejected by the Merry permission review UI.", note)
            }
        };
        result.map_err(unexpected)?;
        let presentation = self.permission_review_presentation();
        let total = self.pending_permission_reviews.len();
        let next_view = self
            .pending_permission_reviews
            .front()
            .map(|front| permission_review_view(front, total, presentation));
        Ok(PermissionResolutionOutcome { next_view, warning })
    }

    pub(crate) fn replace_config(&mut self, config: MerryConfig) {
        if let TuiProviderSource::CliConfig(current) = &mut self.provider_source {
            **current = config;
        }
        if let Some(LocalProcessController::CliConfig {
            sandbox_config_dirty,
            ..
        }) = &mut self.local_process
        {
            *sandbox_config_dirty = true;
        }
    }

    pub(crate) fn last_applied_preferences(&self) -> &TuiPreferences {
        &self.last_applied_preferences
    }

    pub(crate) fn set_topic_if_empty(&mut self, topic: Option<String>) {
        self.metadata.set_topic_if_empty(topic);
    }

    pub(crate) fn is_metadata_written(&self) -> bool {
        self.metadata_written
    }

    pub(crate) fn session_store(&self) -> &TuiSessionStore {
        &self.session_store
    }

    pub(crate) fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }

    /// Renames the active session's topic, marking it custom so background
    /// auto-topic generation preserves it, and persists `meta.json` + FTS5
    /// labels immediately when the session already has durable state.
    pub(crate) async fn rename_topic(
        &mut self,
        topic: Option<String>,
    ) -> Result<Option<String>, CliError> {
        self.metadata.set_custom_topic(topic);
        if self.metadata_written || self.has_persistable_activity().await {
            self.metadata.mark_active(now_unix_ms());
            self.session_store
                .write_metadata_and_index_async(&self.metadata)
                .await?;
            self.metadata_written = true;
        }
        Ok(self.metadata.topic.clone())
    }

    pub(crate) const fn flag_overrides(&self) -> TuiFlagOverrides {
        self.flag_overrides
    }

    /// Submits a user message to the interactive runtime and writes initial
    /// picker metadata (`meta.json`) on first activity so a mid-turn crash
    /// after runtime journal savepoints land remains resumable.
    pub(crate) async fn submit_message(
        &mut self,
        message: merry::events::UserMessageInput,
        fallback_text: &str,
    ) -> Result<(), RuntimeAgentError> {
        self.input
            .submit_message(message, None, InputDelivery::NextBoundary)
            .await?;
        let fallback_topic = if self.metadata.topic.is_none() {
            let topic = crate::tui::session_list::compact_session_text(fallback_text);
            (!topic.is_empty()).then_some(topic)
        } else {
            None
        };
        self.ensure_metadata_written(fallback_topic).await;
        Ok(())
    }

    /// Writes `meta.json` on first user submission (or once a fallback topic
    /// becomes available) without creating metadata for untouched empty sessions.
    pub(crate) async fn ensure_metadata_written(&mut self, fallback_topic: Option<String>) {
        let had_topic = self.metadata.topic.is_some();
        self.metadata.set_topic_if_empty(fallback_topic);
        let topic_populated = !had_topic && self.metadata.topic.is_some();
        if self.metadata_written && !topic_populated {
            return;
        }
        self.metadata.mark_active(now_unix_ms());
        match self
            .session_store
            .write_metadata_and_index_async(&self.metadata)
            .await
        {
            Ok(()) => {
                self.metadata_written = true;
            }
            Err(error) => {
                tracing::warn!(
                    session_id = %self.metadata.session_id,
                    error = ?error,
                    "could not write initial TUI session metadata"
                );
            }
        }
    }

    /// Refreshes picker metadata after an automatic runtime turn savepoint
    /// without blocking the TUI loop on background topic generation.
    pub(crate) async fn sync_metadata_on_turn_settled(&mut self, fallback_topic: Option<String>) {
        if let Some(topic) = self.session.handle().cached_session_topic().await {
            self.metadata.apply_auto_topic(topic);
        } else {
            self.metadata.set_topic_if_empty(fallback_topic);
        }
        self.metadata.mark_active(now_unix_ms());
        match self
            .session_store
            .write_metadata_and_index_async(&self.metadata)
            .await
        {
            Ok(()) => {
                self.metadata_written = true;
            }
            Err(error) => {
                tracing::warn!(
                    session_id = %self.metadata.session_id,
                    error = ?error,
                    "could not refresh TUI session metadata after turn"
                );
            }
        }
    }

    pub(crate) async fn save_on_exit(&mut self) -> Result<(), CliError> {
        self.apply_generated_topic().await;
        self.metadata.mark_active(now_unix_ms());
        self.session
            .handle()
            .save_session_to(self.session_store.session_state_store())
            .await
            .map_err(unexpected)?;
        self.session_store
            .write_metadata_and_index_async(&self.metadata)
            .await?;
        self.metadata_written = true;
        let _ = self.session.as_agent().close().await;
        Ok(())
    }

    /// Returns true when this session has resumed history, already persisted a
    /// journal (for example via `/save`), or recorded at least one transcript item.
    pub(crate) async fn has_persistable_activity(&self) -> bool {
        if self.resumed {
            return true;
        }
        if self
            .session_store
            .session_state_store()
            .contains_session(&self.metadata.session_id)
            .await
            .unwrap_or(false)
        {
            return true;
        }
        self.session
            .handle()
            .session_transcript()
            .await
            .is_ok_and(|items| !items.is_empty())
    }

    /// Stops the interactive run (if still active), releases the reservation,
    /// and removes the session directory when an untouched new session exits
    /// without writing any persisted files.
    pub(crate) async fn discard_if_empty(&mut self) {
        self.stream.request_cancel();
        let _ = self.stream.wait_until_closed().await;
        self.session.discard_if_empty().await;
    }

    pub(crate) async fn save_now(&mut self) -> Result<(), CliError> {
        self.apply_generated_topic().await;
        self.metadata.mark_active(now_unix_ms());
        self.control
            .save_session_to(self.session_store.session_state_store())
            .await
            .map_err(unexpected)?;
        self.session_store
            .write_metadata_and_index_async(&self.metadata)
            .await?;
        self.metadata_written = true;
        Ok(())
    }

    async fn apply_generated_topic(&mut self) {
        if let Some(topic) = self.session.handle().session_topic().await {
            self.metadata.apply_auto_topic(topic);
        }
    }

    pub(crate) async fn session_transcript(&self) -> Result<Vec<SessionTranscriptItem>, CliError> {
        self.session
            .handle()
            .session_transcript()
            .await
            .map_err(unexpected)
    }

    pub(crate) async fn plan_session_snapshot(&self) -> merry::events::PlanSessionSnapshot {
        self.session.handle().plan_session_snapshot().await
    }

    pub(crate) async fn plan_documents(&self) -> Vec<merry::events::PlanDocument> {
        self.session.handle().plan_documents().await
    }

    pub(crate) async fn todo_items(&self) -> Vec<merry::events::TodoItem> {
        self.session.handle().todo_items().await
    }

    #[cfg(feature = "web")]
    pub(crate) fn trajectory_handle(&self) -> merry::observability::TrajectoryHandle {
        self.session.trajectory_handle()
    }
}

pub(crate) fn default_tui_session_id() -> merry::events::SessionId {
    crate::session_id::new_ephemeral_session_id()
}

#[cfg(test)]
#[path = "runtime_context_window_tests.rs"]
mod context_window_tests;
#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
