//! Unified runtime configuration resolution shared by headless CLI surfaces.
//!
//! Combines `config.toml`, managed `providers.toml`, persisted user preferences
//! (`tui-preferences.toml`), `MERRY_*` environment variables, and explicit CLI
//! override flags under one deterministic precedence order:
//! `defaults < config.toml < preferences < MERRY_* env < CLI flags`.

use crate::{
    cli_error::{CliError, unexpected},
    coding::RuntimeRoleProviderConfig,
    config::{
        EnvProviderConfig, MerryConfig, ProviderAlias, SubagentsConfig, XdgPaths,
        env_provider::{
            ENV_API_KEY, ENV_API_KEY_FILE, ENV_BASE_URL, ENV_MODEL, ENV_PROVIDER, ENV_SERVICE_TIER,
            EnvProviderTarget,
        },
    },
    model_cards::{ModelCardLookupContext, ModelCardRegistry},
    preferences::{
        CompactionStrategy, RoleModelOverride, TuiPermissionPreferences, TuiPreferences,
        TuiPreferencesStore,
    },
    provider_config::{
        RuntimePrimaryProviderConfig, RuntimeProviderBundle, SiwcStorePool, model_provider,
    },
    provider_management::load_cached_provider_model_card,
    runtime_config::{automatic_compaction_config, history_retention_config, subagents_config},
};
use merry::coding::{CatalogContextWindowHint, RuntimeModelRole};
use merry::providers::{GenerationConfig, ModelName, ReasoningEffort};
use merry::{CompactionConfig, HistoryRetention};
use std::{
    num::{NonZeroU64, NonZeroUsize},
    path::PathBuf,
    sync::Arc,
};

/// Shared overrides for provider, model, reasoning effort, and service tier
/// on headless commands (`merry run`, `merry cmd`).
#[derive(Debug, Clone, Default)]
pub struct ProviderOverrideArgs {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
}

/// Fully resolved runtime setup for a headless command invocation.
pub struct ResolvedRuntimeSelection {
    pub bundle: RuntimeProviderBundle,
    pub generation: GenerationConfig,
    pub context_window_tokens: Option<NonZeroU64>,
    pub catalog_context_window: Option<CatalogContextWindowHint>,
    pub automatic_compaction: CompactionConfig,
    pub history_retention: HistoryRetention,
    pub max_parallel_tool_calls: Option<NonZeroUsize>,
    pub subagents: SubagentsConfig,
    pub permission_preferences: TuiPermissionPreferences,
    pub denied_secret_paths: Vec<PathBuf>,
    pub siwc_pool: SiwcStorePool,
}

