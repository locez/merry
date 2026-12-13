//! Explicit configuration and dependency-injection contracts for Merry's interactive TUI.
//!
//! Decouples TUI startup and runtime execution from desktop CLI flags (`clap`),
//! XDG environment paths, disk-backed `config.toml`/`providers.toml`, and OS
//! subprocess assumptions so any Rust host (desktop CLI, native app, SSH/web
//! server, or test harness) can run isolated TUI sessions with local sandboxing,
//! a custom shell backend, or shell-disabled tool execution.

use crate::{
    cli_error::{CliError, usage_error},
    coding::{AutoFallback, PermissionMode, RuntimeRoleProviderConfig, SandboxMode},
    config::{ConfiguredProviderKind, ProviderAlias, TuiUiConfig},
    tui::LaunchMode,
};
use merry::{
    mcp::McpServerConfig,
    process::{
        AcceptedLocalWorkspaceProcessAdmission, LocalProcessBackend, ProcessActionIntent,
        ProcessBackend, ProcessBackendOptions, ProcessRunner, ProcessRunnerContext,
        ProcessRunnerError, ProcessRunnerFuture, ProcessSession,
        StaticPermissionedProcessRunnerFactory,
    },
    providers::{
        AnthropicProvider, AnthropicProviderConfig, AnthropicSpeed, BearerTokenProvider,
        GenerationConfig, HttpProxyPolicy, ModelCatalogProvider, ModelName, ModelProvider,
        ModelRetryPolicy, OpenAiProtocol, OpenAiProvider, OpenAiProviderConfig, OpenAiServiceTier,
        ProviderExtraBody, ProviderHeaders, ProviderTierSpec,
    },
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

const DEFAULT_PROVIDER_ALIAS: &str = "primary";
const DEFAULT_OPENAI_PROVIDER_ALIAS: &str = "openai";
const DEFAULT_CHATGPT_PROVIDER_ALIAS: &str = "chatgpt";
const DEFAULT_ANTHROPIC_PROVIDER_ALIAS: &str = "anthropic";

pub use merry_app::coding::TuiFlagOverrides;

/// Builds [`crate::tui::preferences::TuiSettingsDefaults`] from an explicit
/// [`TuiConfig`] without reading any desktop `config.toml` or XDG files.
pub(crate) fn settings_defaults_from_tui_config(
    config: &TuiConfig,
) -> merry_app::preferences::TuiSettingsDefaults {
    use std::collections::BTreeMap;

    let ui = config.ui();
    let provider = config.provider();
    let provider_alias = provider.alias().to_owned();
    let model = provider.primary_model().as_str().to_owned();
    let mut provider_kinds = BTreeMap::new();
    if let Some(kind) = provider.provider_kind() {
        provider_kinds.insert(provider_alias.clone(), kind);
    }
    let mut provider_protocols = BTreeMap::new();
    if let Some(protocol) = provider.openai_protocol() {
        provider_protocols.insert(provider_alias.clone(), protocol);
    }
    let mut provider_models = BTreeMap::new();
    provider_models.insert(provider_alias.clone(), model.clone());
    let mut reasoning_efforts = BTreeMap::new();
    if let Some(effort) = provider.generation().reasoning_effort() {
        reasoning_efforts.insert(provider_alias.clone(), effort.clone());
    }
    let mut provider_tier_specs = BTreeMap::new();
    if let Some(spec) = provider.tier_spec() {
        provider_tier_specs.insert(provider_alias.clone(), spec);
    }
    let mut provider_tiers = BTreeMap::new();
    if let Some(tier) = provider.active_tier() {
        provider_tiers.insert(provider_alias.clone(), tier);
    }
    let (network_policy, ssh_agent, gpg_agent, dbus) = match config.process() {
        TuiProcessConfig::Local { options, .. } => {
            let integration_policy = |target: merry::permissions::HostIntegration| {
                if options.host_integrations().contains(&target) {
                    merry::permissions::CapabilityPolicy::Allow
                } else if options.denied_host_integrations().contains(&target) {
                    merry::permissions::CapabilityPolicy::Deny
                } else {
                    merry::permissions::CapabilityPolicy::Ask
                }
            };
            (
                options.network_policy(),
                integration_policy(merry::permissions::HostIntegration::SshAgent),
                integration_policy(merry::permissions::HostIntegration::GpgAgent),
                integration_policy(merry::permissions::HostIntegration::SessionBus),
            )
        }
        TuiProcessConfig::Custom(_) | TuiProcessConfig::Disabled => (
            merry::permissions::CapabilityPolicy::Ask,
            merry::permissions::CapabilityPolicy::Ask,
            merry::permissions::CapabilityPolicy::Ask,
            merry::permissions::CapabilityPolicy::Ask,
        ),
    };
    merry_app::preferences::TuiSettingsDefaults {
        theme_preset: ui.theme.preset.unwrap_or_default(),
        transparent_background: ui.theme.transparent.unwrap_or(false),
        animations: ui.animations,
        brand_mark: ui.brand_mark,
        max_reading_width: ui.max_reading_width,
        text_sizing: ui.text_sizing,
        header_items: ui.header_items.clone(),
        mouse_scroll_lines: ui.mouse_scroll_lines,
        show_successful_command_output: ui.show_successful_command_output,
        copy_button_position: ui.copy_button_position,
        provider_aliases: vec![provider_alias.clone()],
        provider_kinds,
        provider_protocols,
        provider_models,
        provider: Some(provider_alias),
        model: Some(model),
        reasoning_efforts,
        provider_tier_specs,
        provider_tiers,
        sandbox: config.process().default_sandbox_mode(),
        permission_mode: config.permission_mode(),
        auto_fallback: config.auto_fallback(),
        network_policy,
        ssh_agent,
        gpg_agent,
        dbus,
        ..merry_app::preferences::TuiSettingsDefaults::default()
    }
}

/// Fail-closed [`ProcessRunner`] used when a TUI session disables shell execution.
struct DisabledProcessRunner;

impl ProcessRunner for DisabledProcessRunner {
    fn run<'a>(
        &'a self,
        _intent: ProcessActionIntent,
        _context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        Box::pin(async {
            Err(ProcessRunnerError::infrastructure(
                "shell process execution is disabled in this session",
            ))
        })
    }
}

