//! Pure helper functions shared between [`super::TuiRuntimeSession`] startup,
//! live preference updates, and direct [`TuiConfig`] configuration.

use super::{ActiveSandboxSnapshot, LocalProcessController, default_tui_session_id};
use crate::{
    cli_error::{CliError, unexpected, usage_error},
    coding::{AutoFallback, CodingRuntimeError, PermissionMode, SandboxMode},
    config::MerryConfig,
    provider_config::{RuntimeProviderBundle, RuntimeRoleOverrides},
    runtime_config::{apply_permission_layers_to_backend_options, main_reasoning_effort},
    tui::{
        config::{TuiFlagOverrides, TuiProcessConfig, TuiProviderConfig},
        preferences::{TuiPermissionPreferences, TuiPreferences},
        session_list::{TuiSessionMetadata, TuiSessionStore, now_unix_ms},
        session_picker::SessionPickerSelection,
    },
    workspace_permissions::WorkspacePermissions,
    workspace_trust::{TrustWorkspace, lookup_stored_trust_async},
};
use merry::{
    InteractivePrimaryModel, InteractiveProcessExecutionUpdate, InteractiveSettingsUpdate,
    coding::RuntimeModelRole,
    events::SessionId,
    permissions::{CapabilityPolicy, PermissionReviewRequest},
    process::{
        LiveProcessBackend, PreparedLiveReplace, ProcessBackend, ProcessBackendOptions,
        SessionGrantClearPolicy,
    },
    providers::{GenerationConfig, ModelName, ModelProvider, ModelRetryPolicy},
};
use std::{path::Path, sync::Arc};

pub(super) async fn resolve_workspace_writability_for_sandbox_switch(
    previous_sandbox: SandboxMode,
    next_sandbox: SandboxMode,
    current_writable: bool,
    skip_workspace_trust: bool,
    workspace_root: &Path,
    state_dir: &Path,
) -> Result<(bool, Option<String>), CliError> {
    if previous_sandbox == SandboxMode::Off
        && next_sandbox == SandboxMode::Workspace
        && !skip_workspace_trust
    {
        let (_, stored) =
            lookup_stored_trust_async(workspace_root.to_path_buf(), state_dir.to_path_buf())
                .await?;
        return match stored {
            Some(TrustWorkspace::Yes) => Ok((true, None)),
            Some(TrustWorkspace::No) => Ok((
                false,
                Some("Workspace sandbox enabled in read-only mode (saved trust choice).".to_owned()),
            )),
            None => Ok((
                false,
                Some(
                    "Workspace is untrusted — sandbox entered read-only mode. Select 'Trust workspace (rw)' below to enable writes."
                        .to_owned(),
                ),
            )),
        };
    }
    Ok((current_writable, None))
}

pub(super) fn clear_policy_for_preferences(
    previous_sandbox: SandboxMode,
    next_sandbox: SandboxMode,
    options: &ProcessBackendOptions,
) -> SessionGrantClearPolicy {
    if previous_sandbox != next_sandbox {
        SessionGrantClearPolicy::ClearAll
    } else {
        SessionGrantClearPolicy::RevokeDenied {
            network_denied: options.network_policy() == CapabilityPolicy::Deny,
            denied_host_integrations: options.denied_host_integrations().to_vec(),
        }
    }
}

pub(super) fn prepare_live_process_execution<'a>(
    live_process_backend: &'a LiveProcessBackend,
    workspace_root: &Path,
    effective_sandbox: SandboxMode,
    options: ProcessBackendOptions,
    clear_policy: SessionGrantClearPolicy,
) -> Result<(PreparedLiveReplace<'a>, InteractiveProcessExecutionUpdate), CliError> {
    if effective_sandbox == SandboxMode::Workspace
        && let Err(error) = merry::process::probe_workspace_sandbox()
    {
        return Err(usage_error(error));
    }
    let prepared = live_process_backend
        .prepare_replace(
            workspace_root,
            effective_sandbox.backend_mode(),
            options,
            clear_policy,
        )
        .map_err(CodingRuntimeError::from)?;
    let exec_update = InteractiveProcessExecutionUpdate::new(
        prepared.session().admission(),
        prepared.session().runner(),
        prepared.session().permissioned_factory(),
    );
    Ok((prepared, exec_update))
}

