use crate::cli_error::CliError;
use crate::coding::{CodingSubagentsConfig, RuntimeRoleProviderConfig};
use crate::config::{
    ConfiguredProviderProfile, EffectiveProviderConfig, EffectiveSubagentRoleConfig, MerryConfig,
    SubagentsConfig, XdgPaths, load_project_subagent_roles,
};
use crate::model_cards::ModelCardRegistry;
use crate::preferences::TuiPreferences;
use crate::runtime_selection::resolve_model_window_metadata;
use merry::profiles::{
    SubagentDefaultOverride, SubagentModelOverride, SubagentRoleCatalog, SubagentRoleOverlay,
    load_workspace_prompt_file,
};
use merry::providers::{
    AnthropicProvider, AnthropicProviderConfig, ModelCard, ModelCatalogProvider, OpenAiProvider,
    OpenAiProviderConfig,
};
use merry::providers::{ModelName, ModelProvider, ModelRetryPolicy};
use std::{collections::BTreeMap, num::NonZeroU64, path::Path, sync::Arc};

#[cfg(feature = "chatgpt-siwc")]
type SiwcStoreMap = BTreeMap<std::path::PathBuf, Arc<crate::chatgpt_siwc::ChatGptSiwcStore>>;

/// Process-scoped cache of [`crate::chatgpt_siwc::ChatGptSiwcStore`] keyed by `providers_dir`.
#[derive(Clone, Default)]
pub struct SiwcStorePool {
    #[cfg(feature = "chatgpt-siwc")]
    stores: Arc<std::sync::Mutex<SiwcStoreMap>>,
}

impl std::fmt::Debug for SiwcStorePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiwcStorePool").finish_non_exhaustive()
    }
}

impl SiwcStorePool {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub fn get_or_create(
        &self,
        providers_dir: &Path,
    ) -> Result<Arc<crate::chatgpt_siwc::ChatGptSiwcStore>, merry::providers::siwc::SiwcError> {
        let mut guard = self
            .stores
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.get(providers_dir) {
            return Ok(Arc::clone(existing));
        }
        let store = Arc::new(crate::chatgpt_siwc::ChatGptSiwcStore::new(
            crate::chatgpt_siwc::SiwcStorePaths::from_providers_dir(providers_dir),
        )?);
        guard.insert(providers_dir.to_path_buf(), Arc::clone(&store));
        Ok(store)
    }
}

pub fn model_provider(
    provider: EffectiveProviderConfig,
    model_card: Option<&ModelCard>,
    siwc_pool: &SiwcStorePool,
    map_usage_error: fn(String) -> CliError,
) -> Result<Arc<dyn ModelProvider>, CliError> {
    provider_handles(provider, model_card, siwc_pool, map_usage_error)
        .map(|handles| handles.inference)
}

pub fn materialized_provider_from_config(
    merry_config: &MerryConfig,
    alias: &str,
    siwc_pool: &SiwcStorePool,
    map_usage_error: fn(String) -> CliError,
) -> Result<MaterializedProvider, CliError> {
    let profile = merry_config
        .provider_profile(alias)
        .map_err(|error| map_usage_error(error.to_string()))?;
    let provider = merry_config
        .provider_by_alias(alias)
        .map_err(|error| map_usage_error(error.to_string()))?;
    let handles = provider_handles(provider, None, siwc_pool, map_usage_error)?;
    Ok(MaterializedProvider {
        profile,
        inference: handles.inference,
        model_catalog: handles.model_catalog,
    })
}

fn wrap_handles<P: ModelProvider + ModelCatalogProvider + 'static>(p: P) -> ProviderHandles {
    let provider = Arc::new(p);
    ProviderHandles {
        inference: provider.clone(),
        model_catalog: provider,
    }
}

macro_rules! apply_common_app_provider {
    ($provider:expr, $base_url:expr, $files_api:expr, $card:expr, $err:expr) => {{
        let mut p = $provider;
        if let Some(base_url) = $base_url {
            p = p.with_base_url(base_url).map_err(|e| $err(&e))?;
        }
        if let Some(enabled) = $files_api {
            p = p.with_files_api_enabled(enabled);
        }
        if let Some(card) = $card {
            p = p.with_model_card(card);
        }
        p
    }};
}

