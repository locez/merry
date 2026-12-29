use super::{
    ConfigError, XdgPaths,
    provider::{
        ConfiguredProviderKind, NamedProviderToml, parse_provider_tier, provider_tier_spec,
        validate_api_key_text, validate_provider_display_name,
    },
    secret_file,
};
use merry::providers::{
    AnthropicProviderConfig, ModelName, OpenAiProtocol, OpenAiProviderConfig, OpenAiServiceTier,
    ReasoningEffort,
};
use serde::{Deserialize, Deserializer, Serialize, de};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use thiserror::Error;

const MAX_PROVIDER_ALIAS_LEN: usize = 64;
const RESERVED_PROVIDER_ALIASES: [&str; 3] = ["default", "managed", "retry"];
const MANAGED_PROVIDER_VERSION: u32 = 1;
static MANAGED_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ProviderAlias(String);

impl ProviderAlias {
    pub fn new(value: &str) -> Result<Self, ConfigError> {
        validate_provider_alias(value)?;
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProviderAlias {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ProviderAlias {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(&value).map_err(de::Error::custom)
    }
}

pub fn derive_provider_alias(
    display_name: &str,
    used: &BTreeSet<String>,
) -> Result<ProviderAlias, ConfigError> {
    let mut base = String::new();
    let mut separator_pending = false;

    for character in display_name.trim().chars() {
        if character.is_ascii_alphanumeric() {
            if separator_pending && !base.is_empty() {
                base.push('-');
            }
            base.push(character.to_ascii_lowercase());
            separator_pending = false;
        } else if !base.is_empty() {
            separator_pending = true;
        }
    }

    if base.is_empty() {
        base.push_str("provider");
    } else if !base.starts_with(|character: char| character.is_ascii_lowercase()) {
        base.insert_str(0, "provider-");
    }
    if RESERVED_PROVIDER_ALIASES.contains(&base.as_str()) {
        return Err(invalid_alias(&base, "is reserved"));
    }

    let mut candidate = base.clone();
    let mut suffix = 2usize;
    while used.contains(&candidate) {
        candidate = format!("{base}-{suffix}");
        suffix = suffix.saturating_add(1);
    }
    ProviderAlias::new(&candidate)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedProvidersToml {
    #[serde(default = "managed_provider_version")]
    version: u32,
    #[serde(default)]
    providers: BTreeMap<String, NamedProviderToml>,
}

impl Default for ManagedProvidersToml {
    fn default() -> Self {
        Self {
            version: MANAGED_PROVIDER_VERSION,
            providers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedProviderDefinition {
    alias: ProviderAlias,
    display_name: String,
    default_model: ModelName,
    kind: ConfiguredProviderKind,
    base_url: String,
    protocol: Option<OpenAiProtocol>,
    reasoning_effort: Option<ReasoningEffort>,
    tier: Option<&'static str>,
}

impl ManagedProviderDefinition {
    #[cfg(test)]
    pub fn new(
        alias: ProviderAlias,
        display_name: &str,
        default_model: ModelName,
        kind: ConfiguredProviderKind,
        protocol: Option<OpenAiProtocol>,
        base_url: &str,
    ) -> Result<Self, ConfigError> {
        Self::with_reasoning_effort(
            alias,
            display_name,
            default_model,
            kind,
            protocol,
            base_url,
            None,
        )
    }

    pub fn with_reasoning_effort(
        alias: ProviderAlias,
        display_name: &str,
        default_model: ModelName,
        kind: ConfiguredProviderKind,
        protocol: Option<OpenAiProtocol>,
        base_url: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<Self, ConfigError> {
        validate_provider_display_name(display_name)?;
        let protocol = match (kind, protocol) {
            (ConfiguredProviderKind::OpenAiCompatible, Some(protocol)) => {
                OpenAiProviderConfig::new("managed-provider-validation-key")
                    .map_err(|error| ConfigError::Invalid(error.to_string()))?
                    .with_base_url(base_url)
                    .map_err(|error| ConfigError::Invalid(error.to_string()))?;
                Some(protocol)
            }
            (ConfiguredProviderKind::OpenAiCompatible, None) => {
                return Err(ConfigError::Invalid(
                    "OpenAI-compatible managed providers must select Responses or Chat Completions"
                        .to_owned(),
                ));
            }
            (ConfiguredProviderKind::Anthropic, None) => {
                AnthropicProviderConfig::new("managed-provider-validation-key")
                    .map_err(|error| ConfigError::Invalid(error.to_string()))?
                    .with_base_url(base_url)
                    .map_err(|error| ConfigError::Invalid(error.to_string()))?;
                None
            }
            (ConfiguredProviderKind::Anthropic, Some(_)) => {
                return Err(ConfigError::Invalid(
                    "Anthropic managed providers use the Messages protocol".to_owned(),
                ));
            }
            (ConfiguredProviderKind::Gemini, None) => {
                #[cfg(feature = "gemini")]
                {
                    merry::providers::GeminiProviderConfig::new("managed-provider-validation-key")
                        .map_err(|error| ConfigError::Invalid(error.to_string()))?
                        .with_base_url(base_url)
                        .map_err(|error| ConfigError::Invalid(error.to_string()))?;
                    None
                }
                #[cfg(not(feature = "gemini"))]
                return Err(ConfigError::Invalid(
                    "Gemini provider requires building Merry with the `gemini` feature".to_owned(),
                ));
            }
            (ConfiguredProviderKind::Gemini, Some(_)) => {
                return Err(ConfigError::Invalid(
                    "Gemini managed providers use the GenerateContent protocol".to_owned(),
                ));
            }
            (ConfiguredProviderKind::ChatGptPlan, _) => {
                return Err(ConfigError::Invalid(
                    "ChatGPT plan providers are not configured as API-key managed providers"
                        .to_owned(),
                ));
            }
        };
        Ok(Self {
            alias,
            display_name: display_name.to_owned(),
            default_model,
            kind,
            base_url: base_url.to_owned(),
            protocol,
            reasoning_effort,
            tier: None,
        })
    }

    pub fn with_tier(mut self, tier: Option<&str>) -> Result<Self, ConfigError> {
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

    fn into_toml(
        self,
        api_key_file: String,
        preserved: PreservedProviderFields,
    ) -> NamedProviderToml {
        let (service_tier, speed) = match (self.kind, self.tier) {
            (ConfiguredProviderKind::Anthropic, s) => (None, s.map(str::to_owned)),
            (ConfiguredProviderKind::OpenAiCompatible | ConfiguredProviderKind::ChatGptPlan, t) => {
                (t.map(str::to_owned), None)
            }
            (ConfiguredProviderKind::Gemini, _) => (None, None),
        };
        NamedProviderToml {
            display_name: Some(self.display_name),
            default_model: Some(self.default_model.as_str().to_owned()),
            reasoning_effort: self
                .reasoning_effort
                .map(|effort| effort.as_str().to_owned()),
            service_tier,
            speed,
            kind: Some(
                match self.kind {
                    ConfiguredProviderKind::OpenAiCompatible => "openai-compatible",
                    ConfiguredProviderKind::Anthropic => "anthropic",
                    ConfiguredProviderKind::Gemini => "gemini",
                    ConfiguredProviderKind::ChatGptPlan => "chatgpt-plan",
                }
                .to_owned(),
            ),
            protocol: self.protocol,
            base_url: Some(self.base_url),
            api_version: preserved.api_version,
            default_max_output_tokens: preserved.default_max_output_tokens,
            thinking_budget: preserved.thinking_budget,
            files_api_enabled: preserved.files_api_enabled,
            api_key_file: Some(api_key_file),
            headers: preserved.headers,
            extra_body: preserved.extra_body,
        }
    }
}

#[derive(Default)]
struct PreservedProviderFields {
    api_version: Option<String>,
    default_max_output_tokens: Option<u64>,
    thinking_budget: Option<u32>,
    files_api_enabled: Option<bool>,
    headers: BTreeMap<String, String>,
    extra_body: BTreeMap<String, toml::Value>,
}

/// Single-field patch for mutable ChatGPT Plan settings in `providers.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatGptPlanSettingPatch {
    DefaultModel(Option<ModelName>),
    ReasoningEffort(Option<ReasoningEffort>),
    ServiceTier(Option<OpenAiServiceTier>),
}

/// Result of upserting a `type = "chatgpt-plan"` entry in `providers.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertChatGptPlanOutcome {
    /// Entry was created or updated on disk.
    Written,
    /// `providers.toml` is read-only (for example declaratively managed by Nix)
    /// and already declares a compatible `chatgpt-plan` entry for the alias.
    ReadOnlyExisting,
}

#[derive(Debug, Clone)]
pub struct ManagedProviderStore {
    providers_file: PathBuf,
    secrets_dir: PathBuf,
    #[cfg(test)]
    fail_registry_replace: bool,
}

impl ManagedProviderStore {
    pub fn new(paths: &XdgPaths) -> Self {
        Self {
            providers_file: paths.managed_providers_file(),
            secrets_dir: paths.managed_secrets_dir(),
            #[cfg(test)]
            fail_registry_replace: false,
        }
    }

    #[cfg(test)]
    fn with_registry_replace_failure_for_test(mut self) -> Self {
        self.fail_registry_replace = true;
        self
    }

    pub async fn upsert(
        &self,
        definition: ManagedProviderDefinition,
        api_key: &str,
    ) -> Result<(), ManagedProviderStoreError> {
        validate_api_key_text("api_key", api_key)?;
        ensure_private_dir(&self.secrets_dir).await?;
        let registry_dir = self.providers_file.parent().ok_or_else(|| {
            ConfigError::Invalid(format!(
                "managed provider path {} has no parent",
                self.providers_file.display()
            ))
        })?;
        ensure_private_dir(registry_dir).await?;

        let mut registry = self.load().await?;
        let alias = definition.alias.as_str().to_owned();
        let secret_name = unique_secret_name(&definition.alias);
        let secret_path = self.secrets_dir.join(&secret_name);
        write_new_private_file(&secret_path, api_key.as_bytes()).await?;
        registry.providers.insert(
            alias,
            definition.into_toml(
                format!("secrets/{secret_name}"),
                PreservedProviderFields::default(),
            ),
        );
        #[cfg(test)]
        if self.fail_registry_replace {
            let _ = tokio::fs::remove_file(&secret_path).await;
            return Err(
                ConfigError::Invalid("injected registry replacement failure".to_owned()).into(),
            );
        }
        let registry_text = toml::to_string_pretty(&registry)?;
        if let Err(error) =
            replace_private_file(&self.providers_file, registry_text.as_bytes()).await
        {
            let _ = tokio::fs::remove_file(&secret_path).await;
            return Err(error);
        }
        self.remove_unreferenced_secrets(&registry).await;
        Ok(())
    }

    pub async fn update(
        &self,
        original_alias: &ProviderAlias,
        definition: ManagedProviderDefinition,
        api_key: Option<&str>,
    ) -> Result<(), ManagedProviderStoreError> {
        if definition.alias != *original_alias {
            return Err(ConfigError::Invalid(
                "managed provider config alias is a stable ID and cannot be renamed".to_owned(),
            )
            .into());
        }
        if let Some(api_key) = api_key {
            validate_api_key_text("api_key", api_key)?;
        }

        let mut registry = self.load().await?;
        let existing = registry
            .providers
            .remove(original_alias.as_str())
            .ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "managed provider {:?} does not exist",
                    original_alias.as_str()
                ))
            })?;
        let mut new_secret_path = None;
        let api_key_file = if let Some(api_key) = api_key {
            ensure_private_dir(&self.secrets_dir).await?;
            let secret_name = unique_secret_name(original_alias);
            let secret_path = self.secrets_dir.join(&secret_name);
            write_new_private_file(&secret_path, api_key.as_bytes()).await?;
            new_secret_path = Some(secret_path);
            format!("secrets/{secret_name}")
        } else {
            existing.api_key_file.ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "managed provider {:?} has no retained API key file",
                    original_alias.as_str()
                ))
            })?
        };
        registry.providers.insert(
            original_alias.as_str().to_owned(),
            definition.into_toml(
                api_key_file,
                PreservedProviderFields {
                    api_version: existing.api_version,
                    default_max_output_tokens: existing.default_max_output_tokens,
                    thinking_budget: existing.thinking_budget,
                    files_api_enabled: existing.files_api_enabled,
                    headers: existing.headers,
                    extra_body: existing.extra_body,
                },
            ),
        );
        #[cfg(test)]
        if self.fail_registry_replace {
            if let Some(path) = new_secret_path.as_ref() {
                let _ = tokio::fs::remove_file(path).await;
            }
            return Err(
                ConfigError::Invalid("injected registry replacement failure".to_owned()).into(),
            );
        }
        let registry_text = toml::to_string_pretty(&registry)?;
        if let Err(error) =
            replace_private_file(&self.providers_file, registry_text.as_bytes()).await
        {
            if let Some(path) = new_secret_path.as_ref() {
                let _ = tokio::fs::remove_file(path).await;
            }
            return Err(error);
        }
        self.remove_unreferenced_secrets(&registry).await;
        Ok(())
    }

    /// Pre-validates that `alias` does not collide with an existing non-`chatgpt-plan`
    /// provider in `providers.toml` before starting an interactive OAuth login.
    pub async fn validate_chatgpt_plan_target(
        &self,
        alias: &ProviderAlias,
    ) -> Result<(), ManagedProviderStoreError> {
        let registry = self.load().await?;
        if let Some(existing_entry) = registry.providers.get(alias.as_str()) {
            let effective_kind = existing_entry.kind.as_deref().unwrap_or(alias.as_str());
            if effective_kind != "chatgpt-plan" {
                return Err(ConfigError::Invalid(format!(
                    "provider alias {:?} already exists with type {:?}; refusing to overwrite with chatgpt-plan",
                    alias.as_str(),
                    effective_kind
                ))
                .into());
            }
        }
        Ok(())
    }

    /// Upserts a `type = "chatgpt-plan"` entry without touching any API-key
    /// providers or secrets.
    ///
    /// - Refuses to overwrite an existing alias whose `type` is not `"chatgpt-plan"`.
    /// - Preserves an existing `default_model`, `base_url`, `reasoning_effort`,
    ///   and `service_tier` when already configured (setting `default_model`
    ///   only on creation or when previously unset).
    /// - When `providers.toml` is read-only (e.g. Nix Home Manager) and already
    ///   declares a compatible `chatgpt-plan` entry, returns
    ///   [`UpsertChatGptPlanOutcome::ReadOnlyExisting`].
    pub async fn upsert_chatgpt_plan(
        &self,
        alias: &ProviderAlias,
        display_name: &str,
        default_model: Option<&ModelName>,
        reasoning_effort: Option<&ReasoningEffort>,
    ) -> Result<UpsertChatGptPlanOutcome, ManagedProviderStoreError> {
        validate_provider_display_name(display_name)?;
        self.validate_chatgpt_plan_target(alias).await?;

        let mut registry = self.load().await?;
        let existing = registry.providers.get(alias.as_str()).cloned();
        let read_only_compatible = existing.is_some();

        let prev = existing.as_ref();
        let merged = NamedProviderToml {
            display_name: prev
                .and_then(|p| p.display_name.clone())
                .or_else(|| Some(display_name.to_owned())),
            default_model: prev
                .and_then(|p| p.default_model.clone())
                .or_else(|| default_model.map(|m| m.as_str().to_owned())),
            reasoning_effort: prev
                .and_then(|p| p.reasoning_effort.clone())
                .or_else(|| reasoning_effort.map(|e| e.as_str().to_owned())),
            service_tier: prev.and_then(|p| p.service_tier.clone()),
            speed: None,
            kind: Some("chatgpt-plan".to_owned()),
            protocol: None,
            base_url: prev.and_then(|p| p.base_url.clone()),
            api_version: None,
            default_max_output_tokens: None,
            thinking_budget: None,
            files_api_enabled: None,
            api_key_file: None,
            headers: BTreeMap::new(),
            extra_body: BTreeMap::new(),
        };

        registry.providers.insert(alias.as_str().to_owned(), merged);
        let registry_dir = self.providers_file.parent().ok_or_else(|| {
            ConfigError::Invalid(format!(
                "managed provider path {} has no parent",
                self.providers_file.display()
            ))
        })?;
        let registry_text = toml::to_string_pretty(&registry)?;
        if let Err(error) = ensure_private_dir(registry_dir).await {
            if read_only_compatible && is_read_only_store_error(&error) {
                return Ok(UpsertChatGptPlanOutcome::ReadOnlyExisting);
            }
            return Err(error);
        }
        match replace_private_file(&self.providers_file, registry_text.as_bytes()).await {
            Ok(()) => Ok(UpsertChatGptPlanOutcome::Written),
            Err(error) if read_only_compatible && is_read_only_store_error(&error) => {
                Ok(UpsertChatGptPlanOutcome::ReadOnlyExisting)
            }
            Err(error) => Err(error),
        }
    }

    /// Patches a single mutable user preference for an existing `type = "chatgpt-plan"`
    /// entry in `providers.toml`, leaving all sibling fields untouched.
    pub async fn patch_chatgpt_plan_setting(
        &self,
        alias: &ProviderAlias,
        patch: ChatGptPlanSettingPatch,
    ) -> Result<(), ManagedProviderStoreError> {
        if let ChatGptPlanSettingPatch::ServiceTier(Some(tier)) = patch {
            parse_provider_tier(
                &format!("providers.{}.service_tier", alias.as_str()),
                ConfiguredProviderKind::ChatGptPlan,
                None,
                tier.as_str(),
            )?;
        }
        let mut registry = self.load().await?;
        let entry = registry.providers.get_mut(alias.as_str()).ok_or_else(|| {
            ConfigError::Invalid(format!(
                "managed provider {:?} does not exist",
                alias.as_str()
            ))
        })?;
        let effective_kind = entry.kind.as_deref().unwrap_or(alias.as_str());
        if effective_kind != "chatgpt-plan" {
            return Err(ConfigError::Invalid(format!(
                "provider {:?} is not a chatgpt-plan provider",
                alias.as_str()
            ))
            .into());
        }
        match patch {
            ChatGptPlanSettingPatch::DefaultModel(model) => {
                entry.default_model = model.map(|model| model.as_str().to_owned());
            }
            ChatGptPlanSettingPatch::ReasoningEffort(effort) => {
                entry.reasoning_effort = effort.map(|effort| effort.as_str().to_owned());
            }
            ChatGptPlanSettingPatch::ServiceTier(tier) => {
                entry.service_tier = tier.map(|tier| tier.as_str().to_owned());
            }
        }
        let registry_dir = self.providers_file.parent().ok_or_else(|| {
            ConfigError::Invalid(format!(
                "managed provider path {} has no parent",
                self.providers_file.display()
            ))
        })?;
        ensure_private_dir(registry_dir).await?;
        let registry_text = toml::to_string_pretty(&registry)?;
        replace_private_file(&self.providers_file, registry_text.as_bytes()).await
    }

    pub async fn delete(&self, alias: &ProviderAlias) -> Result<(), ManagedProviderStoreError> {
        let mut registry = self.load().await?;
        if registry.providers.remove(alias.as_str()).is_none() {
            return Err(ConfigError::Invalid(format!(
                "managed provider {:?} does not exist",
                alias.as_str()
            ))
            .into());
        }
        let registry_dir = self.providers_file.parent().ok_or_else(|| {
            ConfigError::Invalid(format!(
                "managed provider path {} has no parent",
                self.providers_file.display()
            ))
        })?;
        ensure_private_dir(registry_dir).await?;
        let registry_text = toml::to_string_pretty(&registry)?;
        replace_private_file(&self.providers_file, registry_text.as_bytes()).await?;
        self.remove_unreferenced_secrets(&registry).await;
        Ok(())
    }

    async fn load(&self) -> Result<ManagedProvidersToml, ManagedProviderStoreError> {
        match tokio::fs::read_to_string(&self.providers_file).await {
            Ok(text) => {
                let registry = toml::from_str::<ManagedProvidersToml>(&text).map_err(|source| {
                    ConfigError::Parse {
                        path: self.providers_file.clone(),
                        source: Box::new(source),
                    }
                })?;
                validate_managed_providers_version(registry.version, &self.providers_file)?;
                Ok(registry)
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                Ok(ManagedProvidersToml::default())
            }
            Err(source) => Err(store_io("read", &self.providers_file, source)),
        }
    }

    async fn remove_unreferenced_secrets(&self, registry: &ManagedProvidersToml) {
        let referenced = registry
            .providers
            .values()
            .filter_map(|provider| provider.api_key_file.as_deref())
            .filter_map(|path| Path::new(path).file_name())
            .map(ToOwned::to_owned)
            .collect::<BTreeSet<_>>();
        let Ok(mut entries) = tokio::fs::read_dir(&self.secrets_dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry
                .file_type()
                .await
                .is_ok_and(|file_type| file_type.is_file())
                && !referenced.contains(&entry.file_name())
            {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
}

#[derive(Debug, Error)]
pub enum ManagedProviderStoreError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("failed to {operation} managed provider file {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to serialize managed providers: {0}")]
    Serialize(#[from] toml::ser::Error),
}

async fn ensure_private_dir(path: &Path) -> Result<(), ManagedProviderStoreError> {
    secret_file::ensure_private_dir(path)
        .await
        .map_err(|source| store_io("create directory for", path, source))
}

async fn write_new_private_file(
    path: &Path,
    content: &[u8],
) -> Result<(), ManagedProviderStoreError> {
    let mut bytes = Vec::with_capacity(content.len() + 1);
    bytes.extend_from_slice(content);
    bytes.push(b'\n');
    secret_file::write_new_private_file(path, bytes)
        .await
        .map_err(|source| store_io("write", path, source))
}

async fn replace_private_file(
    path: &Path,
    content: &[u8],
) -> Result<(), ManagedProviderStoreError> {
    let mut bytes = Vec::with_capacity(content.len() + 1);
    bytes.extend_from_slice(content);
    bytes.push(b'\n');
    secret_file::atomic_replace_private_file(path, "providers.toml", bytes)
        .await
        .map_err(|source| store_io("replace", path, source))
}

fn unique_secret_name(alias: &ProviderAlias) -> String {
    format!(
        "{}-{}-{}.key",
        alias.as_str(),
        std::process::id(),
        MANAGED_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn store_io(operation: &'static str, path: &Path, source: io::Error) -> ManagedProviderStoreError {
    ManagedProviderStoreError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

fn is_read_only_store_error(error: &ManagedProviderStoreError) -> bool {
    matches!(
        error,
        ManagedProviderStoreError::Io { source, .. }
            if matches!(
                source.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            )
    )
}

pub(super) fn parse_managed_providers(
    text: &str,
    path: &Path,
) -> Result<BTreeMap<String, NamedProviderToml>, ConfigError> {
    let managed =
        toml::from_str::<ManagedProvidersToml>(text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;
    validate_managed_providers_version(managed.version, path)?;
    for alias in managed.providers.keys() {
        ProviderAlias::new(alias)
            .map_err(|error| ConfigError::Invalid(format!("in {}: {error}", path.display())))?;
    }
    Ok(managed.providers)
}

fn validate_managed_providers_version(version: u32, path: &Path) -> Result<(), ConfigError> {
    if version != MANAGED_PROVIDER_VERSION {
        return Err(ConfigError::Invalid(format!(
            "unsupported managed provider config version {version} at {} (expected {MANAGED_PROVIDER_VERSION}). Fix or remove this file.",
            path.display()
        )));
    }
    Ok(())
}

fn managed_provider_version() -> u32 {
    MANAGED_PROVIDER_VERSION
}

fn validate_provider_alias(value: &str) -> Result<(), ConfigError> {
    if value.is_empty() {
        return Err(invalid_alias(value, "must not be empty"));
    }
    if value.len() > MAX_PROVIDER_ALIAS_LEN {
        return Err(invalid_alias(value, "must be at most 64 bytes"));
    }
    if RESERVED_PROVIDER_ALIASES.contains(&value) {
        return Err(invalid_alias(value, "is reserved"));
    }
    let mut bytes = value.bytes();
    if !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase()) {
        return Err(invalid_alias(
            value,
            "must start with a lowercase ASCII letter",
        ));
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(invalid_alias(
            value,
            "must contain only lowercase ASCII letters, digits, or '-'",
        ));
    }
    if value.ends_with('-') || value.contains("--") {
        return Err(invalid_alias(
            value,
            "must not end with '-' or contain repeated '-'",
        ));
    }
    Ok(())
}

fn invalid_alias(value: &str, reason: &str) -> ConfigError {
    ConfigError::Invalid(format!("provider alias {value:?} {reason}"))
}

#[cfg(test)]
mod tests;