/// Wraps a custom [`ProcessRunner`] into a [`ProcessBackend`] so callers can
/// supply their own shell implementation (for example an SSH/container bridge or
/// custom command runner) without implementing [`ProcessBackend`] manually.
pub struct RunnerProcessBackend {
    inner: LocalProcessBackend,
}

impl RunnerProcessBackend {
    /// Creates a [`ProcessBackend`] backed by a single host-provided [`ProcessRunner`].
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>) -> Self {
        let factory = Arc::new(StaticPermissionedProcessRunnerFactory::new(Arc::clone(
            &runner,
        )));
        let session = ProcessSession::from_parts(
            AcceptedLocalWorkspaceProcessAdmission::accept_host(),
            runner,
            factory,
        );
        Self {
            inner: LocalProcessBackend::from_session(session),
        }
    }
}

impl ProcessBackend for RunnerProcessBackend {
    fn new_session(&self) -> ProcessSession {
        self.inner.new_session()
    }
}

/// Process and shell execution strategy configured for a [`TuiConfig`] session.
#[derive(Clone, Default)]
pub enum TuiProcessConfig {
    /// Runs commands through Merry's native local [`merry::process::LiveProcessBackend`],
    /// supporting OS workspace sandboxing (`SandboxMode::Workspace`) and live
    /// sandbox updates from `/settings`.
    Local {
        sandbox: SandboxMode,
        options: Box<ProcessBackendOptions>,
    },
    /// Delegates shell execution to a caller-provided [`ProcessBackend`]
    /// (for example a custom shell, SSH bridge, container backend, or test double).
    Custom(Arc<dyn ProcessBackend>),
    /// Disables shell execution (fail-closed) while keeping in-process workspace
    /// tools available.
    #[default]
    Disabled,
}

impl TuiProcessConfig {
    /// Disables shell execution (fail-closed).
    #[must_use]
    pub fn disabled() -> Self {
        Self::Disabled
    }

    /// Uses Merry's native local process backend with default [`ProcessBackendOptions`].
    #[must_use]
    pub fn local(sandbox: SandboxMode) -> Self {
        Self::Local {
            sandbox,
            options: Box::default(),
        }
    }

    /// Uses Merry's native local process backend with explicit [`ProcessBackendOptions`].
    #[must_use]
    pub fn local_with_options(sandbox: SandboxMode, options: ProcessBackendOptions) -> Self {
        Self::Local {
            sandbox,
            options: Box::new(options),
        }
    }

