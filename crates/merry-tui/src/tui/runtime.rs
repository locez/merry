#[path = "runtime_config.rs"]
mod configured;

#[cfg(test)]
pub(crate) use configured::configured_generation_config;
pub(crate) use configured::start_tui_runtime_session_with_config;

use crate::cli_error::{CliError, unexpected, usage_error};
use crate::coding::{
    AutoFallback, CodingPermissionPolicy, CodingRuntimeError, HeadlessCodingRuntimeInput,
    PermissionMode, SandboxMode, build_coding_session_builder, coding_agent_process_admission,
};
use crate::config::{EnvProviderConfig, MerryConfig};
use crate::mcp_tools::discover_configured_mcp_tools;
use crate::provider_config::{
    RuntimePrimaryProviderConfig, RuntimeProviderBundle, RuntimeRoleOverrides,
    build_coding_subagents_config, runtime_provider_bundle_from_config_with_overrides,
};
use crate::runtime_config::{
    host_path_policy_with_extra_denied, main_reasoning_effort,
    prepared_action_process_backend_options_with_overrides,
};
use crate::runtime_selection::{
    automatic_compaction_with_preferences, context_window_tokens_with_preferences,
    max_parallel_tool_calls_with_preferences, subagents_with_preferences,
};
use crate::tui::config::{TuiFlagOverrides, TuiProviderConfig};
use crate::tui::preferences::{TuiPermissionPreferences, TuiPreferences};
use crate::tui::session_list::{TuiSessionMetadata, TuiSessionStore, now_unix_ms};
use crate::tui::session_picker::SessionPickerSelection;
use crate::workspace_permissions::{WorkspacePermissions, WorkspacePermissionsStore};
use merry::InteractiveSettingsUpdate;
use merry::coding::{
    AgentLoopControl, AgentLoopInput, CodingSession, CodingSessionHandle, CodingSessionOpenError,
    CodingSessionOpenMode, CodingSessionResumeFailure, InteractiveCodingRun, InteractiveError,
    InteractiveRunEventStream,
};
use merry::events::{SessionId, SessionTranscriptItem, SkillMetadata};
use merry::mcp::McpServerDiagnostic;
use merry::observability::SubagentActivityReceiver;
use merry::permissions::{
    ChannelPermissionAdmissionSource, PermissionReviewChannel, PermissionReviewRequest,
};
use merry::process::LiveProcessBackend;
use merry::providers::GenerationConfig;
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
    pub(crate) metadata: TuiSessionMetadata,
    metadata_written: bool,
    pub(crate) resumed: bool,
    pub(crate) startup_warnings: Vec<McpServerDiagnostic>,
    session: CodingSession,
    session_store: TuiSessionStore,
    pub(crate) stream: InteractiveRunEventStream,
    pub(crate) subagent_activity: SubagentActivityReceiver,
    pub(crate) input: AgentLoopInput,
    pub(crate) control: AgentLoopControl,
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
    } = launch;
    let _admission = coding_agent_process_admission(sandbox_mode);
    let owned_config = merry_config.cloned().ok_or_else(|| {
        usage_error("Merry XDG provider config is required for runtime".to_owned())
    })?;

    let role_overrides = runtime_role_overrides(merry_config, preferences);
    let RuntimeProviderBundle {
        primary,
        context_compaction,
        approval_review,
        retry_policy,
    } = runtime_provider_bundle_from_config_with_overrides(
        merry_config,
        preferences.provider.as_deref(),
        preference_model_override(&owned_config, preferences)?,
        role_overrides,
        usage_error,
    )?;
    let RuntimePrimaryProviderConfig { provider, model } = primary;
    let model_label = model.as_str().to_owned();
    let generation =
        generation_config_with_preferences(merry_config, preferences).map_err(unexpected)?;
    let reasoning_effort_label = generation
        .reasoning_effort()
        .map(|effort| effort.as_str().to_owned());
    let (session_id, mut metadata, should_resume) = session_start(selection, &workspace_root);
    let state_store = session_store.session_state_store();
    metadata.model = Some(model_label.clone());
    metadata.reasoning_effort = reasoning_effort_label.clone();
    let xdg_paths = crate::config::XdgPaths::from_env().map_err(unexpected)?;
    let state_dir = xdg_paths.state_dir().to_path_buf();
    let home_dir = merry_config
        .map(MerryConfig::home)
        .unwrap_or_else(|| xdg_paths.home());
    let denied_secret_paths =
        EnvProviderConfig::denied_secret_paths_from_env(home_dir, Some(&workspace_root));
    let workspace_permissions_store = WorkspacePermissionsStore::from_xdg_paths(&xdg_paths);
    let workspace_permissions = workspace_permissions_store
        .load_for_workspace_async(workspace_root.clone())
        .await?;
    let resolved_host_path_policy =
        host_path_policy_with_extra_denied(merry_config, &denied_secret_paths)
            .map_err(unexpected)?;
    let mut backend_options = prepared_action_process_backend_options_with_overrides(
        merry_config,
        sandbox_mode,
        Some(&workspace_permissions),
        &preferences.permissions,
        &denied_secret_paths,
    )
    .await?;
    if !workspace_writable {
        backend_options = backend_options.read_only_workspace();
    }
    let live_process_backend = Arc::new(
        LiveProcessBackend::new(
            &workspace_root,
            sandbox_mode.backend_mode(),
            backend_options,
        )
        .map_err(CodingRuntimeError::from)?,
    );
    let backend = Arc::clone(&live_process_backend) as Arc<dyn merry::process::ProcessBackend>;
    let (permission_source, permission_requests) = PermissionReviewChannel::new(8).into_parts();
    let mcp = discover_configured_mcp_tools(merry_config).await?;
    let startup_warnings = mcp.warnings().to_vec();
    let subagents = subagents_with_preferences(merry_config, Some(preferences), true)?;
    let coding_subagents = build_coding_subagents_config(
        merry_config,
        &subagents,
        &workspace_root,
        workspace_writable,
        true,
        usage_error,
    )?;
    let history_retention =
        crate::runtime_config::history_retention_config(merry_config).map_err(unexpected)?;
    let runtime_input = HeadlessCodingRuntimeInput {
        session_id: session_id.as_str(),
        root: &workspace_root,
        provider,
        model,
        process_backend: backend,
        extra_tools: Vec::new(),
        automatic_compaction: automatic_compaction_with_preferences(
            merry_config,
            Some(preferences),
        )?,
        history_retention,
        retry_policy,
        context_compaction,
        approval_review,
        context_window_tokens: context_window_tokens_with_preferences(Some(preferences))?,
        skill_roots: merry_config
            .map(MerryConfig::skill_roots)
            .transpose()
            .map_err(unexpected)?
            .unwrap_or_default(),
        host_path_policy: resolved_host_path_policy.clone(),
        subagents: coding_subagents,
        workspace_tool_limits: None,
        workspace_writable,
    };
    let permission_policy = CodingPermissionPolicy::for_permission_mode(
        permission_mode.coding_mode(),
        auto_fallback.coding_fallback(),
        Some(Arc::clone(&permission_source)
            as Arc<dyn merry::permissions::PermissionAdmissionSource>),
    )
    .map_err(unexpected)?;
    let permission_review_rules = merry_config
        .map(MerryConfig::permission_review_rules)
        .transpose()
        .map_err(unexpected)?
        .unwrap_or_default();
    let max_parallel_tool_calls =
        max_parallel_tool_calls_with_preferences(merry_config, Some(preferences))?;
    let open_mode = if should_resume {
        CodingSessionOpenMode::Resume
    } else {
        CodingSessionOpenMode::New
    };
    let session = build_coding_session_builder(
        runtime_input,
        permission_policy,
        permission_review_rules,
        max_parallel_tool_calls,
    )
    .map_err(CliError::from)?
    .with_workspace_review_notes(workspace_permissions.review_notes.clone())
    .mcp_tools(mcp)
    .open(state_store, open_mode)
    .await
    .map_err(|error| match error {
        CodingSessionOpenError::ResumeUnavailable {
            kind,
            session_id,
            session_dir,
            message,
        } => {
            tracing::warn!(
                session_id = %session_id,
                error = %message,
                "cannot resume historical session directly"
            );
            TuiSessionStartError::ResumeUnavailable {
                kind,
                session_id,
                session_dir,
            }
        }
        other => TuiSessionStartError::Fatal(unexpected(other)),
    })?;
    let InteractiveCodingRun {
        stream,
        input,
        control,
        subagent_activity,
        skills,
    } = session
        .start_interactive(generation)
        .await
        .map_err(unexpected)?;
    if preferences
        .context_compaction_model
        .as_ref()
        .is_some_and(|b| b.reasoning_effort.is_some())
        || preferences
            .approval_review_model
            .as_ref()
            .is_some_and(|b| b.reasoning_effort.is_some())
    {
        let role_overrides = runtime_role_overrides(Some(&owned_config), preferences);
        let bundle = runtime_provider_bundle_from_config_with_overrides(
            Some(&owned_config),
            preferences.provider.as_deref(),
            preference_model_override(&owned_config, preferences)?,
            role_overrides,
            usage_error,
        )?;
        let startup_update = configured::attach_live_role_models(
            InteractiveSettingsUpdate::default(),
            &bundle,
            preferences,
        );
        control
            .update_settings(startup_update)
            .await
            .map_err(unexpected)?;
    }

    Ok(TuiRuntimeSession {
        workspace_root,
        workspace_writable,
        state_dir,
        denied_secret_paths,
        skip_workspace_trust: false,
        model_label,
        reasoning_effort_label,
        metadata,
        metadata_written: should_resume,
        resumed: should_resume,
        startup_warnings,
        session,
        session_store,
        stream,
        subagent_activity,
        input,
        control,
        skills,
        flag_overrides,
        configured_sandbox_mode,
        configured_permission_mode,
        configured_auto_fallback,
        provider_source: TuiProviderSource::CliConfig(Box::new(owned_config)),
        local_process: Some(LocalProcessController::CliConfig {
            live_process_backend,
            active_sandbox: ActiveSandboxSnapshot::from_effective(
                sandbox_mode,
                &preferences.permissions,
            ),
            sandbox_config_dirty: false,
        }),
        host_path_policy: resolved_host_path_policy,
        workspace_permissions_store,
        workspace_permissions,
        last_applied_preferences: preferences.clone(),
        permission_source,
        permission_requests,
        pending_permission_reviews: VecDeque::new(),
    })
}