pub(super) fn attach_live_role_models(
    update: InteractiveSettingsUpdate,
    bundle: &RuntimeProviderBundle,
    preferences: &TuiPreferences,
) -> InteractiveSettingsUpdate {
    attach_role_models_with_preferences(
        update,
        &bundle.primary.provider,
        &bundle.primary.model,
        merry_app::runtime_selection::effective_retry_policy_with_preferences(
            bundle.retry_policy,
            Some(preferences),
        ),
        bundle.context_compaction.as_ref(),
        bundle.approval_review.as_ref(),
        preferences,
    )
}

pub(super) fn attach_role_models_with_preferences(
    mut update: InteractiveSettingsUpdate,
    primary_provider: &Arc<dyn ModelProvider>,
    primary_model: &ModelName,
    retry_policy: ModelRetryPolicy,
    context_compaction: Option<&merry::profiles::CodingModelRoleConfig>,
    approval_review: Option<&merry::profiles::CodingModelRoleConfig>,
    preferences: &TuiPreferences,
) -> InteractiveSettingsUpdate {
    let build_role = |role_cfg: Option<&merry::profiles::CodingModelRoleConfig>,
                      effort: Option<merry::providers::ReasoningEffort>|
     -> Option<InteractivePrimaryModel> {
        if let Some(cfg) = role_cfg {
            Some(
                InteractivePrimaryModel::new(cfg.provider(), cfg.model().clone(), retry_policy)
                    .with_reasoning_effort(effort),
            )
        } else if effort.is_some() {
            Some(
                InteractivePrimaryModel::new(
                    Arc::clone(primary_provider),
                    primary_model.clone(),
                    retry_policy,
                )
                .with_reasoning_effort(effort),
            )
        } else {
            None
        }
    };
    let compaction_effort = preferences
        .context_compaction_model
        .as_ref()
        .and_then(|binding| binding.reasoning_effort.clone());
    let approval_effort = preferences
        .approval_review_model
        .as_ref()
        .and_then(|binding| binding.reasoning_effort.clone());
    update = update.with_role_model(
        RuntimeModelRole::ContextCompaction,
        build_role(context_compaction, compaction_effort),
    );
    update = update.with_role_model(
        RuntimeModelRole::ApprovalReview,
        build_role(approval_review, approval_effort),
    );
    update
}

pub(super) fn build_process_backend(
    process: &TuiProcessConfig,
    workspace_root: &Path,
    workspace_writable: bool,
    preferences: &TuiPreferences,
    workspace_permissions: &WorkspacePermissions,
) -> Result<(Arc<dyn ProcessBackend>, Option<LocalProcessController>), CliError> {
    match process {
        TuiProcessConfig::Disabled => Ok((TuiProcessConfig::disabled_backend(), None)),
        TuiProcessConfig::Custom(backend) => Ok((Arc::clone(backend), None)),
        TuiProcessConfig::Local { sandbox, options } => {
            let effective_sandbox = crate::tui::resolve_effective_sandbox(
                TuiFlagOverrides::default(),
                preferences,
                *sandbox,
            );
            if effective_sandbox == SandboxMode::Workspace
                && let Err(error) = merry::process::probe_workspace_sandbox()
            {
                return Err(usage_error(error));
            }
            let effective_options = apply_local_process_options(
                options.as_ref().clone(),
                workspace_writable,
                &preferences.permissions,
                workspace_permissions,
            );
            let live_process_backend = Arc::new(
                LiveProcessBackend::new(
                    workspace_root,
                    effective_sandbox.backend_mode(),
                    effective_options,
                )
                .map_err(CodingRuntimeError::from)?,
            );
            let backend = Arc::clone(&live_process_backend) as Arc<dyn ProcessBackend>;
            let controller = LocalProcessController::Direct {
                live_process_backend,
                base_options: options.clone(),
                active_sandbox: ActiveSandboxSnapshot::from_effective(
                    effective_sandbox,
                    &preferences.permissions,
                ),
            };
            Ok((backend, Some(controller)))
        }
    }
}

pub(super) fn apply_local_process_options(
    options: ProcessBackendOptions,
    workspace_writable: bool,
    overrides: &TuiPermissionPreferences,
    workspace_permissions: &WorkspacePermissions,
) -> ProcessBackendOptions {
    let mut options =
        apply_permission_layers_to_backend_options(options, Some(workspace_permissions), overrides);
    if !workspace_writable {
        options = options.read_only_workspace();
    }
    options
}

