mod cache;

use cache::now_unix_ms;
pub use cache::{load_cached_provider_model_card, load_cached_provider_model_card_async};

use crate::{
    cli_error::{CliError, usage_error},
    config::{
        ChatGptPlanSettingPatch, ConfigError, ConfiguredProviderKind, ConfiguredProviderProfile,
        ManagedProviderDefinition, ManagedProviderStore, ManagedProviderStoreError, MerryConfig,
        ProviderAlias, SecretString, XdgPaths, parse_provider_tier, provider_tier_spec,
    },
    provider_config::{SiwcStorePool, materialized_provider_from_config},
};
use merry::providers::{
    AnthropicProvider, AnthropicProviderConfig, ModelCatalog, ModelCatalogError,
    ModelCatalogProvider, ModelName, OpenAiProtocol, OpenAiProvider, OpenAiProviderConfig,
    ProviderHeaders, ReasoningEffort,
};
use std::{fmt, io, path::PathBuf, sync::Arc, time::Duration};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub struct ProviderDraft {
    display_name: String,
    alias: ProviderAlias,
    kind: ConfiguredProviderKind,
    protocol: Option<OpenAiProtocol>,
    base_url: String,
    api_key: Option<SecretString>,
    reasoning_effort: Option<ReasoningEffort>,
    tier: Option<&'static str>,
    default_model: ModelName,
}

pub struct ProviderDiscoveryDraft {
    alias: ProviderAlias,
    original_alias: Option<ProviderAlias>,
    kind: ConfiguredProviderKind,
    protocol: Option<OpenAiProtocol>,
    base_url: String,
    api_key: Option<SecretString>,
}

impl ProviderDiscoveryDraft {
    pub fn new(
        alias: ProviderAlias,
        original_alias: Option<ProviderAlias>,
        kind: ConfiguredProviderKind,
        protocol: Option<OpenAiProtocol>,
        base_url: &str,
        api_key: Option<&str>,
    ) -> Result<Self, ProviderManagementError> {
        match (kind, protocol) {
            (ConfiguredProviderKind::OpenAiCompatible, Some(protocol)) => {
                OpenAiProviderConfig::new("provider-discovery-validation-key")
                    .map_err(provider_adapter_error)?
                    .with_protocol(protocol)
                    .map_err(provider_adapter_error)?
                    .with_base_url(base_url)
                    .map_err(provider_adapter_error)?;
            }
            (ConfiguredProviderKind::OpenAiCompatible, None) => {
                return Err(ProviderManagementError::Invalid(
                    "OpenAI-compatible providers must select Responses or Chat Completions"
                        .to_owned(),
                ));
            }
            (ConfiguredProviderKind::Anthropic, None) => {
                AnthropicProviderConfig::new("provider-discovery-validation-key")
                    .map_err(provider_adapter_error)?
                    .with_base_url(base_url)
                    .map_err(provider_adapter_error)?;
            }
            (ConfiguredProviderKind::Anthropic, Some(_)) => {
                return Err(ProviderManagementError::Invalid(
                    "Anthropic providers use the Messages protocol".to_owned(),
                ));
            }
            (ConfiguredProviderKind::Gemini, None) => {
                #[cfg(feature = "gemini")]
                merry::providers::GeminiProviderConfig::new("provider-discovery-validation-key")
                    .map_err(provider_adapter_error)?
                    .with_base_url(base_url)
                    .map_err(provider_adapter_error)?;
                #[cfg(not(feature = "gemini"))]
                return Err(ProviderManagementError::Invalid(
                    "Gemini provider requires building Merry with the `gemini` feature".to_owned(),
                ));
            }
            (ConfiguredProviderKind::Gemini, Some(_)) => {
                return Err(ProviderManagementError::Invalid(
                    "Gemini providers use the GenerateContent protocol".to_owned(),
                ));
            }
            (ConfiguredProviderKind::ChatGptPlan, _) => {
                return Err(ProviderManagementError::Invalid(
                    "ChatGPT plan providers do not use API-key model discovery drafts".to_owned(),
                ));
            }
        }
        let api_key = api_key
            .map(|value| SecretString::new("provider API key", value))
            .transpose()?;
        if api_key.is_none() && original_alias.is_none() {
            return Err(ProviderManagementError::Invalid(
                "enter an API key before discovering models for a new provider".to_owned(),
            ));
        }
        Ok(Self {
            alias,
            original_alias,
            kind,
            protocol,
            base_url: base_url.to_owned(),
            api_key,
        })
    }

