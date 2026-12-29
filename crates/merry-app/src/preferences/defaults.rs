use super::{RoleModelOverride, SubagentLimitBehaviorPref};
use crate::{
    coding::{AutoFallback, PermissionMode, SandboxMode, TuiFlagOverrides},
    config::{
        BrandMarkMode, ConfiguredProviderKind, CopyButtonPosition, DEFAULT_MAX_READING_WIDTH,
        DEFAULT_MOUSE_SCROLL_LINES, HeaderItemKind, TextSizingMode, ThemePreset,
    },
};
use merry::permissions::{CapabilityPolicy, HostIntegration};
use merry::providers::{OpenAiProtocol, ProviderTierSpec, ReasoningEffort};
use std::collections::BTreeMap;

const DEFAULT_MAX_PARALLEL_TOOL_CALLS: usize = 8;
pub const BUILTIN_SUBAGENT_ROLES: [&str; 3] = ["explore", "coder", "review"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentRoleDefaults {
    pub enabled: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub max_model_turns: Option<u32>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderDefaults {
    pub kind: Option<ConfiguredProviderKind>,
    pub protocol: Option<OpenAiProtocol>,
    pub default_model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub tier_spec: Option<ProviderTierSpec>,
    pub tier: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiSettingsDefaults {
    pub theme_preset: ThemePreset,
    pub transparent_background: bool,
    pub animations: bool,
    pub brand_mark: BrandMarkMode,
    pub max_reading_width: u16,
    pub text_sizing: TextSizingMode,
    pub header_items: Vec<HeaderItemKind>,
    pub mouse_scroll_lines: usize,
    pub show_successful_command_output: bool,
    pub show_tips: bool,
    pub copy_button_position: CopyButtonPosition,
    pub provider_aliases: Vec<String>,
    pub providers: BTreeMap<String, ProviderDefaults>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub context_compaction_model: Option<(String, String)>,
    pub approval_review_model: Option<(String, String)>,
    pub context_window_tokens: u64,
    pub subagents_enabled: bool,
    pub subagent_max_threads: usize,
    pub subagent_limit_behavior: SubagentLimitBehaviorPref,
    pub subagent_default_model: RoleModelOverride,
    pub subagent_role_names: Vec<String>,
    pub subagent_roles: BTreeMap<String, SubagentRoleDefaults>,
    pub max_parallel_tool_calls: usize,
    pub wait_on_quota_exhausted: bool,
    pub auto_compaction_enabled: bool,
    pub compaction_strategy: String,
    pub retained_model_turns: usize,
    pub sandbox: SandboxMode,
    pub permission_mode: PermissionMode,
    pub auto_fallback: AutoFallback,
    pub explicit_cli_flags: TuiFlagOverrides,
    pub network_policy: CapabilityPolicy,
    pub ssh_agent: CapabilityPolicy,
    pub gpg_agent: CapabilityPolicy,
    pub dbus: CapabilityPolicy,
}

impl Default for TuiSettingsDefaults {
    fn default() -> Self {
        let limits = merry::coding::SubagentConfig::default();
        let compaction = merry::CompactionConfig::default();
        let subagent_role_names = BUILTIN_SUBAGENT_ROLES
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        let subagent_roles = subagent_role_names
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    SubagentRoleDefaults {
                        enabled: true,
                        ..SubagentRoleDefaults::default()
                    },
                )
            })
            .collect();
        Self {
            theme_preset: ThemePreset::default(),
            transparent_background: false,
            animations: true,
            brand_mark: BrandMarkMode::default(),
            max_reading_width: DEFAULT_MAX_READING_WIDTH,
            text_sizing: TextSizingMode::default(),
            header_items: HeaderItemKind::DEFAULT_ITEMS.to_vec(),
            mouse_scroll_lines: DEFAULT_MOUSE_SCROLL_LINES,
            show_successful_command_output: true,
            show_tips: true,
            copy_button_position: CopyButtonPosition::default(),
            provider_aliases: Vec::new(),
            providers: BTreeMap::new(),
            provider: None,
            model: None,
            context_compaction_model: None,
            approval_review_model: None,
            context_window_tokens: merry::coding::DEFAULT_CONTEXT_WINDOW_FALLBACK_TOKENS,
            subagents_enabled: true,
            subagent_max_threads: limits.max_threads(),
            subagent_limit_behavior: limits.limit_behavior().into(),
            subagent_default_model: RoleModelOverride::default(),
            subagent_role_names,
            subagent_roles,
            max_parallel_tool_calls: DEFAULT_MAX_PARALLEL_TOOL_CALLS,
            wait_on_quota_exhausted: false,
            auto_compaction_enabled: true,
            compaction_strategy: "Balanced".to_owned(),
            retained_model_turns: compaction.policy().retained_model_turns(),
            sandbox: SandboxMode::default(),
            permission_mode: PermissionMode::default(),
            auto_fallback: AutoFallback::default(),
            explicit_cli_flags: TuiFlagOverrides::default(),
            network_policy: CapabilityPolicy::Ask,
            ssh_agent: CapabilityPolicy::Ask,
            gpg_agent: CapabilityPolicy::Ask,
            dbus: CapabilityPolicy::Ask,
        }
    }
}