pub(super) fn configured_primary_model(
    provider: &TuiProviderConfig,
    preferences: &TuiPreferences,
) -> Result<ModelName, CliError> {
    match preferences.model_for_provider(provider.alias()) {
        Some(model) => ModelName::new(model).map_err(|error| usage_error(error.to_string())),
        None => Ok(provider.primary_model().clone()),
    }
}

pub(super) fn configured_role_provider(
    role: RuntimeModelRole,
    provider_cfg: &TuiProviderConfig,
    primary_provider: &Arc<dyn ModelProvider>,
    configured_role: Option<&merry::profiles::CodingModelRoleConfig>,
    override_binding: Option<&crate::tui::preferences::RoleModelOverride>,
) -> Result<Option<merry::profiles::CodingModelRoleConfig>, CliError> {
    if let Some(binding) = override_binding
        && let Some(model) = binding.model.as_deref()
        && binding
            .provider
            .as_deref()
            .is_none_or(|alias| alias == provider_cfg.alias())
    {
        let model = ModelName::new(model).map_err(|error| usage_error(error.to_string()))?;
        return merry::profiles::CodingModelRoleConfig::new(
            role,
            Arc::clone(primary_provider),
            model,
        )
        .map(Some)
        .map_err(|error| usage_error(error.to_string()));
    }
    Ok(configured_role.cloned())
}

pub(crate) fn configured_generation_config(
    provider: &TuiProviderConfig,
    model: &ModelName,
    preferences: &TuiPreferences,
    resolved_card: Option<&merry_app::model_cards::ResolvedModelCard>,
) -> GenerationConfig {
    let model_disallows_reasoning = resolved_card
        .and_then(|resolved| resolved.card.reasoning.as_ref())
        .is_some_and(|reasoning| !reasoning.supported);
    let explicit = preferences
        .reasoning_effort_for_model(provider.alias(), model.as_str())
        .cloned();
    let reasoning_effort = match explicit {
        Some(effort) => Some(effort),
        None if model_disallows_reasoning => None,
        None => provider.generation().reasoning_effort().cloned(),
    };
    provider
        .generation()
        .clone()
        .with_reasoning_effort(reasoning_effort)
}

pub(crate) fn tier_kind_for_param(
    param_name: &str,
) -> Option<crate::config::ConfiguredProviderKind> {
    match param_name {
        "speed" => Some(crate::config::ConfiguredProviderKind::Anthropic),
        "service_tier" => Some(crate::config::ConfiguredProviderKind::OpenAiCompatible),
        _ => None,
    }
}

pub(crate) fn configured_primary_provider_with_preferences(
    provider_cfg: &TuiProviderConfig,
    base_primary: &Arc<dyn ModelProvider>,
    preferences: &TuiPreferences,
) -> Result<Arc<dyn ModelProvider>, CliError> {
    let kind = provider_cfg.provider_kind().or_else(|| {
        base_primary
            .tier_spec()
            .and_then(|s| tier_kind_for_param(s.param_name))
    });
    let Some(kind) = kind else {
        return Ok(Arc::clone(base_primary));
    };
    let protocol = provider_cfg.openai_protocol();
    let Some(tier_override) = preferences.tier_for_provider(provider_cfg.alias(), kind, protocol)
    else {
        return Ok(Arc::clone(base_primary));
    };
    base_primary
        .with_tier(Some(tier_override))
        .map_err(|error| usage_error(error.to_string()))
}

/// Effective context window the runtime resolves for `model` on `provider`:
/// an explicit per-model preference, then provider metadata / catalog card,
/// then the bundled catalog, then the fallback, each after the default
/// effective-window percentage.
pub(crate) fn session_context_window_tokens(
    provider: &dyn ModelProvider,
    model: &ModelName,
    provider_alias: &str,
    preferences: &TuiPreferences,
    catalog_hint: Option<merry::coding::CatalogContextWindowHint>,
) -> Option<u64> {
    let explicit = preferences
        .context_window_for_model(provider_alias, model.as_str())
        .map(std::num::NonZeroU64::get);
    match merry::coding::resolve_effective_context_window_with_hint(
        explicit,
        provider.capabilities().max_input_tokens(),
        catalog_hint,
        model.as_str(),
    ) {
        Ok(tokens) => Some(tokens),
        Err(error) => {
            tracing::debug!(error = %error, "effective context window unavailable");
            None
        }
    }
}