    /// Delegates shell execution to a caller-owned [`ProcessBackend`].
    #[must_use]
    pub fn custom(backend: Arc<dyn ProcessBackend>) -> Self {
        Self::Custom(backend)
    }

    /// Wraps a custom [`ProcessRunner`] into a [`ProcessBackend`] via [`RunnerProcessBackend`].
    #[must_use]
    pub fn from_runner(runner: Arc<dyn ProcessRunner>) -> Self {
        Self::Custom(Arc::new(RunnerProcessBackend::new(runner)))
    }

    /// Returns the configured sandbox mode (`SandboxMode::Off` for non-local backends).
    #[must_use]
    pub const fn default_sandbox_mode(&self) -> SandboxMode {
        match self {
            Self::Local { sandbox, .. } => *sandbox,
            Self::Custom(_) | Self::Disabled => SandboxMode::Off,
        }
    }

    /// Builds a fail-closed disabled [`ProcessBackend`].
    #[must_use]
    pub fn disabled_backend() -> Arc<dyn ProcessBackend> {
        Arc::new(RunnerProcessBackend::new(Arc::new(DisabledProcessRunner)))
    }
}

pub(crate) type BuiltTuiProviders = (
    Arc<dyn ModelProvider>,
    Option<Arc<dyn ModelCatalogProvider>>,
);

#[derive(Clone)]
enum TuiPrimaryProviderSpec {
    Custom(Arc<dyn ModelProvider>),
    OpenAi(OpenAiProviderConfig),
    Anthropic(AnthropicProviderConfig),
}

/// In-memory model provider bundle injected directly into [`TuiConfig`].
///
/// Keeps API keys and provider endpoints strictly in memory without reading or
/// writing `config.toml`, `providers.toml`, or environment variables.
#[derive(Clone)]
pub struct TuiProviderConfig {
    alias: ProviderAlias,
    primary_spec: TuiPrimaryProviderSpec,
    primary_model: ModelName,
    generation: GenerationConfig,
    retry_policy: Option<ModelRetryPolicy>,
    context_compaction: Option<RuntimeRoleProviderConfig>,
    approval_review: Option<RuntimeRoleProviderConfig>,
}

impl TuiProviderConfig {
    /// Creates an in-memory provider configuration from a pre-built
    /// [`ModelProvider`] and validated [`ModelName`].
    #[must_use]
    pub fn from_provider(provider: Arc<dyn ModelProvider>, model: ModelName) -> Self {
        Self {
            alias: ProviderAlias::new(DEFAULT_PROVIDER_ALIAS)
                .expect("static default provider alias is valid"),
            primary_spec: TuiPrimaryProviderSpec::Custom(provider),
            primary_model: model,
            generation: GenerationConfig::default(),
            retry_policy: None,
            context_compaction: None,
            approval_review: None,
        }
    }

    /// Builds an in-memory OpenAI-compatible provider configuration directly
    /// from caller-owned credentials without touching disk or environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if `api_key`, `base_url`, or `model` is invalid.
    pub fn openai_compatible(
        api_key: &str,
        base_url: Option<&str>,
        protocol: OpenAiProtocol,
        model: &str,
    ) -> Result<Self, CliError> {
        let mut config = OpenAiProviderConfig::new(api_key)
            .map_err(|error| usage_error(error.to_string()))?
            .with_protocol(protocol)
            .map_err(|error| usage_error(error.to_string()))?
            .with_provider_name(DEFAULT_OPENAI_PROVIDER_ALIAS)
            .map_err(|error| usage_error(error.to_string()))?;
        if let Some(url) = base_url {
            config = config
                .with_base_url(url)
                .map_err(|error| usage_error(error.to_string()))?;
        }
        let model = ModelName::new(model).map_err(|error| usage_error(error.to_string()))?;
        Ok(Self {
            alias: ProviderAlias::new(DEFAULT_OPENAI_PROVIDER_ALIAS)
                .expect("static default openai provider alias is valid"),
            primary_spec: TuiPrimaryProviderSpec::OpenAi(config),
            primary_model: model,
            generation: GenerationConfig::default(),
            retry_policy: None,
            context_compaction: None,
            approval_review: None,
        })
    }

