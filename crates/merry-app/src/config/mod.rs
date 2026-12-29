use merry::permissions::{
    CapabilityPolicy, HostIntegration, PathAccess, PathAccessRule, PathAccessRuleSource,
    PermissionReviewRules,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};
use thiserror::Error;

mod cli;
pub(crate) mod env_provider;
mod global_instructions;
pub(crate) mod managed_provider;
mod mcp;
mod paths;
pub use paths::XdgPaths;
use paths::{resolve_config_relative_path, resolve_path_access_rule_path, resolve_user_path};
mod provider;
mod runtime;
pub(crate) mod secret_file;
mod subagents;
mod ui;

pub use cli::CliDefaults;
use cli::CliToml;
pub use env_provider::EnvProviderConfig;
pub use global_instructions::{load_global_instructions, load_global_instructions_async};
pub use managed_provider::{
    ChatGptPlanSettingPatch, ManagedProviderDefinition, ManagedProviderStore,
    ManagedProviderStoreError, ProviderAlias, UpsertChatGptPlanOutcome, derive_provider_alias,
};
pub use mcp::{
    AddMcpServerOutcome, ConfiguredMcpServer, ManagedMcpStore, ManagedMcpStoreError,
    McpServerSource,
};
use mcp::{McpServerToml, McpToml};
#[cfg(feature = "gemini")]
pub(crate) use provider::EffectiveGeminiProviderConfig;
pub use provider::{
    ConfiguredProviderKind, ConfiguredProviderProfile, EffectiveChatGptPlanProviderConfig,
    EffectiveProviderConfig, SecretString, provider_tier_spec,
};
pub(crate) use provider::{
    EffectiveAnthropicProviderConfig, EffectiveOpenAiProviderConfig, parse_provider_tier,
};
use provider::{NamedProviderToml, ProvidersToml};
use runtime::RuntimeToml;
use subagents::SubagentsToml;
pub use subagents::{EffectiveSubagentRoleConfig, SubagentsConfig, load_project_subagent_roles};
use ui::TuiHeaderToml;
pub use ui::{
    BrandMarkMode, CopyButtonPosition, DEFAULT_MAX_READING_WIDTH, DEFAULT_MOUSE_SCROLL_LINES,
    HeaderItemKind, KeyBindingSpec, MAX_MAX_READING_WIDTH, MAX_MOUSE_SCROLL_LINES,
    MIN_MAX_READING_WIDTH, TextSizingMode, ThemePreset, TuiKeymapToml, TuiThemeToml, TuiUiConfig,
    UiColorSpec, is_known_keymap_action, parse_color_spec, parse_key_binding_spec,
    validate_tui_config,
};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("HOME must be set to an absolute path to resolve Merry config")]
    HomeMissingOrRelative,
    #[error("failed to read Merry config {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to parse Merry config {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("Merry config is invalid: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MerryConfig {
    raw: MerryConfigToml,
    paths: XdgPaths,
    managed_providers: BTreeMap<String, NamedProviderToml>,
    managed_mcp: BTreeMap<String, McpServerToml>,
}

impl MerryConfig {
    /// Returns the absolute host home used to resolve user configuration.
    pub fn home(&self) -> &Path {
        self.paths.home()
    }

    /// Returns the resolved XDG paths associated with this configuration.
    pub fn paths(&self) -> &XdgPaths {
        &self.paths
    }

    pub fn load_optional(paths: &XdgPaths) -> Result<Option<Self>, ConfigError> {
        let user_text = read_optional_config_text(paths.config_file())?;
        let managed_text = read_optional_managed_config_text(&paths.managed_providers_file())?;
        let managed_mcp_text = read_optional_managed_config_text(&paths.managed_mcp_file())?;
        Self::from_texts(
            user_text.as_deref(),
            managed_text.as_deref(),
            managed_mcp_text.as_deref(),
            paths,
        )
    }