/// Resolves provider, model, generation settings, role models, compaction,
/// subagents, parallel tool limit, and permission preferences from all layers.
pub fn resolve_runtime_selection(
    merry_config: Option<&MerryConfig>,
    preferences: Option<&TuiPreferences>,
    env_provider: &EnvProviderConfig,
    cli_overrides: &ProviderOverrideArgs,
    model_cards: Option<&ModelCardRegistry>,
    paths: Option<&XdgPaths>,
    map_usage_error: fn(String) -> CliError,
) -> Result<ResolvedRuntimeSelection, CliError> {
    let cli_provider = cli_overrides
        .provider
        .as_deref()
        .map(|value| {
            ProviderAlias::new(value)
                .map_err(|error| map_usage_error(format!("--provider: {error}")))
        })
        .transpose()?;
    let cli_model = cli_overrides
        .model
        .as_deref()
        .map(|value| {
            ModelName::new(value).map_err(|error| map_usage_error(format!("--model: {error}")))
        })
        .transpose()?;
    let cli_reasoning_effort = cli_overrides
        .reasoning_effort
        .as_deref()
        .map(|value| {
            ReasoningEffort::new(value)
                .map_err(|error| map_usage_error(format!("--reasoning-effort: {error}")))
        })
        .transpose()?;
    let cli_service_tier = cli_overrides.service_tier.as_deref();

    let permission_preferences = preferences
        .map(|prefs| prefs.permissions.clone())
        .unwrap_or_default();
    let history_retention = history_retention_config(merry_config).map_err(unexpected)?;
    let configured_retry_policy = merry_config
        .map(MerryConfig::provider_retry_policy)
        .transpose()
        .map_err(|error| map_usage_error(error.to_string()))?
        .flatten();
    let retry_policy = Some(effective_retry_policy_with_preferences(
        configured_retry_policy,
        preferences,
    ));
    let denied_secret_paths = env_provider.denied_secret_paths();
    let siwc_pool = SiwcStorePool::new();

    let env_alias = match env_provider.target() {
        EnvProviderTarget::Inline(inline) => {
            if cli_provider.is_some() {
                return Err(map_usage_error(format!(
                    "--provider cannot be combined with inline environment provider variables ({ENV_API_KEY}, {ENV_API_KEY_FILE}, {ENV_BASE_URL}, ...)"
                )));
            }
            let model = cli_model
                .or_else(|| env_provider.model().cloned())
                .ok_or_else(|| {
                    map_usage_error(format!(
                        "{ENV_MODEL} or --model is required when configuring a provider via environment variables"
                    ))
                })?;
            let reasoning_effort =
                cli_reasoning_effort.or_else(|| env_provider.reasoning_effort().cloned());
            let effective_provider = match cli_service_tier {
                Some(raw) => inline
                    .effective_provider()
                    .clone()
                    .with_tier("--service-tier", Some(raw))
                    .map_err(|error| map_usage_error(error.to_string()))?,
                None => inline.effective_provider().clone(),
            };
            let resolved_card = model_cards.and_then(|registry| {
                registry.resolve(
                    model.as_str(),
                    ModelCardLookupContext {
                        provider_kind: Some(effective_provider.kind()),
                        base_url: effective_provider.base_url(),
                        provider_card: None,
                    },
                )
            });
            let catalog_context_window = resolved_card
                .as_ref()
                .and_then(|resolved| resolved.catalog_window_hint());
            let structured_output_override = resolved_card
                .as_ref()
                .and_then(|resolved| resolved.card.supports_structured_output);
            let provider = model_provider(
                effective_provider,
                structured_output_override,
                &siwc_pool,
                map_usage_error,
            )?;
            let generation = GenerationConfig::default().with_reasoning_effort(reasoning_effort);
            let automatic_compaction =
                automatic_compaction_with_preferences(merry_config, preferences)?;
            let max_parallel_tool_calls =
                max_parallel_tool_calls_with_preferences(merry_config, preferences)?;
            let subagents = subagents_with_preferences(merry_config, preferences, false)?;
            let context_window_tokens = env_provider.context_window_tokens();
            return Ok(ResolvedRuntimeSelection {
                bundle: RuntimeProviderBundle {
                    primary: RuntimePrimaryProviderConfig { provider, model },
                    context_compaction: None,
                    approval_review: None,
                    retry_policy,
                },
                generation,
                context_window_tokens,
                catalog_context_window,
                automatic_compaction,
                history_retention,
                max_parallel_tool_calls,
                subagents,
                permission_preferences,
                denied_secret_paths,
                siwc_pool,
            });
        }
        EnvProviderTarget::Named(alias) => Some(alias.as_str()),
        EnvProviderTarget::Inherit => None,
    };

    let Some(config) = merry_config else {
        return Err(map_usage_error(format!(
            "No Merry provider is configured. Configure a provider in Merry Settings, add one to $XDG_DATA_HOME/merry/providers/providers.toml, or set {ENV_API_KEY} and {ENV_MODEL}."
        )));
    };

    let selected_alias = select_provider_alias(
        config,
        preferences,
        env_alias,
        cli_provider.as_ref().map(ProviderAlias::as_str),
        map_usage_error,
    )?;
    let profile = config
        .provider_profile(&selected_alias)
        .map_err(|error| map_usage_error(error.to_string()))?;
    let effective_provider = config
        .provider_by_alias(&selected_alias)
        .map_err(|error| map_usage_error(error.to_string()))?;

    let configured_default = config
        .configured_default_provider()
        .map_err(|error| map_usage_error(error.to_string()))?;
    let model = if let Some(model) = cli_model {
        model
    } else if let Some(model) = env_provider.model() {
        model.clone()
    } else if let Some(model) =
        preferences.and_then(|prefs| prefs.model_for_provider(&selected_alias))
    {
        ModelName::new(model).map_err(|error| map_usage_error(error.to_string()))?
    } else if let Some(default) = configured_default
        .as_ref()
        .filter(|default| default.alias == selected_alias)
    {
        ModelName::new(&default.model).map_err(|error| map_usage_error(error.to_string()))?
    } else if let Some(default_model) = profile.default_model() {
        default_model.clone()
    } else {
        return Err(map_usage_error(format!(
            "provider {selected_alias:?} has no selected or default model; pass --model or set {ENV_MODEL}"
        )));
    };

    let window_meta = resolve_model_window_metadata(
        &selected_alias,
        &effective_provider,
        model.as_str(),
        preferences,
        model_cards,
        paths,
    );
    let provider_card = window_meta.provider_card;
    let resolved_card = window_meta.resolved_card;
    let catalog_context_window = window_meta.catalog_context_window;
    let model_disallows_reasoning = resolved_card
        .as_ref()
        .and_then(|resolved| resolved.card.reasoning.as_ref())
        .or_else(|| {
            provider_card
                .as_ref()
                .and_then(|card| card.reasoning.as_ref())
        })
        .is_some_and(|reasoning| !reasoning.supported);

    let explicit_reasoning_effort = cli_reasoning_effort
        .or_else(|| env_provider.reasoning_effort().cloned())
        .or_else(|| {
            preferences
                .and_then(|prefs| prefs.reasoning_effort_for_model(&selected_alias, model.as_str()))
                .cloned()
        });
    let reasoning_effort = match explicit_reasoning_effort {
        Some(effort) => Some(effort),
        None if model_disallows_reasoning => None,
        None => config
            .effective_provider_reasoning_effort(&selected_alias)
            .map_err(|error| map_usage_error(error.to_string()))?,
    };

    let (tier_loc, effective_tier) = if let Some(raw) = cli_service_tier {
        ("--service-tier", Some(raw))
    } else if let Some(raw) = env_provider.service_tier() {
        (ENV_SERVICE_TIER, Some(raw))
    } else {
        let pref = preferences.and_then(|prefs| {
            prefs.tier_for_provider(&selected_alias, profile.kind(), profile.protocol())
        });
        let fallback = config
            .effective_provider_tier(&selected_alias)
            .map_err(|error| map_usage_error(error.to_string()))?;
        ("providers.default", pref.or(fallback))
    };

    let effective_provider = effective_provider
        .with_tier(tier_loc, effective_tier)
        .map_err(|error| map_usage_error(error.to_string()))?;
    let structured_output_override = resolved_card
        .as_ref()
        .and_then(|resolved| resolved.card.supports_structured_output)
        .or_else(|| {
            provider_card
                .as_ref()
                .and_then(|card| card.supports_structured_output)
        });
    let primary_provider = model_provider(
        effective_provider,
        structured_output_override,
        &siwc_pool,
        map_usage_error,
    )?;
    let primary = RuntimePrimaryProviderConfig {
        provider: Arc::clone(&primary_provider),
        model: model.clone(),
    };

    let runtime_models = config
        .runtime_models()
        .map_err(|error| map_usage_error(error.to_string()))?;
    let context_compaction = resolve_role_provider(
        RuntimeModelRole::ContextCompaction,
        config,
        &primary,
        preferences.and_then(|prefs| prefs.context_compaction_model.as_ref()),
        runtime_models
            .context_compaction
            .as_ref()
            .map(|m| (m.provider.as_str(), m.model.as_str())),
        &siwc_pool,
        map_usage_error,
    )?;
    let approval_review = resolve_role_provider(
        RuntimeModelRole::ApprovalReview,
        config,
        &primary,
        preferences.and_then(|prefs| prefs.approval_review_model.as_ref()),
        runtime_models
            .approval_review
            .as_ref()
            .map(|m| (m.provider.as_str(), m.model.as_str())),
        &siwc_pool,
        map_usage_error,
    )?;

    let generation = GenerationConfig::default().with_reasoning_effort(reasoning_effort);
    let context_window_tokens = env_provider
        .context_window_tokens()
        .or(window_meta.context_window_tokens);
    let automatic_compaction = automatic_compaction_with_preferences(Some(config), preferences)?;
    let max_parallel_tool_calls =
        max_parallel_tool_calls_with_preferences(Some(config), preferences)?;
    let subagents = subagents_with_preferences(Some(config), preferences, true)?;

    Ok(ResolvedRuntimeSelection {
        bundle: RuntimeProviderBundle {
            primary,
            context_compaction,
            approval_review,
            retry_policy,
        },
        generation,
        context_window_tokens,
        catalog_context_window,
        automatic_compaction,
        history_retention,
        max_parallel_tool_calls,
        subagents,
        permission_preferences,
        denied_secret_paths,
        siwc_pool,
    })
}