    /// Builds an in-memory Sign in with ChatGPT (SIWC) plan-usage provider
    /// configuration backed by a host-supplied [`BearerTokenProvider`].
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if `model` is invalid.
    pub fn chatgpt_plan(
        token_provider: Arc<dyn BearerTokenProvider>,
        model: &str,
    ) -> Result<Self, CliError> {
        let config = OpenAiProviderConfig::chatgpt_plan(token_provider)
            .map_err(|error| usage_error(error.to_string()))?;
        let model = ModelName::new(model).map_err(|error| usage_error(error.to_string()))?;
        Ok(Self {
            alias: ProviderAlias::new(DEFAULT_CHATGPT_PROVIDER_ALIAS)
                .expect("static default chatgpt provider alias is valid"),
            primary_spec: TuiPrimaryProviderSpec::OpenAi(config),
            primary_model: model,
            generation: GenerationConfig::default(),
            retry_policy: None,
            context_compaction: None,
            approval_review: None,
        })
    }

    /// Builds an in-memory Anthropic provider configuration directly from
    /// caller-owned credentials without touching disk or environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if `api_key`, `base_url`, or `model` is invalid.
    pub fn anthropic(api_key: &str, base_url: Option<&str>, model: &str) -> Result<Self, CliError> {
        let mut config = AnthropicProviderConfig::new(api_key)
            .map_err(|error| usage_error(error.to_string()))?
            .with_provider_name(DEFAULT_ANTHROPIC_PROVIDER_ALIAS)
            .map_err(|error| usage_error(error.to_string()))?;
        if let Some(url) = base_url {
            config = config
                .with_base_url(url)
                .map_err(|error| usage_error(error.to_string()))?;
        }
        let model = ModelName::new(model).map_err(|error| usage_error(error.to_string()))?;
        Ok(Self {
            alias: ProviderAlias::new(DEFAULT_ANTHROPIC_PROVIDER_ALIAS)
                .expect("static default anthropic provider alias is valid"),
            primary_spec: TuiPrimaryProviderSpec::Anthropic(config),
            primary_model: model,
            generation: GenerationConfig::default(),
            retry_policy: None,
            context_compaction: None,
            approval_review: None,
        })
    }

    /// Validates and sets the [`ProviderAlias`] associated with this provider,
    /// propagating it to built-in OpenAI/Anthropic provider configs as well.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if `alias` is blank, reserved, or contains
    /// unsupported characters.
    pub fn with_alias(mut self, alias: &str) -> Result<Self, CliError> {
        let alias = ProviderAlias::new(alias).map_err(|error| usage_error(error.to_string()))?;
        match &mut self.primary_spec {
            TuiPrimaryProviderSpec::Custom(_) => {}
            TuiPrimaryProviderSpec::OpenAi(config) => {
                *config = config
                    .clone()
                    .with_provider_name(alias.as_str())
                    .map_err(|error| usage_error(error.to_string()))?;
            }
            TuiPrimaryProviderSpec::Anthropic(config) => {
                *config = config
                    .clone()
                    .with_provider_name(alias.as_str())
                    .map_err(|error| usage_error(error.to_string()))?;
            }
        }
        self.alias = alias;
        Ok(self)
    }

    /// Overrides the base URL on built-in OpenAI/ChatGPT/Anthropic primary providers.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if `base_url` is invalid.
    pub fn with_base_url(mut self, base_url: &str) -> Result<Self, CliError> {
        match &mut self.primary_spec {
            TuiPrimaryProviderSpec::Custom(_) => {}
            TuiPrimaryProviderSpec::OpenAi(config) => {
                *config = config
                    .clone()
                    .with_base_url(base_url)
                    .map_err(|error| usage_error(error.to_string()))?;
            }
            TuiPrimaryProviderSpec::Anthropic(config) => {
                *config = config
                    .clone()
                    .with_base_url(base_url)
                    .map_err(|error| usage_error(error.to_string()))?;
            }
        }
        Ok(self)
    }

    /// Sets an explicit outbound HTTP/SOCKS proxy policy for built-in
    /// OpenAI/Anthropic primary providers.
    #[must_use]
    pub fn with_proxy_policy(mut self, proxy_policy: HttpProxyPolicy) -> Self {
        match &mut self.primary_spec {
            TuiPrimaryProviderSpec::Custom(_) => {}
            TuiPrimaryProviderSpec::OpenAi(config) => {
                *config = config.clone().with_proxy_policy(proxy_policy);
            }
            TuiPrimaryProviderSpec::Anthropic(config) => {
                *config = config.clone().with_proxy_policy(proxy_policy);
            }
        }
        self
    }