    fn from_texts(
        user_text: Option<&str>,
        managed_text: Option<&str>,
        managed_mcp_text: Option<&str>,
        paths: &XdgPaths,
    ) -> Result<Option<Self>, ConfigError> {
        if user_text.is_none() && managed_text.is_none() && managed_mcp_text.is_none() {
            return Ok(None);
        }
        let raw = user_text
            .map(|text| parse_config_text(text, paths.config_file()))
            .transpose()?
            .unwrap_or_default();
        let managed_providers = managed_text
            .map(|text| {
                managed_provider::parse_managed_providers(text, &paths.managed_providers_file())
            })
            .transpose()?
            .unwrap_or_default();
        let managed_mcp = managed_mcp_text
            .map(|text| mcp::parse_managed_mcp(text, &paths.managed_mcp_file()))
            .transpose()?
            .unwrap_or_default();
        Ok(Some(Self {
            raw,
            paths: paths.clone(),
            managed_providers,
            managed_mcp,
        }))
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn load_optional_from_text(
        text: Option<&str>,
        paths: &XdgPaths,
    ) -> Result<Option<Self>, ConfigError> {
        Self::from_texts(text, None, None, paths)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn load_with_managed_from_text(
        user_text: Option<&str>,
        managed_text: Option<&str>,
        paths: &XdgPaths,
    ) -> Result<Option<Self>, ConfigError> {
        Self::from_texts(user_text, managed_text, None, paths)
    }

    pub fn effective_log_settings(
        &self,
        paths: &XdgPaths,
    ) -> Result<Option<EffectiveLogSettings>, ConfigError> {
        let Some(log) = self
            .raw
            .observability
            .as_ref()
            .and_then(|value| value.log.as_ref())
        else {
            return Ok(None);
        };
        if !log.enabled {
            return Ok(None);
        }
        let path = match log.path.as_deref() {
            None => paths.default_log_file().to_path_buf(),
            Some(path) => resolve_user_path(path, self.paths.config_dir(), self.paths.home())?,
        };
        Ok(Some(EffectiveLogSettings {
            level: log.level,
            format: log.format,
            path,
        }))
    }

    pub fn profile(&self) -> Option<&str> {
        self.raw.global.profile.as_deref()
    }

    /// Returns optional inline global instructions configured under `[global].instructions`.
    pub fn global_instructions_inline(&self) -> Option<&str> {
        self.raw.global.instructions.as_deref()
    }

    /// Returns whether background update checks are enabled for interactive
    /// sessions (defaults to `true` when `[updates]` is omitted).
    pub fn update_check_enabled(&self) -> bool {
        self.raw
            .updates
            .as_ref()
            .is_none_or(|updates| updates.check)
    }

    /// Resolves Merry's unified host path policy without reading secrets.
    ///
    /// Configured skill roots stay writable, Merry's config directory
    /// (`$XDG_CONFIG_HOME/merry`, containing `config.toml`), non-secret data
    /// subtrees (`$XDG_DATA_HOME/merry/{sessions,input-history,settings}`),
    /// and logs (`$XDG_STATE_HOME/merry/logs`) stay read-only by default, and
    /// `$XDG_DATA_HOME/merry/{providers,mcp}` plus any external `api_key_file`s
    /// remain protected.
    pub(crate) fn host_path_policy(&self) -> Result<merry::paths::HostPathPolicy, ConfigError> {
        let providers_dir = self.paths.managed_config_dir();
        let mut extra_denied = Vec::new();
        for path in self
            .managed_providers
            .values()
            .filter_map(|provider| provider.api_key_file.as_deref())
        {
            let resolved = resolve_config_relative_path(path, &providers_dir, self.paths.home())?;
            // Files already inside `providers_dir` are covered by the directory
            // deny below; skipping them keeps the denied path list (and profile
            // hash) stable as providers change in Settings. Any external key
            // placed inside readable config/data/log directories is kept
            // explicit so it remains protected.
            let covered_by_private_dir = resolved.starts_with(&providers_dir);
            if !covered_by_private_dir {
                extra_denied.push(resolved);
            }
        }
        let writable_skills = self.skill_roots()?;
        Ok(self
            .paths
            .host_path_policy()
            .extend_denied(extra_denied)
            .with_product_writable_config(writable_skills))
    }

    /// Returns extra path grants from trusted global config (`readonly_paths`
    /// and `readwrite_paths`).
    pub fn trusted_global_path_rules(&self) -> Result<Vec<PathAccessRule>, ConfigError> {
        let Some(permissions) = self.raw.permissions.as_ref() else {
            return Ok(Vec::new());
        };
        let mut rules = Vec::new();
        for path in &permissions.readonly_paths {
            let path =
                resolve_path_access_rule_path(path, self.paths.config_dir(), self.paths.home())?;
            rules.push(PathAccessRule::new(
                path,
                PathAccess::ReadOnly,
                PathAccessRuleSource::TrustedGlobalConfig,
            ));
        }
        for path in &permissions.readwrite_paths {
            let path =
                resolve_path_access_rule_path(path, self.paths.config_dir(), self.paths.home())?;
            rules.push(PathAccessRule::new(
                path,
                PathAccess::ReadWrite,
                PathAccessRuleSource::TrustedGlobalConfig,
            ));
        }
        Ok(rules)
    }

    /// Returns the three-state network policy (`deny`, `ask`, or `allow`).
    ///
    /// Defaults to [`CapabilityPolicy::Ask`].
    pub fn network_policy(&self) -> CapabilityPolicy {
        self.raw
            .permissions
            .as_ref()
            .and_then(|permissions| permissions.network)
            .unwrap_or(CapabilityPolicy::Ask)
    }

    /// Returns whether sandboxed actions may request network (`ask` or `allow`).
    pub fn network_requests_allowed(&self) -> bool {
        self.network_policy().allows_requests()
    }

    /// Returns whether web/browser tools may access local loopback targets
    /// (`localhost`, `127.0.0.1`, `::1`, `data:text/html`) without approval.
    ///
    /// Defaults to `true` when `[browser]` or `browser.allow_local` is omitted.
    pub fn browser_allow_local(&self) -> bool {
        self.raw
            .browser
            .as_ref()
            .is_none_or(|browser| browser.allow_local)
    }

    /// Returns the three-state policy for one host integration (`deny`, `ask`,
    /// or `allow`).
    ///
    /// Defaults to [`CapabilityPolicy::Ask`].
    pub fn host_integration_policy(&self, integration: HostIntegration) -> CapabilityPolicy {
        let Some(permissions) = self.raw.permissions.as_ref() else {
            return CapabilityPolicy::Ask;
        };
        let configured = match integration {
            HostIntegration::SshAgent => permissions.ssh_agent,
            HostIntegration::SessionBus => permissions.dbus,
            HostIntegration::GpgAgent => permissions.gpg_agent,
        };
        configured.unwrap_or(CapabilityPolicy::Ask)
    }

    /// Returns host IPC integrations explicitly preauthorized (`allow`) by
    /// trusted global configuration.
    pub fn host_integrations(&self) -> Vec<HostIntegration> {
        let mut integrations = Vec::new();
        for integration in [
            HostIntegration::SshAgent,
            HostIntegration::SessionBus,
            HostIntegration::GpgAgent,
        ] {
            if self.host_integration_policy(integration).is_preauthorized() {
                integrations.push(integration);
            }
        }
        integrations
    }

    /// Returns host IPC integrations hard-denied (`deny`) by trusted global
    /// configuration.
    pub fn denied_host_integrations(&self) -> Vec<HostIntegration> {
        let mut integrations = Vec::new();
        for integration in [
            HostIntegration::SshAgent,
            HostIntegration::SessionBus,
            HostIntegration::GpgAgent,
        ] {
            if self.host_integration_policy(integration).is_denied() {
                integrations.push(integration);
            }
        }
        integrations
    }

    /// Returns user-trusted custom rules for AI permission review from global
    /// config (`[permissions.review]`).
    ///
    /// Rules live only in global `$XDG_CONFIG_HOME/merry/config.toml` so
    /// project-local repositories cannot silently weaken review boundaries.
    pub fn permission_review_rules(&self) -> Result<PermissionReviewRules, ConfigError> {
        let Some(review) = self
            .raw
            .permissions
            .as_ref()
            .and_then(|permissions| permissions.review.as_ref())
        else {
            return Ok(PermissionReviewRules::default());
        };
        PermissionReviewRules::new(
            review.environment.clone(),
            review.allow.clone(),
            review.soft_deny.clone(),
            review.hard_deny.clone(),
        )
        .map_err(|error| ConfigError::Invalid(error.to_string()))
    }

    pub fn process_environment_overrides(&self) -> Result<Vec<(String, String)>, ConfigError> {
        let Some(permissions) = self.raw.permissions.as_ref() else {
            return Ok(Vec::new());
        };
        let mut names = BTreeSet::new();
        let mut overrides = Vec::with_capacity(permissions.environment.len());
        for entry in &permissions.environment {
            validate_environment_name(&entry.name)?;
            if entry.value.contains('\0') {
                return Err(ConfigError::Invalid(format!(
                    "permissions.environment value for {:?} must not contain NUL",
                    entry.name
                )));
            }
            if !names.insert(entry.name.clone()) {
                return Err(ConfigError::Invalid(format!(
                    "permissions.environment contains duplicate variable {:?}",
                    entry.name
                )));
            }
            overrides.push((entry.name.clone(), entry.value.clone()));
        }
        Ok(overrides)
    }

    pub fn skill_roots(&self) -> Result<Vec<PathBuf>, ConfigError> {
        let Some(skills) = self.raw.skills.as_ref() else {
            return Ok(vec![self.paths.config_dir().join("skills")]);
        };
        if !skills.enabled {
            return Ok(Vec::new());
        }

        let configured_roots = if skills.roots.is_empty() {
            vec!["skills".to_owned()]
        } else {
            skills.roots.clone()
        };

        let mut roots = Vec::with_capacity(configured_roots.len());
        for root in &configured_roots {
            if root.trim().is_empty() {
                return Err(ConfigError::Invalid(
                    "skills.roots entries must not be blank".to_owned(),
                ));
            }
            roots.push(resolve_config_relative_path(
                root,
                self.paths.config_dir(),
                self.paths.home(),
            )?);
        }
        Ok(roots)
    }
}

fn read_optional_config_text(path: &Path) -> Result<Option<String>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::Read {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn read_optional_managed_config_text(path: &Path) -> Result<Option<String>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(source)
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(source) => Err(ConfigError::Read {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn parse_config_text(text: &str, path: &Path) -> Result<MerryConfigToml, ConfigError> {
    toml::from_str::<MerryConfigToml>(text).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source: Box::new(source),
    })
}

pub(crate) fn validate_environment_name(name: &str) -> Result<(), ConfigError> {
    if name.is_empty()
        || name.contains('=')
        || name.contains('\0')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || name.as_bytes()[0].is_ascii_digit()
    {
        return Err(ConfigError::Invalid(format!(
            "permissions.environment name {name:?} is not a valid environment variable"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveLogSettings {
    pub level: LogLevel,
    pub format: LogFormat,
    pub path: PathBuf,
}

fn validate_model_text(label: &str, value: &str) -> Result<(), ConfigError> {
    if value.trim().is_empty() {
        return Err(ConfigError::Invalid(format!("{label} must not be blank")));
    }
    if value.chars().any(char::is_control) {
        return Err(ConfigError::Invalid(format!(
            "{label} must not contain control characters"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Json,
    Text,
}

#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct MerryConfigToml {
    #[serde(default)]
    global: GlobalToml,
    cli: Option<CliToml>,
    updates: Option<UpdatesToml>,
    permissions: Option<PermissionsToml>,
    browser: Option<BrowserToml>,
    runtime: Option<RuntimeToml>,
    subagents: Option<SubagentsToml>,
    skills: Option<SkillsToml>,
    models: Option<ModelsToml>,
    observability: Option<ObservabilityToml>,
    providers: Option<ProvidersToml>,
    mcp: Option<McpToml>,
    tui: Option<TuiToml>,
}

#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct GlobalToml {
    profile: Option<String>,
    instructions: Option<String>,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct UpdatesToml {
    #[serde(default = "default_true")]
    check: bool,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PermissionsToml {
    #[serde(default)]
    network: Option<CapabilityPolicy>,
    #[serde(default)]
    ssh_agent: Option<CapabilityPolicy>,
    #[serde(default)]
    dbus: Option<CapabilityPolicy>,
    #[serde(default)]
    gpg_agent: Option<CapabilityPolicy>,
    #[serde(default)]
    readonly_paths: Vec<String>,
    #[serde(default)]
    readwrite_paths: Vec<String>,
    #[serde(default)]
    environment: Vec<EnvironmentVariableToml>,
    review: Option<PermissionReviewToml>,
}

#[derive(Debug, Deserialize, Default, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PermissionReviewToml {
    #[serde(default)]
    environment: Vec<String>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    soft_deny: Vec<String>,
    #[serde(default)]
    hard_deny: Vec<String>,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct EnvironmentVariableToml {
    name: String,
    value: String,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct BrowserToml {
    #[serde(default = "default_true")]
    allow_local: bool,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SkillsToml {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    roots: Vec<String>,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ModelsToml {
    context_compaction: Option<RuntimeModelToml>,
    approval_review: Option<RuntimeModelToml>,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RuntimeModelToml {
    provider: Option<String>,
    model: String,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct TuiToml {
    show_successful_command_output: Option<bool>,
    show_tips: Option<bool>,
    mouse_scroll_lines: Option<usize>,
    animations: Option<bool>,
    max_reading_width: Option<u16>,
    text_sizing: Option<TextSizingMode>,
    brand_mark: Option<BrandMarkMode>,
    copy_button_position: Option<CopyButtonPosition>,
    header: Option<TuiHeaderToml>,
    theme: Option<TuiThemeToml>,
    keymap: Option<TuiKeymapToml>,
}

impl MerryConfig {
    pub fn tui_config(&self) -> Result<TuiUiConfig, ConfigError> {
        let Some(tui) = self.raw.tui.as_ref() else {
            return Ok(TuiUiConfig::default());
        };
        let header_items = tui
            .header
            .as_ref()
            .and_then(|header| header.items.clone())
            .unwrap_or_else(|| HeaderItemKind::DEFAULT_ITEMS.to_vec());
        let config = TuiUiConfig {
            show_successful_command_output: tui.show_successful_command_output.unwrap_or(true),
            show_tips: tui.show_tips.unwrap_or(true),
            mouse_scroll_lines: tui.mouse_scroll_lines.unwrap_or(DEFAULT_MOUSE_SCROLL_LINES),
            animations: tui.animations.unwrap_or(true),
            max_reading_width: tui.max_reading_width.unwrap_or(DEFAULT_MAX_READING_WIDTH),
            text_sizing: tui.text_sizing.unwrap_or(TextSizingMode::Off),
            brand_mark: tui.brand_mark.unwrap_or(BrandMarkMode::Emoji),
            copy_button_position: tui.copy_button_position.unwrap_or_default(),
            header_items,
            theme: tui.theme.clone().unwrap_or_default(),
            keymap: tui.keymap.clone().unwrap_or_default(),
        };
        validate_tui_config(&config)?;
        Ok(config)
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ObservabilityToml {
    log: Option<LogToml>,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LogToml {
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_log_level")]
    level: LogLevel,
    #[serde(default = "default_log_format")]
    format: LogFormat,
    path: Option<String>,
}

fn default_log_level() -> LogLevel {
    LogLevel::Info
}

fn default_log_format() -> LogFormat {
    LogFormat::Json
}

#[cfg(test)]
mod tests;