pub(crate) fn selected_provider_alias_from_config(
    merry_config: Option<&MerryConfig>,
    preferences: &TuiPreferences,
) -> Result<Option<String>, crate::config::ConfigError> {
    match preferences.provider.as_deref() {
        Some(provider) => Ok(Some(provider.to_owned())),
        None => Ok(merry_config
            .map(MerryConfig::configured_default_provider)
            .transpose()?
            .flatten()
            .map(|provider| provider.alias)
            .or_else(|| {
                merry_config.and_then(|cfg| match cfg.provider_aliases().as_slice() {
                    [sole] => Some(sole.clone()),
                    _ => None,
                })
            })),
    }
}

pub(crate) async fn resolve_card_for_config(
    registry: &merry_app::model_cards::ModelCardRegistry,
    xdg_paths: Option<&crate::config::XdgPaths>,
    merry_config: Option<&MerryConfig>,
    alias: &str,
    model: &str,
) -> Option<merry_app::model_cards::ResolvedModelCard> {
    let provider_card = match xdg_paths {
        Some(paths) => {
            crate::provider_management::load_cached_provider_model_card_async(paths, alias, model)
                .await
        }
        None => None,
    };
    let effective = merry_config.and_then(|cfg| cfg.provider_by_alias(alias).ok());
    let (provider_kind, base_url) = match effective.as_ref() {
        Some(eff) => (Some(eff.kind()), eff.base_url()),
        None => (
            merry_config
                .and_then(|cfg| cfg.provider_profile(alias).ok())
                .map(|profile| profile.kind()),
            None,
        ),
    };
    registry
        .resolve_async(
            model,
            merry_app::model_cards::ModelCardLookupContext {
                provider_kind,
                base_url,
                provider_card: provider_card.as_ref(),
            },
        )
        .await
}

pub(super) async fn write_session_metadata(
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

pub(super) fn permission_review_view(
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

fn selected_provider_alias(
    config: &MerryConfig,
    preferences: &TuiPreferences,
) -> Result<String, CliError> {
    match preferences.provider.as_deref() {
        Some(provider) => Ok(provider.to_owned()),
        None => match config.configured_default_provider().map_err(unexpected)? {
            Some(default) => Ok(default.alias),
            None => match config.provider_aliases().as_slice() {
                [sole] => Ok(sole.clone()),
                _ => Ok(config.default_provider().map_err(unexpected)?.alias),
            },
        },
    }
}

pub(super) fn preference_model_override<'a>(
    config: &MerryConfig,
    preferences: &'a TuiPreferences,
) -> Result<Option<&'a str>, CliError> {
    let provider = selected_provider_alias(config, preferences)?;
    Ok(preferences.model_for_provider(&provider))
}

pub(super) fn preference_tier_override<'a>(
    config: &MerryConfig,
    preferences: &'a TuiPreferences,
) -> Result<Option<&'a str>, CliError> {
    let provider = selected_provider_alias(config, preferences)?;
    let Ok(profile) = config.provider_profile(&provider) else {
        return Ok(None);
    };
    Ok(preferences.tier_for_provider(&provider, profile.kind(), profile.protocol()))
}

pub(super) fn session_start(
    selection: SessionPickerSelection,
    workspace_root: &Path,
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

pub(super) fn generation_config_with_preferences(
    merry_config: Option<&MerryConfig>,
    model: &ModelName,
    preferences: &TuiPreferences,
    resolved_card: Option<&merry_app::model_cards::ResolvedModelCard>,
) -> Result<GenerationConfig, crate::config::ConfigError> {
    let selected_provider = selected_provider_alias_from_config(merry_config, preferences)?;
    let preference_reasoning_effort = selected_provider
        .as_deref()
        .and_then(|provider| preferences.reasoning_effort_for_model(provider, model.as_str()))
        .cloned();
    let model_disallows_reasoning = resolved_card
        .and_then(|resolved| resolved.card.reasoning.as_ref())
        .is_some_and(|reasoning| !reasoning.supported);
    let reasoning_effort = match preference_reasoning_effort {
        Some(effort) => Some(effort),
        None if model_disallows_reasoning => None,
        None => {
            let provider_reasoning_effort = merry_config
                .zip(selected_provider.as_deref())
                .map(|(config, provider)| config.effective_provider_reasoning_effort(provider))
                .transpose()?
                .flatten();
            provider_reasoning_effort.or(main_reasoning_effort(merry_config)?)
        }
    };
    Ok(GenerationConfig::default().with_reasoning_effort(reasoning_effort))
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
