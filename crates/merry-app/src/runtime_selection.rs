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
    provider_management::{load_cached_provider_model_card, load_cached_provider_model_card_async},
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

/// Explicit overrides layered above `config.toml` and persisted preferences
/// when resolving a configured provider selection.
#[derive(Debug, Clone, Default)]
pub struct ConfigProviderOverrides<'a> {
    pub env_alias: Option<&'a str>,
    pub cli_alias: Option<&'a str>,
    pub model: Option<ModelName>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub service_tier: Option<(&'a str, &'a str)>,
}

/// Resolved provider bundle, generation settings, and context-window metadata
/// from `MerryConfig` and optional `TuiPreferences`, shared by CLI and TUI.
pub struct ResolvedConfigProviderSelection {
    pub provider_alias: String,
    pub bundle: RuntimeProviderBundle,
    pub generation: GenerationConfig,
    pub context_window_tokens: Option<NonZeroU64>,
    pub catalog_context_window: Option<CatalogContextWindowHint>,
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

    let overrides = ConfigProviderOverrides {
        env_alias,
        cli_alias: cli_provider.as_ref().map(ProviderAlias::as_str),
        model: cli_model.or_else(|| env_provider.model().cloned()),
        reasoning_effort: cli_reasoning_effort.or_else(|| env_provider.reasoning_effort().cloned()),
        service_tier: cli_service_tier
            .map(|raw| ("--service-tier", raw))
            .or_else(|| {
                env_provider
                    .service_tier()
                    .map(|raw| (ENV_SERVICE_TIER, raw))
            }),
    };
    let resolved = resolve_config_provider_selection(
        config,
        preferences,
        &overrides,
        model_cards,
        paths,
        &siwc_pool,
        map_usage_error,
    )?;

    let context_window_tokens = env_provider
        .context_window_tokens()
        .or(resolved.context_window_tokens);
    let automatic_compaction = automatic_compaction_with_preferences(Some(config), preferences)?;
    let max_parallel_tool_calls =
        max_parallel_tool_calls_with_preferences(Some(config), preferences)?;
    let subagents = subagents_with_preferences(Some(config), preferences, true)?;

    Ok(ResolvedRuntimeSelection {
        bundle: resolved.bundle,
        generation: resolved.generation,
        context_window_tokens,
        catalog_context_window: resolved.catalog_context_window,
        automatic_compaction,
        history_retention,
        max_parallel_tool_calls,
        subagents,
        permission_preferences,
        denied_secret_paths,
        siwc_pool,
    })
}