impl TuiRuntimeSession {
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
            write_session_metadata(&self.session_store, &self.metadata).await?;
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
    ) -> Result<(), InteractiveError> {
        self.input.submit_message(message).await?;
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
        match write_session_metadata(&self.session_store, &self.metadata).await {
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
        match write_session_metadata(&self.session_store, &self.metadata).await {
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
        write_session_metadata(&self.session_store, &self.metadata).await?;
        self.metadata_written = true;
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
        write_session_metadata(&self.session_store, &self.metadata).await?;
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

async fn write_session_metadata(
    store: &TuiSessionStore,
    metadata: &TuiSessionMetadata,
) -> Result<(), CliError> {
    let stored = store.clone();
    let recorded = metadata.clone();
    tokio::task::spawn_blocking(move || stored.write_metadata(&recorded))
        .await
        .map_err(unexpected)?
        .map_err(unexpected)?;
    store
        .session_state_store()
        .update_session_search_labels(&metadata.session_id, metadata.topic.as_deref())
        .await;
    Ok(())
}

fn permission_review_view(
    request: &PermissionReviewRequest,
    queue_total: usize,
    presentation: crate::permission_prompt::PermissionReviewPresentation,
) -> crate::permission_prompt::PermissionReviewView {
    crate::permission_prompt::PermissionReviewView::from_request_with_presentation(
        request,
        queue_total,
        presentation,
    )
}

pub(super) fn preference_model_override<'a>(
    config: &MerryConfig,
    preferences: &'a TuiPreferences,
) -> Result<Option<&'a str>, CliError> {
    let provider = match preferences.provider.as_deref() {
        Some(provider) => provider.to_owned(),
        None => config.default_provider().map_err(unexpected)?.alias,
    };
    Ok(preferences.model_for_provider(&provider))
}

fn session_start(
    selection: SessionPickerSelection,
    workspace_root: &std::path::Path,
) -> (SessionId, TuiSessionMetadata, bool) {
    let now = now_unix_ms();
    match selection {
        SessionPickerSelection::Resume(mut metadata) => {
            metadata.mark_active(now);
            (metadata.session_id.clone(), metadata, true)
        }
        SessionPickerSelection::New | SessionPickerSelection::Quit => {
            let session_id = default_tui_session_id();
            let metadata =
                TuiSessionMetadata::new(session_id.clone(), workspace_root.to_path_buf(), now);
            (session_id, metadata, false)
        }
    }
}

pub(crate) fn default_tui_session_id() -> merry::events::SessionId {
    crate::session_id::new_ephemeral_session_id()
}

pub(super) fn generation_config_with_preferences(
    merry_config: Option<&MerryConfig>,
    preferences: &TuiPreferences,
) -> Result<GenerationConfig, crate::config::ConfigError> {
    let selected_provider = match preferences.provider.as_deref() {
        Some(provider) => Some(provider.to_owned()),
        None => merry_config
            .map(MerryConfig::configured_default_provider)
            .transpose()?
            .flatten()
            .map(|provider| provider.alias),
    };
    let preference_reasoning_effort = selected_provider
        .as_deref()
        .and_then(|provider| preferences.reasoning_effort_for_provider(provider))
        .cloned();
    let provider_reasoning_effort = merry_config
        .zip(selected_provider.as_deref())
        .map(|(config, provider)| config.effective_provider_reasoning_effort(provider))
        .transpose()?
        .flatten();
    let reasoning_effort = preference_reasoning_effort
        .or(provider_reasoning_effort)
        .or(main_reasoning_effort(merry_config)?);
    // The service tier is provider-specific, so the selected provider owns it.
    // It is never inherited from [providers.default] when that default names a
    // different provider, which may not accept the tier at all.
    let preference_service_tier = selected_provider
        .as_deref()
        .and_then(|provider| preferences.service_tier_for_provider(provider))
        .filter(|tier| {
            let Some((config, provider)) = merry_config.zip(selected_provider.as_deref()) else {
                return true;
            };
            config
                .provider_profile(provider)
                .ok()
                .is_some_and(|profile| {
                    profile.kind() == crate::config::ConfiguredProviderKind::OpenAiCompatible
                        && profile
                            .protocol()
                            .unwrap_or_default()
                            .supports_service_tier(*tier)
                })
        });
    let provider_service_tier = merry_config
        .zip(selected_provider.as_deref())
        .map(|(config, provider)| config.effective_provider_service_tier(provider))
        .transpose()?
        .flatten();
    let service_tier = preference_service_tier.or(provider_service_tier);
    Ok(GenerationConfig::default()
        .with_reasoning_effort(reasoning_effort)
        .with_service_tier(service_tier))
}

pub(super) fn permission_review_mode_for(
    mode: PermissionMode,
    fallback: AutoFallback,
) -> merry::permissions::PermissionReviewMode {
    match mode {
        PermissionMode::AlwaysApprove => merry::permissions::PermissionReviewMode::FullyTrusted,
        PermissionMode::Deny => merry::permissions::PermissionReviewMode::DenyAll,
        PermissionMode::Ask => merry::permissions::PermissionReviewMode::HostDecisionOnly,
        PermissionMode::Auto => match fallback {
            AutoFallback::Ask => merry::permissions::PermissionReviewMode::ModelThenHostFallback,
            AutoFallback::Deny => merry::permissions::PermissionReviewMode::Required,
        },
    }
}

pub(super) fn runtime_role_overrides<'a>(
    merry_config: Option<&MerryConfig>,
    preferences: &'a TuiPreferences,
) -> RuntimeRoleOverrides<'a> {
    let valid_role = |binding: Option<&'a crate::tui::preferences::RoleModelOverride>| {
        let binding = binding?;
        let provider = binding.provider.as_deref()?;
        let model = binding.model.as_deref()?;
        if merry_config.is_some_and(|config| config.provider_profile(provider).is_err()) {
            return None;
        }
        Some((provider, model))
    };
    RuntimeRoleOverrides {
        context_compaction: valid_role(preferences.context_compaction_model.as_ref()),
        approval_review: valid_role(preferences.approval_review_model.as_ref()),
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