fn build_openai_provider_config(
    config: crate::config::EffectiveOpenAiProviderConfig,
    model_card: Option<&ModelCard>,
    map_usage_error: fn(String) -> CliError,
) -> Result<OpenAiProviderConfig, CliError> {
    let err = |e: &dyn std::fmt::Display| map_usage_error(e.to_string());
    let api_key = config.resolve_api_key().map_err(|e| err(&e))?;
    let provider = OpenAiProviderConfig::new(&api_key)
        .map_err(|e| err(&e))?
        .with_protocol(config.protocol)
        .map_err(|e| err(&e))?
        .with_service_tier(config.service_tier)
        .map_err(|e| err(&e))?
        .with_headers(config.headers)
        .map_err(|e| err(&e))?
        .with_extra_body(config.extra_body)
        .map_err(|e| err(&e))?
        .with_provider_name(&config.alias)
        .map_err(|e| err(&e))?;
    Ok(apply_common_app_provider!(
        provider,
        config.base_url.as_deref(),
        config.files_api_enabled,
        model_card,
        err
    ))
}

fn build_anthropic_provider_config(
    config: crate::config::EffectiveAnthropicProviderConfig,
    model_card: Option<&ModelCard>,
    map_usage_error: fn(String) -> CliError,
) -> Result<AnthropicProviderConfig, CliError> {
    let err = |e: &dyn std::fmt::Display| map_usage_error(e.to_string());
    let api_key = config.resolve_api_key().map_err(|e| err(&e))?;
    let mut provider = AnthropicProviderConfig::new(&api_key)
        .map_err(|e| err(&e))?
        .with_speed(config.speed)
        .with_headers(config.headers)
        .with_extra_body(config.extra_body)
        .with_provider_name(&config.alias)
        .map_err(|e| err(&e))?;
    if let Some(version) = config.api_version.as_deref() {
        provider = provider.with_api_version(version).map_err(|e| err(&e))?;
    }
    if let Some(limit) = config.default_max_output_tokens {
        let limit = NonZeroU64::new(limit).ok_or_else(|| {
            map_usage_error(format!(
                "providers.{}.default_max_output_tokens must be greater than zero",
                config.alias
            ))
        })?;
        provider = provider.with_default_max_output_tokens(limit);
    }
    Ok(apply_common_app_provider!(
        provider,
        config.base_url.as_deref(),
        config.files_api_enabled,
        model_card,
        err
    ))
}

#[cfg(feature = "gemini")]
fn build_gemini_provider_config(
    config: crate::config::EffectiveGeminiProviderConfig,
    model_card: Option<&ModelCard>,
    map_usage_error: fn(String) -> CliError,
) -> Result<merry::providers::GeminiProviderConfig, CliError> {
    let err = |e: &dyn std::fmt::Display| map_usage_error(e.to_string());
    let api_key = config.resolve_api_key().map_err(|e| err(&e))?;
    let provider = merry::providers::GeminiProviderConfig::new(&api_key)
        .map_err(|e| err(&e))?
        .with_thinking_budget(config.thinking_budget)
        .with_headers(config.headers)
        .with_extra_body(config.extra_body)
        .with_provider_name(&config.alias)
        .map_err(|e| err(&e))?;
    Ok(apply_common_app_provider!(
        provider,
        config.base_url.as_deref(),
        config.files_api_enabled,
        model_card,
        err
    ))
}