/// Resolved model-card and preference context-window metadata for one
/// `(provider_alias, model)` pair, shared by primary and subagent override
/// model resolution.
pub(crate) struct ResolvedModelWindowMetadata {
    pub(crate) provider_card: Option<merry::providers::ModelCard>,
    pub(crate) resolved_card: Option<crate::model_cards::ResolvedModelCard>,
    pub(crate) context_window_tokens: Option<NonZeroU64>,
    pub(crate) catalog_context_window: Option<CatalogContextWindowHint>,
}

pub(crate) fn resolve_model_window_metadata(
    provider_alias: &str,
    effective_provider: &crate::config::EffectiveProviderConfig,
    model: &str,
    preferences: Option<&TuiPreferences>,
    model_cards: Option<&ModelCardRegistry>,
    paths: Option<&XdgPaths>,
) -> ResolvedModelWindowMetadata {
    let provider_card =
        paths.and_then(|xdg| load_cached_provider_model_card(xdg, provider_alias, model));
    let resolved_card = model_cards.and_then(|registry| {
        registry.resolve(
            model,
            ModelCardLookupContext {
                provider_kind: Some(effective_provider.kind()),
                base_url: effective_provider.base_url(),
                provider_card: provider_card.as_ref(),
            },
        )
    });
    let catalog_context_window = resolved_card
        .as_ref()
        .and_then(|resolved| resolved.catalog_window_hint())
        .or_else(|| {
            provider_card
                .as_ref()
                .and_then(|card| card.effective_context_window())
                .map(CatalogContextWindowHint::ProviderCatalog)
        });
    let context_window_tokens =
        context_window_tokens_with_preferences(preferences, Some(provider_alias), Some(model));
    ResolvedModelWindowMetadata {
        provider_card,
        resolved_card,
        context_window_tokens,
        catalog_context_window,
    }
}

