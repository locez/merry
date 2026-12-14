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
    pub copy_button_position: CopyButtonPosition,
    pub provider_aliases: Vec<String>,
    pub provider_kinds: BTreeMap<String, ConfiguredProviderKind>,
    pub provider_protocols: BTreeMap<String, OpenAiProtocol>,
    pub provider_models: BTreeMap<String, String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_efforts: BTreeMap<String, ReasoningEffort>,
    pub provider_tier_specs: BTreeMap<String, ProviderTierSpec>,
    pub provider_tiers: BTreeMap<String, &'static str>,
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
            copy_button_position: CopyButtonPosition::default(),
            provider_aliases: Vec::new(),
            provider_kinds: BTreeMap::new(),
            provider_protocols: BTreeMap::new(),
            provider_models: BTreeMap::new(),
            provider: None,
            model: None,
            reasoning_efforts: BTreeMap::new(),
            provider_tier_specs: BTreeMap::new(),
            provider_tiers: BTreeMap::new(),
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
        let mut provider_kinds = BTreeMap::new();
        let mut provider_protocols = BTreeMap::new();
        let mut provider_models = BTreeMap::new();
        let mut reasoning_efforts = BTreeMap::new();
        let mut provider_tier_specs = BTreeMap::new();
        let mut provider_tiers = BTreeMap::new();
        for alias in &provider_aliases {
            if let Ok(profile) = config.provider_profile(alias) {
                provider_kinds.insert(alias.clone(), profile.kind());
                provider_tier_specs.insert(alias.clone(), profile.tier_spec());
                if let Some(protocol) = profile.protocol() {
                    provider_protocols.insert(alias.clone(), protocol);
                }
                if let Some(model) = profile.default_model() {
                    provider_models.insert(alias.clone(), model.as_str().to_owned());
                }
            }
            if let Some(reasoning_effort) = config.effective_provider_reasoning_effort(alias)? {
                reasoning_efforts.insert(alias.clone(), reasoning_effort);
            }
            if let Some(tier) = config.effective_provider_tier(alias)? {
                provider_tiers.insert(alias.clone(), tier);
            }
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
                    .and_then(|alias| provider_models.get(alias).cloned())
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
            copy_button_position: tui.copy_button_position,
            provider_aliases,
            provider_kinds,
            provider_protocols,
            provider_models,
            provider: effective_default_provider,
            model: effective_default_model,
            reasoning_efforts,
            provider_tier_specs,
            provider_tiers,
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
        self.reasoning_efforts.get(provider)
    }

    pub fn tier_spec_for_provider(&self, provider: Option<&str>) -> Option<ProviderTierSpec> {
        let provider = provider.or(self.provider.as_deref())?;
        self.provider_tier_specs.get(provider).copied()
    }

    pub fn tier_for_provider(&self, provider: Option<&str>) -> Option<&'static str> {
        let provider = provider.or(self.provider.as_deref())?;
        self.provider_tiers.get(provider).copied()
    }

    pub fn provider_kind(&self, provider: Option<&str>) -> Option<ConfiguredProviderKind> {
        let provider = provider.or(self.provider.as_deref())?;
        self.provider_kinds.get(provider).copied()
    }

    pub fn provider_protocol(&self, provider: Option<&str>) -> Option<OpenAiProtocol> {
        let provider = provider.or(self.provider.as_deref())?;
        self.provider_protocols.get(provider).copied()
    }

    pub fn default_model_for_provider(&self, provider: Option<&str>) -> Option<&str> {
        let provider = provider.or(self.provider.as_deref())?;
        if self.provider.as_deref() == Some(provider)
            && let Some(model) = self.model.as_deref()
        {
            return Some(model);
        }
        self.provider_models.get(provider).map(String::as_str)
    }
}