fn provider_handles(
    provider: EffectiveProviderConfig,
    model_card: Option<&ModelCard>,
    siwc_pool: &SiwcStorePool,
    map_usage_error: fn(String) -> CliError,
) -> Result<ProviderHandles, CliError> {
    let err = |e: &dyn std::fmt::Display| map_usage_error(e.to_string());
    match provider {
        EffectiveProviderConfig::OpenAiCompatible(config) => {
            let cfg = build_openai_provider_config(config, model_card, map_usage_error)?;
            Ok(wrap_handles(OpenAiProvider::new(cfg).map_err(|e| err(&e))?))
        }
        EffectiveProviderConfig::Anthropic(config) => {
            let cfg = build_anthropic_provider_config(config, model_card, map_usage_error)?;
            Ok(wrap_handles(
                AnthropicProvider::new(cfg).map_err(|e| err(&e))?,
            ))
        }
        EffectiveProviderConfig::Gemini(config) => {
            #[cfg(feature = "gemini")]
            {
                let cfg = build_gemini_provider_config(config, model_card, map_usage_error)?;
                Ok(wrap_handles(
                    merry::providers::GeminiProvider::new(cfg).map_err(|e| err(&e))?,
                ))
            }
            #[cfg(not(feature = "gemini"))]
            {
                let _ = (config, model_card);
                Err(map_usage_error(
                    "Gemini provider requires building Merry with the `gemini` feature".to_owned(),
                ))
            }
        }
        EffectiveProviderConfig::ChatGptPlan(config) => {
            #[cfg(feature = "chatgpt-siwc")]
            {
                let store = siwc_pool
                    .get_or_create(&config.providers_dir)
                    .map_err(|e| err(&e))?;
                let mut cfg = OpenAiProviderConfig::chatgpt_plan(store)
                    .map_err(|e| err(&e))?
                    .with_service_tier(config.service_tier)
                    .map_err(|e| err(&e))?
                    .with_provider_name(&config.alias)
                    .map_err(|e| err(&e))?;
                if let Some(base_url) = config.base_url.as_deref() {
                    cfg = cfg.with_base_url(base_url).map_err(|e| err(&e))?;
                }
                if let Some(card) = model_card {
                    cfg = cfg.with_model_card(card);
                }
                Ok(wrap_handles(OpenAiProvider::new(cfg).map_err(|e| err(&e))?))
            }
            #[cfg(not(feature = "chatgpt-siwc"))]
            {
                let _ = (config, model_card, siwc_pool);
                Err(map_usage_error(
                    "ChatGPT plan provider requires building Merry with the `chatgpt-siwc` feature"
                        .to_owned(),
                ))
            }
        }
    }
}

/// Inputs for [`build_coding_subagents_config`], including optional model-card
/// and preference context used to independently resolve context windows for
/// override models without inheriting the primary model's window.
pub struct CodingSubagentsBuildContext<'a> {
    pub merry_config: Option<&'a MerryConfig>,
    pub subagents: &'a SubagentsConfig,
    pub workspace_root: &'a Path,
    pub workspace_writable: bool,
    pub runtime_controlled: bool,
    pub preferences: Option<&'a TuiPreferences>,
    pub model_cards: Option<&'a ModelCardRegistry>,
    pub paths: Option<&'a XdgPaths>,
    pub siwc_pool: &'a SiwcStorePool,
}