/// Resolves the active provider, primary and role models, generation config,
/// retry policy, and model-card metadata from `config` and optional
/// `preferences` as the single source of truth for both CLI and TUI.
pub fn resolve_config_provider_selection(
    config: &MerryConfig,
    preferences: Option<&TuiPreferences>,
    overrides: &ConfigProviderOverrides<'_>,
    model_cards: Option<&ModelCardRegistry>,
    paths: Option<&XdgPaths>,
    siwc_pool: &SiwcStorePool,
    map_usage_error: fn(String) -> CliError,
) -> Result<ResolvedConfigProviderSelection, CliError> {
    let configured_retry_policy = config
        .provider_retry_policy()
        .map_err(|error| map_usage_error(error.to_string()))?;
    let retry_policy = Some(effective_retry_policy_with_preferences(
        configured_retry_policy,
        preferences,
    ));

    let selected_alias = select_provider_alias(
        config,
        preferences,
        overrides.env_alias,
        overrides.cli_alias,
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
    let model = if let Some(model) = overrides.model.clone() {
        model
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
    let explicit_reasoning_effort = overrides.reasoning_effort.clone().or_else(|| {
        preferences
            .and_then(|prefs| prefs.reasoning_effort_for_model(&selected_alias, model.as_str()))
            .cloned()
    });
    let fallback_reasoning_effort = config
        .effective_provider_reasoning_effort(&selected_alias)
        .map_err(|error| map_usage_error(error.to_string()))?;
    let reasoning_effort = resolve_generation_reasoning_effort(
        explicit_reasoning_effort,
        fallback_reasoning_effort,
        window_meta.resolved_card.as_ref(),
        window_meta.provider_card.as_ref(),
    );

    let (tier_loc, effective_tier) = if let Some((loc, raw)) = overrides.service_tier {
        (loc, Some(raw))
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
    let structured_output_override = window_meta
        .resolved_card
        .as_ref()
        .and_then(|resolved| resolved.card.supports_structured_output)
        .or_else(|| {
            window_meta
                .provider_card
                .as_ref()
                .and_then(|card| card.supports_structured_output)
        });
    let primary_provider = model_provider(
        effective_provider,
        structured_output_override,
        siwc_pool,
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
        siwc_pool,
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
        siwc_pool,
        map_usage_error,
    )?;

    let generation = GenerationConfig::default().with_reasoning_effort(reasoning_effort);
    Ok(ResolvedConfigProviderSelection {
        provider_alias: selected_alias,
        bundle: RuntimeProviderBundle {
            primary,
            context_compaction,
            approval_review,
            retry_policy,
        },
        generation,
        context_window_tokens: window_meta.context_window_tokens,
        catalog_context_window: window_meta.catalog_context_window,
    })
}

/// Async variant of [`resolve_config_provider_selection`] running disk-backed
/// model-card and secret-file lookups on Tokio's blocking pool.
pub async fn resolve_config_provider_selection_async(
    config: MerryConfig,
    preferences: Option<TuiPreferences>,
    model_cards: Option<Arc<ModelCardRegistry>>,
    paths: Option<XdgPaths>,
    siwc_pool: SiwcStorePool,
    map_usage_error: fn(String) -> CliError,
) -> Result<ResolvedConfigProviderSelection, CliError> {
    tokio::task::spawn_blocking(move || {
        resolve_config_provider_selection(
            &config,
            preferences.as_ref(),
            &ConfigProviderOverrides::default(),
            model_cards.as_deref(),
            paths.as_ref(),
            &siwc_pool,
            map_usage_error,
        )
    })
    .await
    .map_err(unexpected)?
}

/// Resolves the effective primary reasoning effort, honoring explicit
/// overrides while suppressing inherited provider defaults for non-thinking
/// models declared in model cards.
#[must_use]
pub fn resolve_generation_reasoning_effort(
    explicit_reasoning_effort: Option<ReasoningEffort>,
    fallback_reasoning_effort: Option<ReasoningEffort>,
    resolved_card: Option<&crate::model_cards::ResolvedModelCard>,
    provider_card: Option<&merry::providers::ModelCard>,
) -> Option<ReasoningEffort> {
    let model_disallows_reasoning = resolved_card
        .and_then(|resolved| resolved.card.reasoning.as_ref())
        .or_else(|| provider_card.and_then(|card| card.reasoning.as_ref()))
        .is_some_and(|reasoning| !reasoning.supported);
    match explicit_reasoning_effort {
        Some(effort) => Some(effort),
        None if model_disallows_reasoning => None,
        None => fallback_reasoning_effort,
    }
}

/// Asynchronously resolves the merged model card for `(alias, model)` under a
/// configured [`MerryConfig`].
pub async fn resolve_model_card_for_config_async(
    registry: &ModelCardRegistry,
    xdg_paths: Option<&XdgPaths>,
    merry_config: &MerryConfig,
    alias: &str,
    model: &str,
) -> Option<crate::model_cards::ResolvedModelCard> {
    let provider_card = match xdg_paths {
        Some(paths) => load_cached_provider_model_card_async(paths, alias, model).await,
        None => None,
    };
    let effective = merry_config.provider_by_alias(alias).ok();
    let (provider_kind, base_url) = match effective.as_ref() {
        Some(eff) => (Some(eff.kind()), eff.base_url()),
        None => (
            merry_config
                .provider_profile(alias)
                .ok()
                .map(|profile| profile.kind()),
            None,
        ),
    };
    registry
        .resolve_async(
            model,
            ModelCardLookupContext {
                provider_kind,
                base_url,
                provider_card: provider_card.as_ref(),
            },
        )
        .await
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

/// Selects the active provider alias following the canonical precedence order:
/// `CLI flag > MERRY_PROVIDER env > TUI preferences > [providers.default] > sole configured provider`.
pub fn select_provider_alias(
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

/// Loads persisted `tui-preferences.toml`.
pub async fn load_tui_preferences(paths: &XdgPaths) -> Result<TuiPreferences, CliError> {
    TuiPreferencesStore::new(paths.tui_preferences_file())
        .load()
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
