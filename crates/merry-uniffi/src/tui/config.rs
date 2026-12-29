//! UniFFI configuration types for launching Merry's interactive TUI on a virtual terminal.

use crate::{
    auth::{HostBearerTokenProvider, HostBearerTokenProviderAdapter},
    config::{
        GenerationConfigRecord, McpServerConfigRecord, OpenAiProtocolKind, ProviderConfig,
        build_mcp_server_configs, opt_u64_to_usize,
    },
    error::{self, MerryFfiError},
    tui::process::{HostProcessRunner, HostProcessRunnerAdapter},
};
use merry::{
    BearerTokenProvider, RuntimeModelRole, SessionId,
    providers::{
        AnthropicProvider, AnthropicProviderConfig, AnthropicSpeed, ModelName, ModelProvider,
        OpenAiProvider, OpenAiProviderConfig, OpenAiServiceTier,
    },
};
use merry_tui::{
    AutoFallback, ColorSupport, LaunchMode, PermissionMode, RuntimeRoleProviderConfig, SandboxMode,
    ThemePreset, TuiConfig, TuiProcessConfig, TuiProviderConfig, TuiUiConfig,
    VirtualTerminalConfig,
};
use std::{num::NonZeroU64, sync::Arc};

/// Color depth supported by the host terminal emulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TerminalColorSupport {
    TrueColor,
    Ansi256,
}

impl From<TerminalColorSupport> for ColorSupport {
    fn from(value: TerminalColorSupport) -> Self {
        match value {
            TerminalColorSupport::TrueColor => Self::TrueColor,
            TerminalColorSupport::Ansi256 => Self::Ansi256,
        }
    }
}

/// Built-in TUI theme presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TuiThemePreset {
    Sakura,
    Terminal,
    TokyoNight,
    CatppuccinMocha,
    Nord,
    PaperLight,
    Everforest,
    StarlightInk,
}

impl From<TuiThemePreset> for ThemePreset {
    fn from(value: TuiThemePreset) -> Self {
        match value {
            TuiThemePreset::Sakura => Self::Sakura,
            TuiThemePreset::Terminal => Self::Terminal,
            TuiThemePreset::TokyoNight => Self::TokyoNight,
            TuiThemePreset::CatppuccinMocha => Self::CatppuccinMocha,
            TuiThemePreset::Nord => Self::Nord,
            TuiThemePreset::PaperLight => Self::PaperLight,
            TuiThemePreset::Everforest => Self::Everforest,
            TuiThemePreset::StarlightInk => Self::StarlightInk,
        }
    }
}

/// Permission review mode for tool and process actions inside the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TuiPermissionMode {
    Auto,
    Ask,
    AlwaysApprove,
    Deny,
}

impl From<TuiPermissionMode> for PermissionMode {
    fn from(value: TuiPermissionMode) -> Self {
        match value {
            TuiPermissionMode::Auto => Self::Auto,
            TuiPermissionMode::Ask => Self::Ask,
            TuiPermissionMode::AlwaysApprove => Self::AlwaysApprove,
            TuiPermissionMode::Deny => Self::Deny,
        }
    }
}

/// Fallback behavior when `TuiPermissionMode::Auto` cannot approve an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TuiAutoFallback {
    Ask,
    Deny,
}

impl From<TuiAutoFallback> for AutoFallback {
    fn from(value: TuiAutoFallback) -> Self {
        match value {
            TuiAutoFallback::Ask => Self::Ask,
            TuiAutoFallback::Deny => Self::Deny,
        }
    }
}

/// Session launch mode when starting the interactive TUI.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum TuiLaunchMode {
    New,
    ResumePicker,
    ResumeSession { session_id: String },
}

impl TuiLaunchMode {
    fn to_merry(&self) -> Result<LaunchMode, MerryFfiError> {
        match self {
            Self::New => Ok(LaunchMode::New),
            Self::ResumePicker => Ok(LaunchMode::ResumePicker),
            Self::ResumeSession { session_id } => {
                let parsed = SessionId::new(session_id)
                    .map_err(|err| error::config_error(err.to_string()))?;
                Ok(LaunchMode::ResumeSession(parsed))
            }
        }
    }
}

/// Shell/process execution strategy for a virtual-terminal TUI session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TuiProcessMode {
    /// Disables shell execution (fail-closed) while keeping in-process workspace/MCP tools.
    Disabled,
    /// Delegates shell execution to the caller-supplied [`HostProcessRunner`] callback.
    HostCallback,
    /// Uses Merry's native local process backend without OS sandboxing.
    LocalUnrestricted,
    /// Uses Merry's native local process backend with OS workspace sandboxing
    /// (fails closed when the `sandbox` feature or platform support is unavailable).
    LocalSandboxed,
}