/// Builds a [`CodingSubagentsConfig`] by combining built-in roles, project
/// `.merry/roles/*.toml` files, user `[subagents.default]` / `[subagents.roles.*]`
/// config overrides, and `[subagents.toggle]` flags.
///
/// When `workspace_writable` is `false`, project-local `.merry/roles/*.toml`
/// discovery and workspace-relative `prompt_file` loading are skipped.
pub fn build_coding_subagents_config(
    ctx: CodingSubagentsBuildContext<'_>,
    map_usage_error: fn(String) -> CliError,
) -> Result<CodingSubagentsConfig, CliError> {
    let CodingSubagentsBuildContext {
        merry_config,
        subagents,
        workspace_root,
        workspace_writable,
        runtime_controlled,
        preferences,
        model_cards,
        paths,
        siwc_pool,
    } = ctx;
    let mut provider_cache: BTreeMap<
        (String, String, Option<&'static str>),
        Arc<dyn ModelProvider>,
    > = BTreeMap::new();

    let mut overlay_ctx = SubagentOverlayContext {
        merry_config,
        prompt_file_root: workspace_writable.then_some(workspace_root),
        preferences,
        model_cards,
        paths,
        provider_cache: &mut provider_cache,
        siwc_pool,
        map_usage_error,
    };

    let default_cfg = subagents.default_config();
    let default_model_override = resolve_subagent_model_override(
        &mut overlay_ctx,
        default_cfg.provider.as_deref(),
        default_cfg.model.as_deref(),
    )?;
    let default_override = SubagentDefaultOverride {
        model_override: default_model_override,
        reasoning_effort: default_cfg.reasoning_effort.clone(),
        max_model_turns: default_cfg.max_model_turns,
        timeout_secs: default_cfg.timeout_secs,
        max_total_tokens: default_cfg.max_total_tokens,
    };

    let mut catalog = SubagentRoleCatalog::builtin().with_default_override(default_override);
    let mut limits = subagents.limits();
    let mut highest_turns = limits.max_model_turns();

    // Layer 1: project-local `.merry/roles/*.toml` (trusted workspaces only)
    let project_roles = if workspace_writable {
        load_project_subagent_roles(workspace_root, merry_config)
            .map_err(|error| map_usage_error(error.to_string()))?
    } else {
        BTreeMap::new()
    };
    for (name, role_cfg) in project_roles {
        if let (Some(current), Some(turns)) = (highest_turns, role_cfg.max_model_turns) {
            highest_turns = Some(current.max(turns));
        }
        let overlay = build_role_overlay(&name, &role_cfg, &mut overlay_ctx)?;
        catalog
            .apply_role_overlay(&name, overlay)
            .map_err(|error| map_usage_error(error.to_string()))?;
    }

    // Layer 2: user `[subagents.roles.<name>]` in config.toml (takes precedence)
    for (name, role_cfg) in subagents.roles() {
        if let (Some(current), Some(turns)) = (highest_turns, role_cfg.max_model_turns) {
            highest_turns = Some(current.max(turns));
        }
        let overlay = build_role_overlay(name, role_cfg, &mut overlay_ctx)?;
        catalog
            .apply_role_overlay(name, overlay)
            .map_err(|error| map_usage_error(error.to_string()))?;
    }

    // Layer 3: `[subagents.toggle]`
    catalog
        .apply_toggles(subagents.toggle())
        .map_err(|error| map_usage_error(error.to_string()))?;

    if highest_turns != limits.max_model_turns() {
        limits = limits
            .with_model_turn_bounds(limits.min_model_turns(), highest_turns)
            .map_err(|error| map_usage_error(error.to_string()))?;
    }

    let coding_subagents = if runtime_controlled {
        CodingSubagentsConfig::runtime_controlled(subagents.is_enabled(), limits)
    } else if subagents.is_enabled() {
        CodingSubagentsConfig::enabled(limits)
    } else {
        CodingSubagentsConfig::default()
    };
    Ok(coding_subagents.with_role_catalog(catalog))
}

struct SubagentOverlayContext<'a> {
    merry_config: Option<&'a MerryConfig>,
    prompt_file_root: Option<&'a Path>,
    preferences: Option<&'a TuiPreferences>,
    model_cards: Option<&'a ModelCardRegistry>,
    paths: Option<&'a XdgPaths>,
    provider_cache:
        &'a mut BTreeMap<(String, String, Option<&'static str>), Arc<dyn ModelProvider>>,
    siwc_pool: &'a SiwcStorePool,
    map_usage_error: fn(String) -> CliError,
}

fn build_role_overlay(
    name: &str,
    role_cfg: &EffectiveSubagentRoleConfig,
    ctx: &mut SubagentOverlayContext<'_>,
) -> Result<SubagentRoleOverlay, CliError> {
    let model_override = resolve_subagent_model_override(
        ctx,
        role_cfg.provider.as_deref(),
        role_cfg.model.as_deref(),
    )?;
    let prompt_from_file = match (ctx.prompt_file_root, role_cfg.prompt_file.as_deref()) {
        (Some(root), Some(path)) => Some(
            load_workspace_prompt_file(root, name, path)
                .map_err(|error| (ctx.map_usage_error)(error.to_string()))?,
        ),
        (None, Some(path)) => {
            tracing::warn!(
                event = "subagents.prompt_file.skipped",
                role = %name,
                prompt_file = %path,
                "skipping workspace-relative prompt_file in untrusted workspace"
            );
            None
        }
        (_, None) => None,
    };
    let instructions = match (prompt_from_file, role_cfg.instructions.as_deref()) {
        (Some(file_text), Some(inline)) if !inline.trim().is_empty() => {
            Some(format!("{}\n\n{}", file_text.trim(), inline.trim()))
        }
        (Some(file_text), _) => Some(file_text),
        (None, Some(inline)) => Some(inline.to_owned()),
        (None, None) => None,
    };

    Ok(SubagentRoleOverlay {
        base: role_cfg.base.clone(),
        enabled: role_cfg.enabled,
        description: role_cfg.description.clone(),
        workspace_access: role_cfg.workspace_access,
        model_override,
        reasoning_effort: role_cfg.reasoning_effort.clone(),
        max_model_turns: role_cfg.max_model_turns,
        timeout_secs: role_cfg.timeout_secs,
        max_total_tokens: role_cfg.max_total_tokens,
        allowed_tools: role_cfg.allowed_tools.clone(),
        instructions,
    })
}