    /// Attaches validated custom HTTP headers to built-in OpenAI/Anthropic primary providers.
    pub fn with_headers(mut self, headers: ProviderHeaders) -> Result<Self, CliError> {
        match &mut self.primary_spec {
            TuiPrimaryProviderSpec::Custom(_) => {}
            TuiPrimaryProviderSpec::OpenAi(config) => {
                *config = config
                    .clone()
                    .with_headers(headers)
                    .map_err(|error| usage_error(error.to_string()))?;
            }
            TuiPrimaryProviderSpec::Anthropic(config) => {
                *config = config.clone().with_headers(headers);
            }
        }
        Ok(self)
    }

    /// Attaches validated static JSON request-body extensions to built-in OpenAI/Anthropic primary providers.
    pub fn with_extra_body(mut self, extra_body: ProviderExtraBody) -> Result<Self, CliError> {
        match &mut self.primary_spec {
            TuiPrimaryProviderSpec::Custom(_) => {}
            TuiPrimaryProviderSpec::OpenAi(config) => {
                *config = config
                    .clone()
                    .with_extra_body(extra_body)
                    .map_err(|error| usage_error(error.to_string()))?;
            }
            TuiPrimaryProviderSpec::Anthropic(config) => {
                *config = config.clone().with_extra_body(extra_body);
            }
        }
        Ok(self)
    }

    /// Sets an explicit context-window size in tokens for built-in OpenAI/Anthropic
    /// primary providers.
    #[must_use]
    pub fn with_context_window_tokens(mut self, tokens: std::num::NonZeroU64) -> Self {
        match &mut self.primary_spec {
            TuiPrimaryProviderSpec::Custom(_) => {}
            TuiPrimaryProviderSpec::OpenAi(config) => {
                *config = config.clone().with_context_window_tokens(tokens);
            }
            TuiPrimaryProviderSpec::Anthropic(config) => {
                *config = config.clone().with_context_window_tokens(tokens);
            }
        }
        self
    }

    /// Sets default generation parameters (such as reasoning effort).
    #[must_use]
    pub fn with_generation(mut self, generation: GenerationConfig) -> Self {
        self.generation = generation;
        self
    }

    /// Sets a provider-owned service tier or speed hint on this provider config.
    pub fn with_tier(mut self, tier: Option<&str>) -> Result<Self, CliError> {
        let e = |err: &dyn std::fmt::Display| usage_error(err.to_string());
        match &mut self.primary_spec {
            TuiPrimaryProviderSpec::Custom(p) => *p = p.with_tier(tier).map_err(|x| e(&x))?,
            TuiPrimaryProviderSpec::OpenAi(c) => {
                let t = tier
                    .map(OpenAiServiceTier::new)
                    .transpose()
                    .map_err(|x| e(&x))?;
                *c = c.clone().with_service_tier(t).map_err(|x| e(&x))?;
            }
            TuiPrimaryProviderSpec::Anthropic(c) => {
                let s = tier
                    .map(AnthropicSpeed::new)
                    .transpose()
                    .map_err(|x| e(&x))?;
                *c = c.clone().with_speed(s);
            }
        }
        Ok(self)
    }

    /// Returns the selectable tier/speed specification supported by the primary provider.
    #[must_use]
    pub fn tier_spec(&self) -> Option<ProviderTierSpec> {
        match &self.primary_spec {
            TuiPrimaryProviderSpec::Custom(p) => p.tier_spec(),
            TuiPrimaryProviderSpec::OpenAi(c) => Some(c.tier_spec()),
            TuiPrimaryProviderSpec::Anthropic(_) => Some(AnthropicProviderConfig::tier_spec()),
        }
    }