impl TuiSettingsDefaults {
    pub fn from_config(
        config: Option<&crate::config::MerryConfig>,
    ) -> Result<Self, crate::config::ConfigError> {
        let Some(config) = config else {
            return Ok(Self::default());
        };
        let default_provider = config.configured_default_provider()?;
        let provider_aliases = config.provider_aliases();
        let mut providers = BTreeMap::new();
        for alias in &provider_aliases {
            let mut defaults = ProviderDefaults::default();
            if let Ok(profile) = config.provider_profile(alias) {
                defaults.kind = Some(profile.kind());
                let spec = profile.tier_spec();
                defaults.tier_spec = (!spec.options.is_empty()).then_some(spec);
                defaults.protocol = profile.protocol();
                defaults.default_model = profile.default_model().map(|m| m.as_str().to_owned());
            }
            defaults.reasoning_effort = config.effective_provider_reasoning_effort(alias)?;
            defaults.tier = config.effective_provider_tier(alias)?;
            providers.insert(alias.clone(), defaults);
        }
        let runtime_models = config.runtime_models()?;
        let subagents = config.subagents_config()?;
        let mut subagent_role_names: Vec<String> = BUILTIN_SUBAGENT_ROLES
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        for name in subagents.roles().keys() {
            if !subagent_role_names.iter().any(|existing| existing == name) {
                subagent_role_names.push(name.clone());
            }
        }
        let mut subagent_roles = BTreeMap::new();
        for name in &subagent_role_names {
            let role_cfg = subagents.roles().get(name);
            let toggled = subagents.toggle().get(name).copied();
            let enabled = toggled
                .or_else(|| role_cfg.and_then(|cfg| cfg.enabled))
                .unwrap_or(true);
            subagent_roles.insert(
                name.clone(),
                SubagentRoleDefaults {
                    enabled,
                    provider: role_cfg.and_then(|cfg| cfg.provider.clone()),
                    model: role_cfg.and_then(|cfg| cfg.model.clone()),
                    reasoning_effort: role_cfg.and_then(|cfg| cfg.reasoning_effort.clone()),
                    max_model_turns: role_cfg.and_then(|cfg| cfg.max_model_turns),
                    timeout_secs: role_cfg.and_then(|cfg| cfg.timeout_secs),
                },
            );
        }
        let subagent_default_model = RoleModelOverride {
            provider: subagents.default_config().provider.clone(),
            model: subagents.default_config().model.clone(),
            reasoning_effort: subagents.default_config().reasoning_effort.clone(),
        };
        let auto_compaction = config.automatic_compaction_config()?;
        let tui = config.tui_config()?;
        let theme_preset = tui.theme.preset.unwrap_or_default();
        let transparent_background = tui.theme.transparent.unwrap_or(false);
        let cli_defaults = config.cli_defaults()?;
        let max_parallel_tool_calls = config
            .max_parallel_tool_calls()?
            .map_or(DEFAULT_MAX_PARALLEL_TOOL_CALLS, std::num::NonZeroUsize::get);
        let wait_on_quota_exhausted = config
            .provider_retry_policy()?
            .is_some_and(merry::providers::ModelRetryPolicy::quota_wait_enabled);
        let effective_default_provider = default_provider
            .as_ref()
            .map(|provider| provider.alias.clone())
            .or_else(|| match provider_aliases.as_slice() {
                [sole] => Some(sole.clone()),
                _ => None,
            });
        let effective_default_model = default_provider
            .as_ref()
            .map(|provider| provider.model.clone())
            .or_else(|| {
                effective_default_provider
                    .as_deref()
                    .and_then(|alias| providers.get(alias))
                    .and_then(|defaults| defaults.default_model.clone())
            });
        Ok(Self {
            theme_preset,
            transparent_background,
            animations: tui.animations,
            brand_mark: tui.brand_mark,
            max_reading_width: tui.max_reading_width,
            text_sizing: tui.text_sizing,
            header_items: tui.header_items,
            mouse_scroll_lines: tui.mouse_scroll_lines,
            show_successful_command_output: tui.show_successful_command_output,
            show_tips: tui.show_tips,
            copy_button_position: tui.copy_button_position,
            provider_aliases,
            providers,
            provider: effective_default_provider,
            model: effective_default_model,
            context_compaction_model: runtime_models
                .context_compaction
                .map(|model| (model.provider, model.model)),
            approval_review_model: runtime_models
                .approval_review
                .map(|model| (model.provider, model.model)),
            context_window_tokens: merry::coding::DEFAULT_CONTEXT_WINDOW_FALLBACK_TOKENS,
            subagents_enabled: subagents.is_enabled(),
            subagent_max_threads: subagents.limits().max_threads(),
            subagent_limit_behavior: subagents.limits().limit_behavior().into(),
            subagent_default_model,
            subagent_role_names,
            subagent_roles,
            max_parallel_tool_calls,
            wait_on_quota_exhausted,
            auto_compaction_enabled: auto_compaction.is_enabled(),
            compaction_strategy: "Config".to_owned(),
            retained_model_turns: auto_compaction.policy().retained_model_turns(),
            sandbox: cli_defaults.sandbox().unwrap_or_default(),
            permission_mode: cli_defaults.permission_mode().unwrap_or_default(),
            auto_fallback: cli_defaults.auto_fallback().unwrap_or_default(),
            explicit_cli_flags: TuiFlagOverrides::default(),
            network_policy: config.network_policy(),
            ssh_agent: config.host_integration_policy(HostIntegration::SshAgent),
            gpg_agent: config.host_integration_policy(HostIntegration::GpgAgent),
            dbus: config.host_integration_policy(HostIntegration::SessionBus),
        })
    }