/// Resolves the concrete retry policy for a configured profile and optional TUI
/// preferences, always falling back to
/// [`merry::providers::ModelRetryPolicy::coding_agent_default`] rather than a
/// disabled policy when `config.toml` omits `[providers.retry]`.
#[must_use]
pub fn effective_retry_policy_with_preferences(
    configured: Option<merry::providers::ModelRetryPolicy>,
    preferences: Option<&TuiPreferences>,
) -> merry::providers::ModelRetryPolicy {
    let base = configured.unwrap_or_else(merry::providers::ModelRetryPolicy::coding_agent_default);
    match preferences.and_then(|prefs| prefs.wait_on_quota_exhausted) {
        Some(wait_on_quota) => base.with_quota_wait_enabled(wait_on_quota),
        None => base,
    }
}

fn select_provider_alias(
    config: &MerryConfig,
    preferences: Option<&TuiPreferences>,
    env_alias: Option<&str>,
    cli_alias: Option<&str>,
    map_usage_error: fn(String) -> CliError,
) -> Result<String, CliError> {
    if let Some(alias) = cli_alias {
        return Ok(alias.to_owned());
    }
    if let Some(alias) = env_alias {
        return Ok(alias.to_owned());
    }
    if let Some(alias) = preferences.and_then(|prefs| prefs.provider.as_deref())
        && config.provider_profile(alias).is_ok()
    {
        return Ok(alias.to_owned());
    }
    if let Some(default) = config
        .configured_default_provider()
        .map_err(|error| map_usage_error(error.to_string()))?
    {
        return Ok(default.alias);
    }
    let aliases = config.provider_aliases();
    match aliases.as_slice() {
        [sole] => Ok(sole.clone()),
        [] => Err(map_usage_error(format!(
            "No Merry provider is configured. Add a provider in Merry Settings ($XDG_DATA_HOME/merry/providers/providers.toml) or set {ENV_API_KEY} and {ENV_MODEL}."
        ))),
        many => Err(map_usage_error(format!(
            "No active provider is selected. Available providers: {}. Pass --provider <alias>, set {ENV_PROVIDER}, select one in Merry Settings, or configure [providers.default] in config.toml.",
            many.join(", ")
        ))),
    }
}