    /// Returns the currently configured tier/speed value on the primary provider, if any.
    #[must_use]
    pub fn active_tier(&self) -> Option<&'static str> {
        match &self.primary_spec {
            TuiPrimaryProviderSpec::Custom(p) => p.active_tier(),
            TuiPrimaryProviderSpec::OpenAi(c) => c.service_tier().map(OpenAiServiceTier::as_str),
            TuiPrimaryProviderSpec::Anthropic(c) => c.speed().map(AnthropicSpeed::as_str),
        }
    }

    /// Sets the retry policy applied to primary and role model calls.
    #[must_use]
    pub fn with_retry_policy(mut self, retry_policy: ModelRetryPolicy) -> Self {
        self.retry_policy = Some(retry_policy);
        self
    }

    /// Sets an optional dedicated provider/model for context compaction.
    #[must_use]
    pub fn with_context_compaction(mut self, role: RuntimeRoleProviderConfig) -> Self {
        self.context_compaction = Some(role);
        self
    }

    /// Sets an optional dedicated provider/model for automatic approval review.
    #[must_use]
    pub fn with_approval_review(mut self, role: RuntimeRoleProviderConfig) -> Self {
        self.approval_review = Some(role);
        self
    }

    #[must_use]
    pub fn alias(&self) -> &str {
        self.alias.as_str()
    }

    #[must_use]
    pub fn provider_kind(&self) -> Option<ConfiguredProviderKind> {
        match &self.primary_spec {
            TuiPrimaryProviderSpec::Custom(_) => None,
            TuiPrimaryProviderSpec::OpenAi(config) if config.is_chatgpt_plan() => {
                Some(ConfiguredProviderKind::ChatGptPlan)
            }
            TuiPrimaryProviderSpec::OpenAi(_) => Some(ConfiguredProviderKind::OpenAiCompatible),
            TuiPrimaryProviderSpec::Anthropic(_) => Some(ConfiguredProviderKind::Anthropic),
        }
    }

    #[must_use]
    pub fn base_url(&self) -> Option<&str> {
        match &self.primary_spec {
            TuiPrimaryProviderSpec::Custom(_) => None,
            TuiPrimaryProviderSpec::OpenAi(config) => Some(config.base_url()),
            TuiPrimaryProviderSpec::Anthropic(config) => Some(config.base_url()),
        }
    }

    #[must_use]
    pub fn openai_protocol(&self) -> Option<OpenAiProtocol> {
        match &self.primary_spec {
            TuiPrimaryProviderSpec::OpenAi(config) if !config.is_chatgpt_plan() => {
                Some(config.protocol())
            }
            TuiPrimaryProviderSpec::OpenAi(_)
            | TuiPrimaryProviderSpec::Custom(_)
            | TuiPrimaryProviderSpec::Anthropic(_) => None,
        }
    }

    /// Builds the primary [`ModelProvider`] instance from this configuration.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if HTTP client construction fails.
    pub fn primary_provider(&self) -> Result<Arc<dyn ModelProvider>, CliError> {
        self.build_providers().map(|(primary, _)| primary)
    }

    /// Builds the primary [`ModelProvider`] and optional [`ModelCatalogProvider`]
    /// backed by a single shared HTTP client pool.
    pub(crate) fn build_providers(&self) -> Result<BuiltTuiProviders, CliError> {
        match &self.primary_spec {
            TuiPrimaryProviderSpec::Custom(provider) => Ok((Arc::clone(provider), None)),
            TuiPrimaryProviderSpec::OpenAi(config) => {
                let provider = Arc::new(
                    OpenAiProvider::new(config.clone())
                        .map_err(|error| usage_error(error.to_string()))?,
                );
                let primary: Arc<dyn ModelProvider> = Arc::clone(&provider) as _;
                let catalog: Arc<dyn ModelCatalogProvider> = provider;
                Ok((primary, Some(catalog)))
            }
            TuiPrimaryProviderSpec::Anthropic(config) => {
                let provider = Arc::new(
                    AnthropicProvider::new(config.clone())
                        .map_err(|error| usage_error(error.to_string()))?,
                );
                let primary: Arc<dyn ModelProvider> = Arc::clone(&provider) as _;
                let catalog: Arc<dyn ModelCatalogProvider> = provider;
                Ok((primary, Some(catalog)))
            }
        }
    }

    #[must_use]
    pub(crate) fn display_name(&self) -> &str {
        match (&self.primary_spec, self.alias.as_str()) {
            (TuiPrimaryProviderSpec::Anthropic(_), DEFAULT_ANTHROPIC_PROVIDER_ALIAS) => "Anthropic",
            (TuiPrimaryProviderSpec::OpenAi(config), DEFAULT_CHATGPT_PROVIDER_ALIAS)
                if config.is_chatgpt_plan() =>
            {
                "ChatGPT"
            }
            (TuiPrimaryProviderSpec::OpenAi(config), DEFAULT_OPENAI_PROVIDER_ALIAS)
                if !config.is_chatgpt_plan() =>
            {
                "OpenAI"
            }
            _ => self.alias.as_str(),
        }
    }

    #[must_use]
    pub fn primary_model(&self) -> &ModelName {
        &self.primary_model
    }

    #[must_use]
    pub fn generation(&self) -> &GenerationConfig {
        &self.generation
    }

    #[must_use]
    pub fn retry_policy(&self) -> Option<ModelRetryPolicy> {
        self.retry_policy
    }

    #[must_use]
    pub fn context_compaction(&self) -> Option<&RuntimeRoleProviderConfig> {
        self.context_compaction.as_ref()
    }

    #[must_use]
    pub fn approval_review(&self) -> Option<&RuntimeRoleProviderConfig> {
        self.approval_review.as_ref()
    }
}