fn resolve_subagent_model_override(
    ctx: &mut SubagentOverlayContext<'_>,
    provider_alias: Option<&str>,
    model: Option<&str>,
) -> Result<Option<SubagentModelOverride>, CliError> {
    let Some(model) = model else {
        return Ok(None);
    };
    let map_usage_error = ctx.map_usage_error;
    let merry_config = ctx.merry_config.ok_or_else(|| {
        map_usage_error(
            "Merry XDG provider config is required for subagent model overrides".to_owned(),
        )
    })?;
    let (alias, effective_provider) = match provider_alias {
        Some(alias) => {
            let provider = merry_config
                .provider_by_alias(alias)
                .map_err(|error| map_usage_error(error.to_string()))?;
            (alias.to_owned(), provider)
        }
        None => {
            let default = merry_config
                .default_provider()
                .map_err(|error| map_usage_error(error.to_string()))?;
            let alias = match &default.provider {
                EffectiveProviderConfig::OpenAiCompatible(cfg) => cfg.alias.clone(),
                EffectiveProviderConfig::Anthropic(cfg) => cfg.alias.clone(),
                EffectiveProviderConfig::Gemini(cfg) => cfg.alias.clone(),
                EffectiveProviderConfig::ChatGptPlan(cfg) => cfg.alias.clone(),
            };
            (alias, default.provider)
        }
    };
    let window_meta = resolve_model_window_metadata(
        &alias,
        &effective_provider,
        model,
        ctx.preferences,
        ctx.model_cards,
        ctx.paths,
    );
    let cache_key = (alias, model.to_owned(), effective_provider.tier());
    let provider = if let Some(cached) = ctx.provider_cache.get(&cache_key) {
        Arc::clone(cached)
    } else {
        let card = window_meta
            .resolved_card
            .as_ref()
            .map(|r| &r.card)
            .or(window_meta.provider_card.as_ref());
        let materialized =
            model_provider(effective_provider, card, ctx.siwc_pool, map_usage_error)?;
        ctx.provider_cache
            .insert(cache_key, Arc::clone(&materialized));
        materialized
    };
    Ok(Some(SubagentModelOverride {
        provider,
        model: ModelName::new(model).map_err(|error| map_usage_error(error.to_string()))?,
        context_window_tokens: window_meta.context_window_tokens,
        catalog_context_window: window_meta.catalog_context_window,
    }))
}

pub struct RuntimePrimaryProviderConfig {
    pub provider: Arc<dyn ModelProvider>,
    pub model: ModelName,
}

pub struct RuntimeProviderBundle {
    pub primary: RuntimePrimaryProviderConfig,
    pub context_compaction: Option<RuntimeRoleProviderConfig>,
    pub approval_review: Option<RuntimeRoleProviderConfig>,
    pub retry_policy: Option<ModelRetryPolicy>,
}

pub struct MaterializedProvider {
    pub profile: ConfiguredProviderProfile,
    pub inference: Arc<dyn ModelProvider>,
    pub model_catalog: Arc<dyn ModelCatalogProvider>,
}

struct ProviderHandles {
    inference: Arc<dyn ModelProvider>,
    model_catalog: Arc<dyn ModelCatalogProvider>,
}

#[cfg(test)]
mod subagent_tests;

#[cfg(test)]
mod tests;