/// Virtual terminal dimensions and VT protocol toggles.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct VirtualTerminalOptions {
    pub cols: u16,
    pub rows: u16,
    pub color_support: Option<TerminalColorSupport>,
    pub mouse_capture: Option<bool>,
    pub kitty_keyboard: Option<bool>,
    pub emit_program_status: Option<bool>,
    pub input_channel_capacity: Option<u64>,
}

impl VirtualTerminalOptions {
    pub(crate) fn to_merry(&self) -> Result<VirtualTerminalConfig, MerryFfiError> {
        let mut config = VirtualTerminalConfig::new(self.cols, self.rows);
        if let Some(color) = self.color_support {
            config = config.with_color_support(ColorSupport::from(color));
        }
        if let Some(enabled) = self.mouse_capture {
            config = config.with_mouse_capture(enabled);
        }
        if let Some(enabled) = self.kitty_keyboard {
            config = config.with_kitty_keyboard(enabled);
        }
        if let Some(enabled) = self.emit_program_status {
            config = config.with_program_status(enabled);
        }
        if let Some(capacity) =
            opt_u64_to_usize("input_channel_capacity", self.input_channel_capacity)?
        {
            config = config.with_input_channel_capacity(capacity);
        }
        Ok(config)
    }
}

/// Complete host-injected launch configuration for [`super::MerryTuiSession`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TuiSessionConfig {
    pub workspace_root: String,
    pub state_dir: String,
    pub memory_dir: Option<String>,
    pub disable_durable_memory: bool,
    pub workspace_writable: bool,
    pub provider: ProviderConfig,
    pub provider_alias: Option<String>,
    pub generation: Option<GenerationConfigRecord>,
    pub compaction_provider: Option<ProviderConfig>,
    pub approval_review_provider: Option<ProviderConfig>,
    pub mcp_servers: Vec<McpServerConfigRecord>,
    pub theme_preset: Option<TuiThemePreset>,
    pub launch_mode: TuiLaunchMode,
    pub permission_mode: TuiPermissionMode,
    pub auto_fallback: TuiAutoFallback,
    pub skip_workspace_trust: bool,
    pub process_mode: TuiProcessMode,
}

impl TuiSessionConfig {
    pub(crate) fn to_merry(
        &self,
        process_runner: Option<Arc<dyn HostProcessRunner>>,
        token_provider: Option<Arc<dyn HostBearerTokenProvider>>,
    ) -> Result<TuiConfig, MerryFfiError> {
        if self.workspace_root.is_empty() {
            return Err(error::config_error("workspace_root must not be empty"));
        }
        if self.state_dir.is_empty() {
            return Err(error::config_error("state_dir must not be empty"));
        }
        self.provider.validate_feature_enabled()?;
        if let Some(compaction) = &self.compaction_provider {
            compaction.validate_feature_enabled()?;
        }
        if let Some(review) = &self.approval_review_provider {
            review.validate_feature_enabled()?;
        }
        let uses_chatgpt_plan = self.provider.requires_bearer_token_provider()
            || self
                .compaction_provider
                .as_ref()
                .is_some_and(ProviderConfig::requires_bearer_token_provider)
            || self
                .approval_review_provider
                .as_ref()
                .is_some_and(ProviderConfig::requires_bearer_token_provider);
        let adapted_token_provider: Option<Arc<dyn BearerTokenProvider>> =
            match (uses_chatgpt_plan, token_provider) {
                (true, Some(host)) => Some(Arc::new(HostBearerTokenProviderAdapter::new(host))),
                (true, None) => {
                    return Err(error::config_error(
                        "ChatGptPlan provider requires a HostBearerTokenProvider",
                    ));
                }
                (false, Some(_)) => {
                    return Err(error::config_error(
                        "token_provider was provided without a ChatGptPlan provider",
                    ));
                }
                (false, None) => None,
            };

        let mut provider = build_tui_provider(
            &self.provider,
            self.provider_alias.as_deref(),
            adapted_token_provider.as_ref(),
        )?;
        if let Some(generation) = &self.generation {
            provider = provider.with_generation(generation.to_merry()?);
        }
        if let Some(compaction) = &self.compaction_provider {
            let role = build_role_provider(
                RuntimeModelRole::ContextCompaction,
                compaction,
                adapted_token_provider.as_ref(),
            )?;
            provider = provider.with_context_compaction(role);
        }
        if let Some(review) = &self.approval_review_provider {
            let role = build_role_provider(
                RuntimeModelRole::ApprovalReview,
                review,
                adapted_token_provider.as_ref(),
            )?;
            provider = provider.with_approval_review(role);
        }

        let process = match self.process_mode {
            TuiProcessMode::Disabled => {
                if process_runner.is_some() {
                    return Err(error::config_error(
                        "process_runner was provided while process_mode is Disabled; select HostCallback",
                    ));
                }
                TuiProcessConfig::disabled()
            }
            TuiProcessMode::HostCallback => {
                let runner = process_runner.ok_or_else(|| {
                    error::config_error("process_mode HostCallback requires a HostProcessRunner")
                })?;
                TuiProcessConfig::from_runner(Arc::new(HostProcessRunnerAdapter::new(runner)))
            }
            TuiProcessMode::LocalUnrestricted => {
                if process_runner.is_some() {
                    return Err(error::config_error(
                        "process_runner cannot be combined with LocalUnrestricted",
                    ));
                }
                TuiProcessConfig::local(SandboxMode::Off)
            }
            TuiProcessMode::LocalSandboxed => {
                if process_runner.is_some() {
                    return Err(error::config_error(
                        "process_runner cannot be combined with LocalSandboxed",
                    ));
                }
                #[cfg(not(all(
                    feature = "sandbox",
                    any(target_os = "linux", target_os = "macos")
                )))]
                {
                    return Err(error::feature_disabled(
                        "sandbox",
                        "LocalSandboxed TUI process execution",
                    ));
                }
                #[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
                TuiProcessConfig::local(SandboxMode::Workspace)
            }
        };

        let mut ui = TuiUiConfig::default();
        if let Some(preset) = self.theme_preset {
            ui.theme.preset = Some(ThemePreset::from(preset));
        }

        let mut config = TuiConfig::new(&self.workspace_root, &self.state_dir, provider)
            .with_workspace_writable(self.workspace_writable)
            .with_process(process)
            .with_mcp_servers(build_mcp_server_configs(&self.mcp_servers)?)
            .with_ui(ui)
            .with_launch_mode(self.launch_mode.to_merry()?)
            .with_permission_mode(PermissionMode::from(self.permission_mode))
            .with_auto_fallback(AutoFallback::from(self.auto_fallback))
            .with_skip_workspace_trust(self.skip_workspace_trust);

        if self.disable_durable_memory {
            config = config.without_durable_memory();
        } else if let Some(memory_dir) = &self.memory_dir {
            config = config.with_memory_dir(memory_dir);
        }

        Ok(config)
    }
}