/// Complete launch configuration for running Merry's interactive TUI with
/// explicit paths, in-memory providers, and pluggable process/shell execution.
pub struct TuiConfig {
    workspace_root: PathBuf,
    state_dir: PathBuf,
    memory_dir: Option<PathBuf>,
    workspace_writable: bool,
    provider: TuiProviderConfig,
    process: TuiProcessConfig,
    mcp_servers: Vec<McpServerConfig>,
    ui: TuiUiConfig,
    launch_mode: LaunchMode,
    permission_mode: PermissionMode,
    auto_fallback: AutoFallback,
    skip_workspace_trust: bool,
    model_cards: Arc<merry_app::model_cards::ModelCardRegistry>,
}

impl TuiConfig {
    /// Creates a TUI launch configuration with fail-closed defaults
    /// (`TuiProcessConfig::Disabled`, durable memory rooted under
    /// `state_dir/memory`, and workspace trust confirmation skipped).
    #[must_use]
    pub fn new(
        workspace_root: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        provider: TuiProviderConfig,
    ) -> Self {
        let state_dir = state_dir.into();
        let default_memory_dir = state_dir.join("memory");
        Self {
            workspace_root: workspace_root.into(),
            state_dir,
            memory_dir: Some(default_memory_dir),
            workspace_writable: true,
            provider,
            process: TuiProcessConfig::disabled(),
            mcp_servers: Vec::new(),
            ui: TuiUiConfig::default(),
            launch_mode: LaunchMode::New,
            permission_mode: PermissionMode::default(),
            auto_fallback: AutoFallback::default(),
            skip_workspace_trust: true,
            model_cards: Arc::new(merry_app::model_cards::ModelCardRegistry::empty()),
        }
    }

    /// Injects an explicit in-memory model-card registry for embedded hosts
    /// without touching desktop XDG paths or process environment variables.
    #[must_use]
    pub fn with_model_card_registry(
        mut self,
        registry: Arc<merry_app::model_cards::ModelCardRegistry>,
    ) -> Self {
        self.model_cards = registry;
        self
    }

    #[must_use]
    pub fn model_cards(&self) -> Arc<merry_app::model_cards::ModelCardRegistry> {
        Arc::clone(&self.model_cards)
    }

    /// Overrides the durable memory root independently of `state_dir`.
    #[must_use]
    pub fn with_memory_dir(mut self, memory_dir: impl Into<PathBuf>) -> Self {
        self.memory_dir = Some(memory_dir.into());
        self
    }

    /// Disables durable cross-session memory for this session.
    #[must_use]
    pub fn without_durable_memory(mut self) -> Self {
        self.memory_dir = None;
        self
    }

    /// Sets the shell/process execution backend (local sandboxed/unrestricted,
    /// custom [`ProcessBackend`]/[`ProcessRunner`], or disabled).
    #[must_use]
    pub fn with_process(mut self, process: TuiProcessConfig) -> Self {
        self.process = process;
        self
    }

    /// Controls whether workspace tools (`apply_patch`) and local sandboxes may edit files.
    #[must_use]
    pub fn with_workspace_writable(mut self, writable: bool) -> Self {
        self.workspace_writable = writable;
        self
    }

    /// Attaches in-memory MCP server definitions discovered at startup.
    #[must_use]
    pub fn with_mcp_servers(mut self, servers: Vec<McpServerConfig>) -> Self {
        self.mcp_servers = servers;
        self
    }

    /// Sets pure UI appearance, theme, and keymap preferences.
    #[must_use]
    pub fn with_ui(mut self, ui: TuiUiConfig) -> Self {
        self.ui = ui;
        self
    }

    /// Controls whether startup opens a new session, picker, or specific saved session.
    #[must_use]
    pub fn with_launch_mode(mut self, launch_mode: LaunchMode) -> Self {
        self.launch_mode = launch_mode;
        self
    }