    pub fn with_explicit_cli_flags(mut self, flags: TuiFlagOverrides) -> Self {
        self.explicit_cli_flags = flags;
        self
    }

    pub fn reasoning_effort_for_provider(
        &self,
        provider: Option<&str>,
    ) -> Option<&ReasoningEffort> {
        let provider = provider.or(self.provider.as_deref())?;
        self.providers
            .get(provider)
            .and_then(|defaults| defaults.reasoning_effort.as_ref())
    }

    pub fn tier_spec_for_provider(&self, provider: Option<&str>) -> Option<ProviderTierSpec> {
        let provider = provider.or(self.provider.as_deref())?;
        self.providers
            .get(provider)
            .and_then(|defaults| defaults.tier_spec)
    }

    pub fn tier_for_provider(&self, provider: Option<&str>) -> Option<&'static str> {
        let provider = provider.or(self.provider.as_deref())?;
        self.providers
            .get(provider)
            .and_then(|defaults| defaults.tier)
    }

    pub fn provider_kind(&self, provider: Option<&str>) -> Option<ConfiguredProviderKind> {
        let provider = provider.or(self.provider.as_deref())?;
        self.providers
            .get(provider)
            .and_then(|defaults| defaults.kind)
    }

    pub fn provider_protocol(&self, provider: Option<&str>) -> Option<OpenAiProtocol> {
        let provider = provider.or(self.provider.as_deref())?;
        self.providers
            .get(provider)
            .and_then(|defaults| defaults.protocol)
    }

    pub fn default_model_for_provider(&self, provider: Option<&str>) -> Option<&str> {
        let provider = provider.or(self.provider.as_deref())?;
        if self.provider.as_deref() == Some(provider)
            && let Some(model) = self.model.as_deref()
        {
            return Some(model);
        }
        self.providers
            .get(provider)
            .and_then(|defaults| defaults.default_model.as_deref())
    }
}