    pub fn alias(&self) -> &ProviderAlias {
        &self.alias
    }
}

impl fmt::Debug for ProviderDiscoveryDraft {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderDiscoveryDraft")
            .field("alias", &self.alias)
            .field("original_alias", &self.original_alias)
            .field("kind", &self.kind)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                &if self.api_key.is_some() {
                    "<redacted>"
                } else {
                    "<retained>"
                },
            )
            .finish()
    }
}

impl ProviderDraft {
    pub fn new(
        display_name: &str,
        alias: ProviderAlias,
        kind: ConfiguredProviderKind,
        protocol: Option<OpenAiProtocol>,
        base_url: &str,
        api_key: &str,
        default_model: ModelName,
    ) -> Result<Self, ProviderManagementError> {
        Self::for_update(
            display_name,
            alias,
            kind,
            protocol,
            base_url,
            Some(api_key),
            default_model,
        )
    }

    pub fn for_update(
        display_name: &str,
        alias: ProviderAlias,
        kind: ConfiguredProviderKind,
        protocol: Option<OpenAiProtocol>,
        base_url: &str,
        api_key: Option<&str>,
        default_model: ModelName,
    ) -> Result<Self, ProviderManagementError> {
        let _ = ManagedProviderDefinition::with_reasoning_effort(
            alias.clone(),
            display_name,
            default_model.clone(),
            kind,
            protocol,
            base_url,
            None,
        )?;
        Ok(Self {
            display_name: display_name.to_owned(),
            alias,
            kind,
            protocol,
            base_url: base_url.to_owned(),
            api_key: api_key
                .map(|value| SecretString::new("provider API key", value))
                .transpose()?,
            reasoning_effort: None,
            tier: None,
            default_model,
        })
    }

    #[cfg(test)]
    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<ReasoningEffort>) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }

    pub fn with_tier(mut self, tier: Option<&str>) -> Result<Self, ProviderManagementError> {
        let param = provider_tier_spec(self.kind, self.protocol).param_name;
        self.tier = tier
            .map(|v| {
                parse_provider_tier(
                    &format!("providers.{}.{param}", self.alias.as_str()),
                    self.kind,
                    self.protocol,
                    v,
                )
            })
            .transpose()?;
        Ok(self)
    }

    pub fn with_reasoning_effort_text(
        mut self,
        value: &str,
    ) -> Result<Self, ProviderManagementError> {
        let value = value.trim();
        self.reasoning_effort = if value.is_empty() {
            None
        } else {
            Some(ReasoningEffort::new(value).map_err(|error| {
                ProviderManagementError::Invalid(format!(
                    "provider reasoning effort is invalid: {error}"
                ))
            })?)
        };
        Ok(self)
    }

    pub fn alias(&self) -> &ProviderAlias {
        &self.alias
    }

    pub fn reasoning_effort(&self) -> Option<&ReasoningEffort> {
        self.reasoning_effort.as_ref()
    }
}