    /// Sets the permission review mode for tool and process actions.
    #[must_use]
    pub fn with_permission_mode(mut self, mode: PermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }

    /// Sets the fallback action when `PermissionMode::Auto` cannot auto-approve.
    #[must_use]
    pub fn with_auto_fallback(mut self, fallback: AutoFallback) -> Self {
        self.auto_fallback = fallback;
        self
    }

    /// Controls whether the first-run workspace trust prompt is skipped.
    #[must_use]
    pub fn with_skip_workspace_trust(mut self, skip: bool) -> Self {
        self.skip_workspace_trust = skip;
        self
    }

    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    #[must_use]
    pub fn memory_dir(&self) -> Option<&Path> {
        self.memory_dir.as_deref()
    }

    #[must_use]
    pub const fn workspace_writable(&self) -> bool {
        self.workspace_writable
    }

    #[must_use]
    pub fn provider(&self) -> &TuiProviderConfig {
        &self.provider
    }

    #[must_use]
    pub fn process(&self) -> &TuiProcessConfig {
        &self.process
    }

    #[must_use]
    pub fn mcp_servers(&self) -> &[McpServerConfig] {
        &self.mcp_servers
    }

    #[must_use]
    pub fn ui(&self) -> &TuiUiConfig {
        &self.ui
    }

    #[must_use]
    pub fn launch_mode(&self) -> &LaunchMode {
        &self.launch_mode
    }

    #[must_use]
    pub const fn permission_mode(&self) -> PermissionMode {
        self.permission_mode
    }

    #[must_use]
    pub const fn auto_fallback(&self) -> AutoFallback {
        self.auto_fallback
    }

    #[must_use]
    pub const fn skip_workspace_trust(&self) -> bool {
        self.skip_workspace_trust
    }
}

#[cfg(test)]
mod tests {
    use super::TuiProviderConfig;
    use merry::providers::OpenAiProtocol;
    use std::num::NonZeroU64;

    #[test]
    fn tui_provider_config_with_context_window_tokens_propagates_to_built_provider() {
        let initial = TuiProviderConfig::openai_compatible(
            "sk-test",
            Some("https://example.invalid/v1"),
            OpenAiProtocol::Responses,
            "gpt-4.1-mini",
        )
        .expect("valid provider config");
        let before = initial.primary_provider().expect("initial provider");
        assert_eq!(before.capabilities().max_input_tokens(), None);

        let override_tokens = NonZeroU64::new(64_000).expect("non-zero");
        let updated = initial.with_context_window_tokens(override_tokens);
        let after = updated.primary_provider().expect("updated provider");
        assert_eq!(
            after.capabilities().max_input_tokens(),
            Some(override_tokens.get())
        );
    }

    #[test]
    fn tui_provider_config_chatgpt_plan_reports_distinct_kind_and_display_name() {
        use crate::config::ConfiguredProviderKind;
        use merry::{AuthTokenError, BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh};
        use std::sync::Arc;

        struct StubTokenProvider;
        impl BearerTokenProvider for StubTokenProvider {
            fn bearer_token<'a>(&'a self, _refresh: BearerTokenRefresh) -> BearerTokenFuture<'a> {
                Box::pin(async { Ok::<_, AuthTokenError>("tok-test".to_owned()) })
            }
        }

        let chatgpt = TuiProviderConfig::chatgpt_plan(Arc::new(StubTokenProvider), "gpt-5.4")
            .expect("valid ChatGPT plan config")
            .with_base_url("https://example.invalid/v1")
            .expect("valid base url");
        assert_eq!(
            chatgpt.provider_kind(),
            Some(ConfiguredProviderKind::ChatGptPlan)
        );
        assert_eq!(chatgpt.display_name(), "ChatGPT");
        assert_eq!(chatgpt.openai_protocol(), None);
        assert_eq!(chatgpt.alias(), "chatgpt");

        let openai = TuiProviderConfig::openai_compatible(
            "sk-test",
            None,
            OpenAiProtocol::Responses,
            "gpt-5.4",
        )
        .expect("valid OpenAI config");
        assert_eq!(
            openai.provider_kind(),
            Some(ConfiguredProviderKind::OpenAiCompatible)
        );
        assert_eq!(openai.display_name(), "OpenAI");
        assert_eq!(openai.openai_protocol(), Some(OpenAiProtocol::Responses));
    }
}