macro_rules! custom_tui {
    ($cfg:expr, $ctor:path, $model:expr, $alias:expr, $c:expr $(, $fallible:ident)?) => {{
        let mut cfg = $cfg.with_provider_name($alias).map_err(|e| error::config_error(e.to_string()))?;
        if let Some(u) = $c.base_url { cfg = cfg.with_base_url(u).map_err(|e| error::provider_error(e.to_string()))?; }
        if let Some(nz) = $c.context_window_tokens.and_then(NonZeroU64::new) { cfg = cfg.with_context_window_tokens(nz); }
        if let Some(p) = $c.proxy { cfg = cfg.with_proxy_policy(p); }
        if let Some(f) = $c.files_api_enabled { cfg = cfg.with_files_api_enabled(f); }
        if let Some(h) = $c.headers { cfg = custom_tui!(@ext cfg.with_headers(h) $(, $fallible)?); }
        if let Some(b) = $c.extra_body { cfg = custom_tui!(@ext cfg.with_extra_body(b) $(, $fallible)?); }
        let model = ModelName::new($model).map_err(|e| error::provider_error(e.to_string()))?;
        let built: Arc<dyn ModelProvider> = Arc::new($ctor(cfg).map_err(|e| error::provider_error(e.to_string()))?);
        TuiProviderConfig::from_provider(built, model).with_alias($alias).map_err(|e| error::config_error(e.to_string()))
    }};
    (@ext $e:expr, fallible_ext) => { $e.map_err(|e| error::config_error(e.to_string()))? };
    (@ext $e:expr) => { $e };
}

fn with_openai_tier(
    mut cfg: OpenAiProviderConfig,
    tier: Option<&str>,
) -> Result<OpenAiProviderConfig, MerryFfiError> {
    if let Some(t) = tier {
        let parsed = OpenAiServiceTier::new(t).map_err(|e| error::config_error(e.to_string()))?;
        cfg = cfg
            .with_service_tier(Some(parsed))
            .map_err(|e| error::config_error(e.to_string()))?;
    }
    Ok(cfg)
}