fn resolve_role_provider(
    role: RuntimeModelRole,
    config: &MerryConfig,
    primary: &RuntimePrimaryProviderConfig,
    pref_override: Option<&RoleModelOverride>,
    config_role: Option<(&str, &str)>,
    siwc_pool: &SiwcStorePool,
    map_usage_error: fn(String) -> CliError,
) -> Result<Option<RuntimeRoleProviderConfig>, CliError> {
    let pref_binding = pref_override.and_then(|binding| {
        let provider = binding.provider.as_deref()?;
        let model = binding.model.as_deref()?;
        config
            .provider_profile(provider)
            .is_ok()
            .then_some((provider, model))
    });
    let reasoning_effort = pref_override.and_then(|binding| binding.reasoning_effort.clone());

    if let Some((provider_alias, model)) = pref_binding.or(config_role) {
        let effective = config
            .provider_by_alias(provider_alias)
            .map_err(|error| map_usage_error(error.to_string()))?;
        let provider = model_provider(effective, None, siwc_pool, map_usage_error)?;
        let model = ModelName::new(model).map_err(|error| map_usage_error(error.to_string()))?;
        let role_cfg = RuntimeRoleProviderConfig::new(role, provider, model)
            .map_err(|error| map_usage_error(error.to_string()))?
            .with_reasoning_effort(reasoning_effort);
        return Ok(Some(role_cfg));
    }

    if let Some(effort) = reasoning_effort {
        let role_cfg = RuntimeRoleProviderConfig::new(
            role,
            Arc::clone(&primary.provider),
            primary.model.clone(),
        )
        .map_err(|error| map_usage_error(error.to_string()))?
        .with_reasoning_effort(Some(effort));
        return Ok(Some(role_cfg));
    }

    Ok(None)
}

/// Loads persisted `tui-preferences.toml` using the configured default provider
/// and provider default models for V1–V3 preference migration.
pub async fn load_tui_preferences(
    merry_config: Option<&MerryConfig>,
    paths: &XdgPaths,
) -> Result<TuiPreferences, CliError> {
    let default_provider = merry_config
        .map(MerryConfig::configured_default_provider)
        .transpose()
        .map_err(unexpected)?
        .flatten();
    let default_provider_alias = default_provider
        .as_ref()
        .map(|provider| provider.alias.as_str());
    TuiPreferencesStore::new(paths.tui_preferences_file())
        .load_with_defaults(default_provider_alias, |alias| {
            if let Some(default) = default_provider.as_ref()
                && default.alias == alias
            {
                return Some(default.model.clone());
            }
            merry_config
                .and_then(|cfg| cfg.provider_profile(alias).ok())
                .and_then(|profile| profile.default_model().map(|m| m.as_str().to_owned()))
        })
        .await
        .map_err(unexpected)
}

