use crate::{
    cli_error::{CliError, usage_error},
    config::{
        ChatGptPlanSettingPatch, ConfigError, ConfiguredProviderKind, ConfiguredProviderProfile,
        EffectiveProviderConfig, ManagedProviderDefinition, ManagedProviderStore,
        ManagedProviderStoreError, MerryConfig, ProviderAlias, SecretString, XdgPaths,
        parse_provider_tier, provider_tier_spec,
    },
    provider_config::{SiwcStorePool, materialized_provider_from_config},
};
use merry::providers::{
    AnthropicProvider, AnthropicProviderConfig, ModelCatalog, ModelCatalogEntry, ModelCatalogError,
    ModelCatalogProvider, ModelName, OpenAiProtocol, OpenAiProvider, OpenAiProviderConfig,
    ProviderHeaders, ReasoningEffort,
};
use serde::{Deserialize, Serialize};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

const MODEL_CACHE_VERSION: u32 = 1;
static CACHE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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
        let (kind, protocol, base_url, allow_missing_model) =
            match config.provider_by_alias(alias.as_str())? {
                EffectiveProviderConfig::OpenAiCompatible(provider) => (
                    ConfiguredProviderKind::OpenAiCompatible,
                    Some(provider.protocol),
                    provider.base_url.unwrap_or_else(|| {
                        default_base_url(ConfiguredProviderKind::OpenAiCompatible).to_owned()
                    }),
                    false,
                ),
                EffectiveProviderConfig::Anthropic(provider) => (
                    ConfiguredProviderKind::Anthropic,
                    None,
                    provider.base_url.unwrap_or_else(|| {
                        default_base_url(ConfiguredProviderKind::Anthropic).to_owned()
                    }),
                    false,
                ),
                EffectiveProviderConfig::ChatGptPlan(provider) => (
                    ConfiguredProviderKind::ChatGptPlan,
                    None,
                    provider
                        .base_url
                        .unwrap_or_else(|| "https://api.openai.com/v1".to_owned()),
                    true,
                ),
            };
        let default_model = profile.default_model().cloned();
        if !allow_missing_model && default_model.is_none() {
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
            Ok(EffectiveProviderConfig::ChatGptPlan(target)) => {
                let shared = config.provider_aliases().into_iter().any(|other| {
                    other != alias.as_str()
                        && matches!(
                            config.provider_by_alias(&other),
                            Ok(EffectiveProviderConfig::ChatGptPlan(ref other_cfg))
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
        match config.provider_by_alias(original_alias.as_str())? {
            EffectiveProviderConfig::OpenAiCompatible(provider) => {
                provider.resolve_api_key().map_err(Into::into)
            }
            EffectiveProviderConfig::Anthropic(provider) => {
                provider.resolve_api_key().map_err(Into::into)
            }
            EffectiveProviderConfig::ChatGptPlan(_) => Err(ProviderManagementError::Invalid(
                "ChatGPT plan providers do not store an API key".to_owned(),
            )),
        }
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
        let (saved_base_url, headers) = match (draft_kind, saved) {
            (
                ConfiguredProviderKind::OpenAiCompatible,
                EffectiveProviderConfig::OpenAiCompatible(provider),
            ) => (
                provider.base_url.unwrap_or_else(|| {
                    default_base_url(ConfiguredProviderKind::OpenAiCompatible).to_owned()
                }),
                provider.headers,
            ),
            (ConfiguredProviderKind::Anthropic, EffectiveProviderConfig::Anthropic(provider)) => (
                provider.base_url.unwrap_or_else(|| {
                    default_base_url(ConfiguredProviderKind::Anthropic).to_owned()
                }),
                provider.headers,
            ),
            _ => return Ok(None),
        };
        if !headers.is_empty()
            && saved_base_url.trim_end_matches('/') == draft_base_url.trim_end_matches('/')
        {
            Ok(Some(headers))
        } else {
            Ok(None)
        }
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

    pub async fn load_model_cache(
        &self,
        alias: &ProviderAlias,
    ) -> Result<Option<ModelCatalog>, ProviderManagementError> {
        Ok(self
            .load_model_cache_entry(alias)
            .await?
            .map(|entry| entry.catalog))
    }

    /// Loads the cached model catalog and its fetch timestamp for `alias`.
    pub async fn load_model_cache_entry(
        &self,
        alias: &ProviderAlias,
    ) -> Result<Option<CachedModelCatalog>, ProviderManagementError> {
        let path = self.model_cache_path(alias);
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(cache_io("read", &path, source)),
        };
        let document = serde_json::from_str::<ModelCacheDocument>(&text).map_err(|source| {
            ProviderManagementError::CacheParse {
                path: path.clone(),
                source,
            }
        })?;
        if document.version != MODEL_CACHE_VERSION {
            return Err(ProviderManagementError::Invalid(format!(
                "model cache version {} is unsupported; expected {MODEL_CACHE_VERSION}",
                document.version
            )));
        }
        let mut models = Vec::with_capacity(document.models.len());
        for model in document.models {
            let id = ModelName::new(&model.id)
                .map_err(|error| ProviderManagementError::Invalid(error.to_string()))?;
            models.push(ModelCatalogEntry::new(id, model.owner.as_deref())?);
        }
        Ok(Some(CachedModelCatalog {
            catalog: ModelCatalog::from_ordered(models),
            fetched_at_unix_ms: document.fetched_at_unix_ms,
        }))
    }

    pub async fn save_model_cache(
        &self,
        alias: &ProviderAlias,
        catalog: &ModelCatalog,
    ) -> Result<(), ProviderManagementError> {
        let directory = self.paths.model_catalog_cache_dir();
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|source| cache_io("create directory for", &directory, source))?;
        let document = ModelCacheDocument {
            version: MODEL_CACHE_VERSION,
            fetched_at_unix_ms: now_unix_ms(),
            models: catalog
                .models()
                .iter()
                .map(|model| ModelCacheEntry {
                    id: model.id().as_str().to_owned(),
                    owner: model.owner().map(str::to_owned),
                })
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&document)?;
        let path = self.model_cache_path(alias);
        let temp_path = directory.join(format!(
            ".{}.json.tmp-{}-{}",
            alias.as_str(),
            std::process::id(),
            CACHE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = tokio::fs::File::create(&temp_path)
            .await
            .map_err(|source| cache_io("create temporary", &temp_path, source))?;
        file.write_all(&bytes)
            .await
            .map_err(|source| cache_io("write temporary", &temp_path, source))?;
        file.write_all(b"\n")
            .await
            .map_err(|source| cache_io("write temporary", &temp_path, source))?;
        file.sync_all()
            .await
            .map_err(|source| cache_io("sync temporary", &temp_path, source))?;
        drop(file);
        if let Err(source) = tokio::fs::rename(&temp_path, &path).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(cache_io("replace", &path, source));
        }
        Ok(())
    }

    fn model_cache_path(&self, alias: &ProviderAlias) -> PathBuf {
        self.paths
            .model_catalog_cache_dir()
            .join(format!("{}.json", alias.as_str()))
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelCacheDocument {
    version: u32,
    fetched_at_unix_ms: u128,
    models: Vec<ModelCacheEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelCacheEntry {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
}

fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn cache_io(operation: &'static str, path: &Path, source: io::Error) -> ProviderManagementError {
    ProviderManagementError::Io {
        operation,
        path: path.to_path_buf(),
        source,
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

fn default_base_url(kind: ConfiguredProviderKind) -> &'static str {
    match kind {
        ConfiguredProviderKind::OpenAiCompatible | ConfiguredProviderKind::ChatGptPlan => {
            "https://api.openai.com/v1"
        }
        ConfiguredProviderKind::Anthropic => "https://api.anthropic.com",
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
    #[error("failed to parse model cache {path}: {source}")]
    CacheParse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to serialize model cache: {0}")]
    CacheSerialize(#[from] serde_json::Error),
    #[error("invalid provider management request: {0}")]
    Invalid(String),
}

#[cfg(test)]
mod tests;
