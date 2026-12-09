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
    preferences::{
        CompactionStrategy, RoleModelOverride, TuiPermissionPreferences, TuiPreferences,
        TuiPreferencesStore,
    },
    provider_config::{
        RuntimePrimaryProviderConfig, RuntimeProviderBundle, SiwcStorePool, model_provider,
    },
    runtime_config::{automatic_compaction_config, history_retention_config, subagents_config},
};
use merry::coding::RuntimeModelRole;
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
    let retry_policy = merry_config
        .map(MerryConfig::provider_retry_policy)
        .transpose()
        .map_err(|error| map_usage_error(error.to_string()))?
        .flatten();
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
            let provider = model_provider(effective_provider, &siwc_pool, map_usage_error)?;
            let generation = GenerationConfig::default().with_reasoning_effort(reasoning_effort);
            let automatic_compaction =
                automatic_compaction_with_preferences(merry_config, preferences)?;
            let max_parallel_tool_calls =
                max_parallel_tool_calls_with_preferences(merry_config, preferences)?;
            let subagents = subagents_with_preferences(merry_config, preferences, false)?;
            let context_window_tokens = match env_provider.context_window_tokens() {
                Some(tokens) => Some(tokens),
                None => context_window_tokens_with_preferences(preferences)?,
            };
            return Ok(ResolvedRuntimeSelection {
                bundle: RuntimeProviderBundle {
                    primary: RuntimePrimaryProviderConfig { provider, model },
                    context_compaction: None,
                    approval_review: None,
                    retry_policy,
                },
                generation,
                context_window_tokens,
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

    let reasoning_effort = cli_reasoning_effort
        .or_else(|| env_provider.reasoning_effort().cloned())
        .or_else(|| {
            preferences
                .and_then(|prefs| prefs.reasoning_effort_for_provider(&selected_alias))
                .cloned()
        })
        .or(config
            .effective_provider_reasoning_effort(&selected_alias)
            .map_err(|error| map_usage_error(error.to_string()))?);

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
    let primary_provider = model_provider(effective_provider, &siwc_pool, map_usage_error)?;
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
    let context_window_tokens = match env_provider.context_window_tokens() {
        Some(tokens) => Some(tokens),
        None => context_window_tokens_with_preferences(preferences)?,
    };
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
        automatic_compaction,
        history_retention,
        max_parallel_tool_calls,
        subagents,
        permission_preferences,
        denied_secret_paths,
        siwc_pool,
    })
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
        let provider = model_provider(effective, siwc_pool, map_usage_error)?;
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
/// alias for legacy preference migration.
pub async fn load_tui_preferences(
    merry_config: Option<&MerryConfig>,
    paths: &XdgPaths,
) -> Result<TuiPreferences, CliError> {
    let default_provider_alias = merry_config
        .map(MerryConfig::configured_default_provider)
        .transpose()
        .map_err(unexpected)?
        .flatten()
        .map(|provider| provider.alias);
    TuiPreferencesStore::new(paths.tui_preferences_file())
        .load_with_default_provider(default_provider_alias.as_deref())
        .await
        .map_err(unexpected)
}