fn build_tui_provider(
    config: &ProviderConfig,
    alias: Option<&str>,
    token_provider: Option<&Arc<dyn BearerTokenProvider>>,
) -> Result<TuiProviderConfig, MerryFfiError> {
    let pe = |e: &dyn std::fmt::Display| error::provider_error(e.to_string());
    let ce = |e: &dyn std::fmt::Display| error::config_error(e.to_string());
    let c = config.parse_common()?;
    let default_alias = match config {
        ProviderConfig::OpenAiCompatible { .. } => "openai",
        ProviderConfig::Anthropic { .. } => "anthropic",
        ProviderConfig::ChatGptPlan { .. } => "chatgpt",
        ProviderConfig::Gemini { .. } => "gemini",
    };
    let eff_alias = alias.unwrap_or(default_alias);
    let mut provider = match config {
        ProviderConfig::OpenAiCompatible {
            api_key,
            model,
            protocol,
            ..
        } => {
            let proto = protocol.unwrap_or(OpenAiProtocolKind::Responses).to_merry();
            if c.files_api_enabled.is_some() {
                let cfg = OpenAiProviderConfig::new(api_key)
                    .map_err(|e| pe(&e))?
                    .with_protocol(proto)
                    .map_err(|e| pe(&e))?;
                return custom_tui!(
                    with_openai_tier(cfg, c.tier)?,
                    OpenAiProvider::new,
                    model,
                    eff_alias,
                    c,
                    fallible_ext
                );
            }
            TuiProviderConfig::openai_compatible(api_key, c.base_url, proto, model)
                .map_err(|e| pe(&e))?
        }
        ProviderConfig::Anthropic { api_key, model, .. } => {
            if c.files_api_enabled.is_some() {
                let mut cfg = AnthropicProviderConfig::new(api_key).map_err(|e| pe(&e))?;
                if let Some(s) = c.tier {
                    cfg = cfg.with_speed(Some(AnthropicSpeed::new(s).map_err(|e| ce(&e))?));
                }
                return custom_tui!(cfg, AnthropicProvider::new, model, eff_alias, c);
            }
            TuiProviderConfig::anthropic(api_key, c.base_url, model).map_err(|e| pe(&e))?
        }
        ProviderConfig::ChatGptPlan { model, .. } => {
            let tp = token_provider.ok_or_else(|| {
                error::config_error("ChatGptPlan provider requires a HostBearerTokenProvider")
            })?;
            if c.files_api_enabled.is_some() {
                let cfg = OpenAiProviderConfig::chatgpt_plan(Arc::clone(tp)).map_err(|e| pe(&e))?;
                return custom_tui!(
                    with_openai_tier(cfg, c.tier)?,
                    OpenAiProvider::new,
                    model,
                    eff_alias,
                    c,
                    fallible_ext
                );
            }
            let mut built =
                TuiProviderConfig::chatgpt_plan(Arc::clone(tp), model).map_err(|e| pe(&e))?;
            if let Some(u) = c.base_url {
                built = built.with_base_url(u).map_err(|e| pe(&e))?;
            }
            built
        }
        #[cfg(feature = "gemini")]
        ProviderConfig::Gemini {
            api_key,
            model,
            thinking_budget,
            ..
        } => {
            if thinking_budget.is_some() || c.files_api_enabled.is_some() {
                let cfg = merry::providers::GeminiProviderConfig::new(api_key)
                    .map_err(|e| pe(&e))?
                    .with_thinking_budget(*thinking_budget);
                return custom_tui!(
                    cfg,
                    merry::providers::GeminiProvider::new,
                    model,
                    eff_alias,
                    c
                );
            }
            TuiProviderConfig::gemini(api_key, c.base_url, model).map_err(|e| pe(&e))?
        }
        #[cfg(not(feature = "gemini"))]
        ProviderConfig::Gemini { .. } => {
            return Err(error::feature_disabled("gemini", "Gemini provider"));
        }
    };
    if let Some(t) = c.tier {
        provider = provider.with_tier(Some(t)).map_err(|e| ce(&e))?;
    }
    if let Some(p) = c.proxy {
        provider = provider.with_proxy_policy(p);
    }
    if let Some(h) = c.headers {
        provider = provider.with_headers(h).map_err(|e| ce(&e))?;
    }
    if let Some(b) = c.extra_body {
        provider = provider.with_extra_body(b).map_err(|e| ce(&e))?;
    }
    if let Some(nz) = c.context_window_tokens.and_then(NonZeroU64::new) {
        provider = provider.with_context_window_tokens(nz);
    }
    if let Some(a) = alias {
        provider = provider.with_alias(a).map_err(|e| ce(&e))?;
    }
    Ok(provider)
}

fn build_role_provider(
    role: RuntimeModelRole,
    config: &ProviderConfig,
    token_provider: Option<&Arc<dyn BearerTokenProvider>>,
) -> Result<RuntimeRoleProviderConfig, MerryFfiError> {
    let tui_provider = build_tui_provider(config, None, token_provider)?;
    let primary = tui_provider
        .primary_provider()
        .map_err(|err| error::provider_error(err.to_string()))?;
    RuntimeRoleProviderConfig::new(role, primary, tui_provider.primary_model().clone())
        .map_err(|err| error::config_error(err.to_string()))
}