impl fmt::Debug for ProviderDraft {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderDraft")
            .field("display_name", &self.display_name)
            .field("alias", &self.alias)
            .field("kind", &self.kind)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                &if self.api_key.is_some() {
                    "<redacted>"
                } else {
                    "<unchanged>"
                },
            )
            .field("default_model", &self.default_model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("tier", &self.tier)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditableProviderProfile {
    pub alias: ProviderAlias,
    pub display_name: String,
    pub kind: ConfiguredProviderKind,
    pub protocol: Option<OpenAiProtocol>,
    pub base_url: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub tier: Option<&'static str>,
    pub default_model: Option<ModelName>,
}

#[derive(Clone)]
pub struct ProviderManagementService {
    paths: XdgPaths,
    managed_store: ManagedProviderStore,
    config: Option<MerryConfig>,
    siwc_pool: SiwcStorePool,
}

/// Cached model catalog together with the timestamp when it was fetched.
#[derive(Debug, Clone)]
pub struct CachedModelCatalog {
    pub catalog: ModelCatalog,
    pub fetched_at_unix_ms: u128,
}

impl CachedModelCatalog {
    /// Returns `true` when the cache timestamp is within `max_age` of now.
    pub fn is_fresh(&self, max_age: Duration) -> bool {
        now_unix_ms().saturating_sub(self.fetched_at_unix_ms) <= max_age.as_millis()
    }
}

impl ProviderManagementService {
    pub fn new(paths: XdgPaths) -> Result<Self, ProviderManagementError> {
        let config = MerryConfig::load_optional(&paths)?;
        let managed_store = ManagedProviderStore::new(&paths);
        Ok(Self {
            paths,
            managed_store,
            config,
            siwc_pool: SiwcStorePool::new(),
        })
    }

    /// Returns the XDG paths associated with this provider management service.
    pub fn paths(&self) -> &XdgPaths {
        &self.paths
    }

    /// Reloads `config.toml` and `providers.toml` from disk.
    pub fn reload(&mut self) -> Result<(), ProviderManagementError> {
        self.config = MerryConfig::load_optional(&self.paths)?;
        Ok(())
    }

    /// Returns the shared process-scoped SIWC store pool.
    pub fn siwc_pool(&self) -> &SiwcStorePool {
        &self.siwc_pool
    }

    pub fn config(&self) -> Option<&MerryConfig> {
        self.config.as_ref()
    }

    pub fn profiles(&self) -> Result<Vec<ConfiguredProviderProfile>, ProviderManagementError> {
        let Some(config) = self.config.as_ref() else {
            return Ok(Vec::new());
        };
        config
            .provider_aliases()
            .into_iter()
            .map(|alias| config.provider_profile(&alias).map_err(Into::into))
            .collect()
    }

    pub fn editable_provider(
        &self,
        alias: &ProviderAlias,
    ) -> Result<EditableProviderProfile, ProviderManagementError> {
        let config = self.config.as_ref().ok_or_else(|| {
            ProviderManagementError::Invalid("no providers are configured".to_owned())
        })?;
        let profile = config.provider_profile(alias.as_str())?;
        let saved = config.provider_by_alias(alias.as_str())?;
        let kind = saved.kind();
        let protocol = saved.protocol();
        let base_url = effective_base_url(kind, saved.base_url().map(str::to_owned));
        let default_model = profile.default_model().cloned();
        if kind != ConfiguredProviderKind::ChatGptPlan && default_model.is_none() {
            return Err(ProviderManagementError::Invalid(format!(
                "managed provider {:?} has no default model",
                alias.as_str()
            )));
        }
        Ok(EditableProviderProfile {
            alias: alias.clone(),
            display_name: profile.display_name().to_owned(),
            kind,
            protocol,
            base_url,
            reasoning_effort: profile.reasoning_effort().cloned(),
            tier: profile.tier(),
            default_model,
        })
    }

    pub async fn save_provider(
        &mut self,
        draft: ProviderDraft,
    ) -> Result<(), ProviderManagementError> {
        if let Some(config) = self.config.as_ref()
            && config.provider_profile(draft.alias().as_str()).is_ok()
        {
            return Err(ProviderManagementError::Invalid(format!(
                "provider alias {:?} already exists; choose another provider name",
                draft.alias().as_str()
            )));
        }
        let ProviderDraft {
            display_name,
            alias,
            kind,
            protocol,
            base_url,
            api_key,
            reasoning_effort,
            tier,
            default_model,
        } = draft;
        let api_key = api_key.ok_or_else(|| {
            ProviderManagementError::Invalid("new managed providers require an API key".to_owned())
        })?;
        let definition = ManagedProviderDefinition::with_reasoning_effort(
            alias,
            &display_name,
            default_model,
            kind,
            protocol,
            &base_url,
            reasoning_effort,
        )?
        .with_tier(tier)?;
        self.managed_store
            .upsert(definition, api_key.expose())
            .await?;
        self.config = MerryConfig::load_optional(&self.paths)?;
        Ok(())
    }

    pub async fn update_provider(
        &mut self,
        original_alias: &ProviderAlias,
        draft: ProviderDraft,
    ) -> Result<(), ProviderManagementError> {
        let _profile = self
            .config
            .as_ref()
            .ok_or_else(|| {
                ProviderManagementError::Invalid("no providers are configured".to_owned())
            })?
            .provider_profile(original_alias.as_str())?;
        if draft.alias() != original_alias {
            return Err(ProviderManagementError::Invalid(
                "provider config alias is a stable ID and cannot be renamed".to_owned(),
            ));
        }
        let ProviderDraft {
            display_name,
            alias,
            kind,
            protocol,
            base_url,
            api_key,
            reasoning_effort,
            tier,
            default_model,
        } = draft;
        let definition = ManagedProviderDefinition::with_reasoning_effort(
            alias,
            &display_name,
            default_model,
            kind,
            protocol,
            &base_url,
            reasoning_effort,
        )?
        .with_tier(tier)?;
        self.managed_store
            .update(
                original_alias,
                definition,
                api_key.as_ref().map(SecretString::expose),
            )
            .await?;
        self.config = MerryConfig::load_optional(&self.paths)?;
        Ok(())
    }

    pub async fn patch_chatgpt_plan_setting(
        &mut self,
        alias: &ProviderAlias,
        patch: ChatGptPlanSettingPatch,
    ) -> Result<(), ProviderManagementError> {
        self.managed_store
            .patch_chatgpt_plan_setting(alias, patch)
            .await?;
        self.config = MerryConfig::load_optional(&self.paths)?;
        Ok(())
    }

    pub async fn delete_provider(
        &mut self,
        alias: &ProviderAlias,
    ) -> Result<(), ProviderManagementError> {
        let config = self.config.as_ref().ok_or_else(|| {
            ProviderManagementError::Invalid("no providers are configured".to_owned())
        })?;
        let _profile = config.provider_profile(alias.as_str())?;
        #[cfg(feature = "chatgpt-siwc")]
        let siwc_cleanup_dir = match config.provider_by_alias(alias.as_str()) {
            Ok(crate::config::EffectiveProviderConfig::ChatGptPlan(target)) => {
                let shared = config.provider_aliases().into_iter().any(|other| {
                    other != alias.as_str()
                        && matches!(
                            config.provider_by_alias(&other),
                            Ok(crate::config::EffectiveProviderConfig::ChatGptPlan(ref other_cfg))
                                if other_cfg.providers_dir == target.providers_dir
                        )
                });
                (!shared).then_some(target.providers_dir)
            }
            _ => None,
        };
        self.managed_store.delete(alias).await?;
        self.config = MerryConfig::load_optional(&self.paths)?;
        let cache_path = self.model_cache_path(alias);
        let _ = tokio::fs::remove_file(&cache_path).await;
        #[cfg(feature = "chatgpt-siwc")]
        if let Some(providers_dir) = siwc_cleanup_dir
            && let Ok(store) = self.siwc_pool.get_or_create(&providers_dir)
        {
            let _ = store.logout(false, false, &CancellationToken::new()).await;
        }
        Ok(())
    }

    pub async fn discover_and_cache(
        &self,
        alias: &ProviderAlias,
        cancellation_token: CancellationToken,
    ) -> Result<ModelCatalog, ProviderManagementError> {
        let config = self.config.as_ref().ok_or_else(|| {
            ProviderManagementError::Invalid("no providers are configured".to_owned())
        })?;
        let provider =
            materialized_provider_from_config(config, alias.as_str(), &self.siwc_pool, usage_error)
                .map_err(|error| ProviderManagementError::Invalid(cli_error_message(error)))?;
        if provider.profile.alias() != alias || provider.inference.name().as_str() != alias.as_str()
        {
            return Err(ProviderManagementError::Invalid(
                "materialized provider handles do not match the requested alias".to_owned(),
            ));
        }
        self.discover_and_cache_with(alias, provider.model_catalog, cancellation_token)
            .await
    }

    pub async fn discover_from_draft(
        &self,
        draft: ProviderDiscoveryDraft,
        cancellation_token: CancellationToken,
    ) -> Result<ModelCatalog, ProviderManagementError> {
        let api_key = match draft.api_key.as_ref() {
            Some(api_key) => api_key.expose().to_owned(),
            None => {
                self.resolve_retained_api_key(draft.original_alias.as_ref().ok_or_else(|| {
                    ProviderManagementError::Invalid(
                        "model discovery requires an API key".to_owned(),
                    )
                })?)?
            }
        };
        let retained_headers = draft
            .original_alias
            .as_ref()
            .and_then(|alias| {
                self.resolve_retained_headers(alias, draft.kind, &draft.base_url)
                    .transpose()
            })
            .transpose()?;
        let provider: Arc<dyn ModelCatalogProvider> = match draft.kind {
            ConfiguredProviderKind::OpenAiCompatible => {
                let protocol = draft.protocol.ok_or_else(|| {
                    ProviderManagementError::Invalid(
                        "OpenAI-compatible providers must select a protocol".to_owned(),
                    )
                })?;
                let mut config = OpenAiProviderConfig::new(&api_key)
                    .map_err(provider_adapter_error)?
                    .with_protocol(protocol)
                    .map_err(provider_adapter_error)?
                    .with_provider_name(draft.alias.as_str())
                    .map_err(provider_adapter_error)?
                    .with_base_url(&draft.base_url)
                    .map_err(provider_adapter_error)?;
                if let Some(headers) = retained_headers {
                    config = config
                        .with_headers(headers)
                        .map_err(provider_adapter_error)?;
                }
                Arc::new(OpenAiProvider::new(config).map_err(provider_adapter_error)?)
            }
            ConfiguredProviderKind::Anthropic => {
                let mut config = AnthropicProviderConfig::new(&api_key)
                    .map_err(provider_adapter_error)?
                    .with_provider_name(draft.alias.as_str())
                    .map_err(provider_adapter_error)?
                    .with_base_url(&draft.base_url)
                    .map_err(provider_adapter_error)?;
                if let Some(headers) = retained_headers {
                    config = config.with_headers(headers);
                }
                Arc::new(AnthropicProvider::new(config).map_err(provider_adapter_error)?)
            }
            ConfiguredProviderKind::Gemini => {
                #[cfg(feature = "gemini")]
                {
                    let mut config = merry::providers::GeminiProviderConfig::new(&api_key)
                        .map_err(provider_adapter_error)?
                        .with_provider_name(draft.alias.as_str())
                        .map_err(provider_adapter_error)?
                        .with_base_url(&draft.base_url)
                        .map_err(provider_adapter_error)?;
                    if let Some(headers) = retained_headers {
                        config = config.with_headers(headers);
                    }
                    Arc::new(
                        merry::providers::GeminiProvider::new(config)
                            .map_err(provider_adapter_error)?,
                    )
                }
                #[cfg(not(feature = "gemini"))]
                return Err(ProviderManagementError::Invalid(
                    "Gemini provider requires building Merry with the `gemini` feature".to_owned(),
                ));
            }
            ConfiguredProviderKind::ChatGptPlan => {
                return Err(ProviderManagementError::Invalid(
                    "ChatGPT plan providers do not use API-key model discovery drafts".to_owned(),
                ));
            }
        };
        provider
            .list_models(cancellation_token)
            .await
            .map_err(Into::into)
    }

    pub fn copy_retained_api_key(
        &self,
        original_alias: &ProviderAlias,
    ) -> Result<String, ProviderManagementError> {
        self.resolve_retained_api_key(original_alias)
    }

    fn resolve_retained_api_key(
        &self,
        original_alias: &ProviderAlias,
    ) -> Result<String, ProviderManagementError> {
        let config = self.config.as_ref().ok_or_else(|| {
            ProviderManagementError::Invalid("no providers are configured".to_owned())
        })?;
        let _profile = config.provider_profile(original_alias.as_str())?;
        config
            .provider_by_alias(original_alias.as_str())?
            .resolve_api_key()
            .ok_or_else(|| {
                ProviderManagementError::Invalid(
                    "ChatGPT plan providers do not store an API key".to_owned(),
                )
            })?
            .map_err(Into::into)
    }

    fn resolve_retained_headers(
        &self,
        original_alias: &ProviderAlias,
        draft_kind: ConfiguredProviderKind,
        draft_base_url: &str,
    ) -> Result<Option<ProviderHeaders>, ProviderManagementError> {
        let Some(config) = self.config.as_ref() else {
            return Ok(None);
        };
        if !config
            .provider_aliases()
            .iter()
            .any(|alias| alias == original_alias.as_str())
        {
            return Ok(None);
        }
        let saved = config.provider_by_alias(original_alias.as_str())?;
        if saved.kind() != draft_kind {
            return Ok(None);
        }
        let Some(headers) = saved.headers().filter(|h| !h.is_empty()) else {
            return Ok(None);
        };
        let saved_base_url = effective_base_url(draft_kind, saved.base_url().map(str::to_owned));
        Ok(
            (saved_base_url.trim_end_matches('/') == draft_base_url.trim_end_matches('/'))
                .then(|| headers.clone()),
        )
    }

    async fn discover_and_cache_with(
        &self,
        alias: &ProviderAlias,
        provider: Arc<dyn ModelCatalogProvider>,
        cancellation_token: CancellationToken,
    ) -> Result<ModelCatalog, ProviderManagementError> {
        let catalog = provider.list_models(cancellation_token).await?;
        self.save_model_cache(alias, &catalog).await?;
        Ok(catalog)
    }
}

fn cli_error_message(error: CliError) -> String {
    match error {
        CliError::Usage(message) | CliError::Unexpected(message) => message,
        CliError::BrokenPipe => "provider construction stopped by a broken pipe".to_owned(),
    }
}

fn provider_adapter_error(error: impl fmt::Display) -> ProviderManagementError {
    ProviderManagementError::Invalid(error.to_string())
}

fn effective_base_url(kind: ConfiguredProviderKind, base_url: Option<String>) -> String {
    base_url.unwrap_or_else(|| default_base_url(kind).to_owned())
}

fn default_base_url(kind: ConfiguredProviderKind) -> &'static str {
    match kind {
        ConfiguredProviderKind::OpenAiCompatible | ConfiguredProviderKind::ChatGptPlan => {
            "https://api.openai.com/v1"
        }
        ConfiguredProviderKind::Anthropic => "https://api.anthropic.com",
        ConfiguredProviderKind::Gemini => "https://generativelanguage.googleapis.com",
    }
}

#[derive(Debug, Error)]
pub enum ProviderManagementError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    ManagedStore(#[from] ManagedProviderStoreError),
    #[error(transparent)]
    Catalog(#[from] ModelCatalogError),
    #[error("failed to {operation} provider management file {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to serialize model cache: {0}")]
    CacheSerialize(#[from] serde_json::Error),
    #[error("invalid provider management request: {0}")]
    Invalid(String),
}

#[cfg(test)]
mod tests;