/// Resolves the per-model context-window override from persisted preferences.
pub fn context_window_tokens_with_preferences(
    preferences: Option<&TuiPreferences>,
    provider: Option<&str>,
    model: Option<&str>,
) -> Option<NonZeroU64> {
    let (prefs, provider, model) = (preferences?, provider?, model?);
    prefs.context_window_for_model(provider, model)
}

/// Merges automatic-compaction settings from `config.toml` and `tui-preferences.toml`.
pub fn automatic_compaction_with_preferences(
    merry_config: Option<&MerryConfig>,
    preferences: Option<&TuiPreferences>,
) -> Result<CompactionConfig, CliError> {
    let inherited = automatic_compaction_config(merry_config).map_err(unexpected)?;
    let Some(preferences) = preferences else {
        return Ok(inherited);
    };
    let mut policy = match preferences.compaction_strategy {
        None | Some(CompactionStrategy::Balanced) => inherited.policy(),
        Some(CompactionStrategy::Compact) => inherited
            .policy()
            .with_retained_model_turns(3)
            .map_err(unexpected)?,
        Some(CompactionStrategy::PreserveDetail) => inherited
            .policy()
            .with_retained_model_turns(7)
            .map_err(unexpected)?,
    };
    if let Some(turns) = preferences.retained_model_turns {
        policy = policy
            .with_retained_model_turns(turns)
            .map_err(unexpected)?;
    }
    let enabled = preferences
        .auto_compaction_enabled
        .unwrap_or_else(|| inherited.is_enabled());
    let compaction = if enabled {
        CompactionConfig::enabled(policy)
    } else {
        CompactionConfig::disabled()
    };
    Ok(compaction.with_reasoning_effort(inherited.reasoning_effort().cloned()))
}

/// Merges `max_parallel_tool_calls` from `config.toml` and `tui-preferences.toml`.
pub fn max_parallel_tool_calls_with_preferences(
    merry_config: Option<&MerryConfig>,
    preferences: Option<&TuiPreferences>,
) -> Result<Option<NonZeroUsize>, CliError> {
    Ok(preferences
        .and_then(|prefs| prefs.max_parallel_tool_calls)
        .and_then(NonZeroUsize::new)
        .or(merry_config
            .map(MerryConfig::max_parallel_tool_calls)
            .transpose()
            .map_err(unexpected)?
            .flatten()))
}

/// Merges subagent settings from `config.toml` and `tui-preferences.toml`.
pub fn subagents_with_preferences(
    merry_config: Option<&MerryConfig>,
    preferences: Option<&TuiPreferences>,
    apply_provider_role_overrides: bool,
) -> Result<SubagentsConfig, CliError> {
    let mut subagents = subagents_config(merry_config).map_err(unexpected)?;
    let Some(preferences) = preferences else {
        return Ok(subagents);
    };
    subagents = subagents
        .with_overrides(
            preferences.subagents_enabled,
            preferences.subagent_max_threads,
            preferences.subagent_limit_behavior.map(Into::into),
        )
        .map_err(unexpected)?;
    if apply_provider_role_overrides {
        subagents
            .apply_tui_overrides(
                preferences
                    .subagent_default_model
                    .as_ref()
                    .and_then(|binding| binding.provider.as_deref()),
                preferences
                    .subagent_default_model
                    .as_ref()
                    .and_then(|binding| binding.model.as_deref()),
                preferences
                    .subagent_default_model
                    .as_ref()
                    .and_then(|binding| binding.reasoning_effort.clone()),
                &preferences.subagent_roles,
            )
            .map_err(unexpected)?;
    }
    Ok(subagents)
}

#[cfg(test)]
mod tests;