/// Resolves the context-window override from persisted preferences, rejecting
/// explicit zero values.
pub fn context_window_tokens_with_preferences(
    preferences: Option<&TuiPreferences>,
) -> Result<Option<NonZeroU64>, CliError> {
    preferences
        .and_then(|prefs| prefs.context_window_tokens)
        .map(|tokens| {
            NonZeroU64::new(tokens)
                .ok_or_else(|| unexpected("context window preference must be greater than zero"))
        })
        .transpose()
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
mod tests {
    use super::*;
    use crate::{
        cli_error::usage_error,
        config::{
            ConfigError, XdgPaths,
            env_provider::{
                ENV_API_KEY, ENV_API_KEY_FILE, ENV_BASE_URL, ENV_CONTEXT_WINDOW_TOKENS, ENV_MODEL,
                ENV_PROVIDER, ENV_REASONING_EFFORT, ENV_SERVICE_TIER,
            },
        },
    };
    use std::collections::BTreeMap;

    fn env_from(pairs: &[(&str, &str)]) -> EnvProviderConfig {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        EnvProviderConfig::from_lookup(
            std::path::Path::new("/home/alice"),
            Some(std::path::Path::new("/work")),
            |name| Ok::<_, ConfigError>(map.get(name).cloned()),
        )
        .expect("env config should parse")
    }

    fn managed_config(
        user_text: Option<&str>,
        managed_text: &str,
        secrets: &[(&str, &str)],
    ) -> (tempfile::TempDir, MerryConfig) {
        let temp = tempfile::tempdir().expect("tempdir");
        let paths = XdgPaths::from_parts(
            PathBuf::from("/home/alice"),
            Some(temp.path().join("config")),
            Some(temp.path().join("state")),
        )
        .with_data_home(temp.path().join("data"));
        std::fs::create_dir_all(paths.managed_secrets_dir()).expect("secrets dir");
        for (name, value) in secrets {
            std::fs::write(paths.managed_secrets_dir().join(name), value).expect("secret");
        }
        let config =
            MerryConfig::load_with_managed_from_text(user_text, Some(managed_text), &paths)
                .expect("config parses")
                .expect("config exists");
        (temp, config)
    }

    #[test]
    fn resolves_from_tui_preferences_without_providers_default() {
        let (_temp, config) = managed_config(
            None,
            r#"
version = 1

[providers.opencode]
display_name = "OpenCode"
default_model = "deepseek-v4-pro"
type = "openai-compatible"
protocol = "responses"
api_key_file = "secrets/opencode.key"

[providers.claude]
display_name = "Claude"
default_model = "claude-sonnet-4-5"
type = "anthropic"
api_key_file = "secrets/claude.key"
"#,
            &[("opencode.key", "sk-openai\n"), ("claude.key", "sk-ant\n")],
        );
        let mut prefs = TuiPreferences::default();
        prefs.provider = Some("claude".to_owned());
        prefs
            .set_model_and_reasoning_for_provider(
                "claude",
                "claude-opus-4-1",
                ReasoningEffort::new("high").unwrap(),
            )
            .unwrap();
        prefs.context_window_tokens = Some(200_000);
        prefs.approval_review_model = Some(RoleModelOverride {
            provider: Some("opencode".to_owned()),
            model: Some("gpt-review".to_owned()),
            reasoning_effort: Some(ReasoningEffort::new("low").unwrap()),
        });

        let resolved = resolve_runtime_selection(
            Some(&config),
            Some(&prefs),
            &EnvProviderConfig::default(),
            &ProviderOverrideArgs::default(),
            usage_error,
        )
        .expect("selection should resolve from TUI preferences without [providers.default]");

        assert_eq!(resolved.bundle.primary.provider.name().as_str(), "claude");
        assert_eq!(resolved.bundle.primary.model.as_str(), "claude-opus-4-1");
        assert_eq!(
            resolved
                .generation
                .reasoning_effort()
                .map(ReasoningEffort::as_str),
            Some("high")
        );
        assert_eq!(
            resolved.context_window_tokens.map(NonZeroU64::get),
            Some(200_000)
        );
        let review = resolved
            .bundle
            .approval_review
            .expect("approval review role should resolve");
        assert_eq!(review.provider().name().as_str(), "opencode");
        assert_eq!(review.model().as_str(), "gpt-review");
        assert_eq!(
            review.reasoning_effort().map(ReasoningEffort::as_str),
            Some("low")
        );
    }

    #[test]
    fn falls_back_to_sole_managed_provider_when_no_default_or_preference_exists() {
        let (_temp, config) = managed_config(
            None,
            r#"
version = 1

[providers.opencode]
default_model = "deepseek-v4-pro"
type = "openai-compatible"
api_key_file = "secrets/opencode.key"
"#,
            &[("opencode.key", "sk-openai\n")],
        );

        let resolved = resolve_runtime_selection(
            Some(&config),
            None,
            &EnvProviderConfig::default(),
            &ProviderOverrideArgs::default(),
            usage_error,
        )
        .expect("sole managed provider should resolve");

        assert_eq!(resolved.bundle.primary.provider.name().as_str(), "opencode");
        assert_eq!(resolved.bundle.primary.model.as_str(), "deepseek-v4-pro");
    }

    #[test]
    fn inline_env_provider_runs_without_any_disk_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        let secret_file = temp.path().join("api.key");
        std::fs::write(&secret_file, "sk-from-file\n").expect("write secret");
        let secret_path_str = secret_file.to_str().expect("utf8 path");
        let env_cfg = env_from(&[
            (ENV_API_KEY_FILE, secret_path_str),
            (ENV_BASE_URL, "https://api.example.test/v1"),
            (ENV_MODEL, "gpt-4.1-mini"),
            (ENV_REASONING_EFFORT, "medium"),
            (ENV_SERVICE_TIER, "flex"),
            (ENV_CONTEXT_WINDOW_TOKENS, "64000"),
        ]);

        let resolved = resolve_runtime_selection(
            None,
            None,
            &env_cfg,
            &ProviderOverrideArgs::default(),
            usage_error,
        )
        .expect("inline env provider should resolve with zero disk config");

        assert_eq!(resolved.bundle.primary.provider.name().as_str(), "env");
        assert_eq!(resolved.bundle.primary.model.as_str(), "gpt-4.1-mini");
        assert_eq!(
            resolved
                .generation
                .reasoning_effort()
                .map(ReasoningEffort::as_str),
            Some("medium")
        );
        assert_eq!(resolved.bundle.primary.provider.active_tier(), Some("flex"));
        assert_eq!(
            resolved.context_window_tokens.map(NonZeroU64::get),
            Some(64_000)
        );
        assert_eq!(resolved.denied_secret_paths, vec![secret_file]);
    }

    #[test]
    fn cli_flags_beat_env_which_beats_preferences() {
        let (_temp, config) = managed_config(
            None,
            r#"
version = 1

[providers.first]
default_model = "first-model"
type = "openai-compatible"
protocol = "responses"
api_key_file = "secrets/first.key"

[providers.second]
default_model = "second-model"
type = "openai-compatible"
protocol = "responses"
api_key_file = "secrets/second.key"
"#,
            &[("first.key", "sk-1\n"), ("second.key", "sk-2\n")],
        );
        let mut prefs = TuiPreferences::default();
        prefs.provider = Some("first".to_owned());
        let env_cfg = env_from(&[
            (ENV_PROVIDER, "second"),
            (ENV_MODEL, "env-model"),
            (ENV_REASONING_EFFORT, "low"),
        ]);
        let cli_args = ProviderOverrideArgs {
            provider: None,
            model: Some("cli-model".to_owned()),
            reasoning_effort: Some("high".to_owned()),
            service_tier: Some("priority".to_owned()),
        };

        let resolved = resolve_runtime_selection(
            Some(&config),
            Some(&prefs),
            &env_cfg,
            &cli_args,
            usage_error,
        )
        .expect("precedence resolution should succeed");

        assert_eq!(resolved.bundle.primary.provider.name().as_str(), "second");
        assert_eq!(resolved.bundle.primary.model.as_str(), "cli-model");
        assert_eq!(
            resolved
                .generation
                .reasoning_effort()
                .map(ReasoningEffort::as_str),
            Some("high")
        );
        assert_eq!(
            resolved.bundle.primary.provider.active_tier(),
            Some("priority")
        );
    }

    #[test]
    fn cli_provider_conflicts_with_inline_env_provider() {
        let env_cfg = env_from(&[(ENV_API_KEY, "sk-inline"), (ENV_MODEL, "gpt-test")]);
        let err = resolve_runtime_selection(
            None,
            None,
            &env_cfg,
            &ProviderOverrideArgs {
                provider: Some("opencode".to_owned()),
                ..ProviderOverrideArgs::default()
            },
            usage_error,
        )
        .err()
        .expect("--provider + MERRY_API_KEY must fail closed");
        assert!(matches!(err, CliError::Usage(msg) if msg.contains("--provider")));
    }

    #[test]
    fn cli_and_env_service_tier_validate_against_resolved_provider_spec() {
        let (_temp, config) = managed_config(
            None,
            "version = 1\n\
             [providers.claude]\ndefault_model = \"claude-opus-4-6\"\ntype = \"anthropic\"\napi_key_file = \"secrets/c.key\"\n\
             [providers.chat]\ndefault_model = \"gpt-5.4\"\ntype = \"openai-compatible\"\nprotocol = \"chat_completions\"\napi_key_file = \"secrets/o.key\"\n",
            &[("c.key", "sk-ant\n"), ("o.key", "sk-chat\n")],
        );
        let run = |env: &[(&str, &str)], provider: Option<&str>, tier: Option<&str>| {
            resolve_runtime_selection(
                Some(&config),
                None,
                &env_from(env),
                &ProviderOverrideArgs {
                    provider: provider.map(str::to_owned),
                    service_tier: tier.map(str::to_owned),
                    ..ProviderOverrideArgs::default()
                },
                usage_error,
            )
            .map(|r| r.bundle.primary.provider.active_tier())
        };
        assert_eq!(
            run(&[], Some("claude"), Some("fast")).unwrap(),
            Some("fast")
        );
        assert!(run(&[], Some("claude"), Some("ultrafast")).is_err());
        assert_eq!(
            run(
                &[(ENV_PROVIDER, "claude"), (ENV_SERVICE_TIER, "standard")],
                None,
                None
            )
            .unwrap(),
            Some("standard")
        );
        assert!(
            run(
                &[(ENV_PROVIDER, "chat"), (ENV_SERVICE_TIER, "ultrafast")],
                None,
                None
            )
            .is_err()
        );
    }
}
