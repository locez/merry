//! Schema version migration for persisted `tui-preferences.toml` (V1/V2/V3 -> V4).

use super::{
    CodeTheme, CompactionStrategy, PREFERENCES_VERSION, PreferencesError, RoleModelOverride,
    SubagentLimitBehaviorPref, SubagentRolePreferenceOverride, TuiModelState,
    TuiPermissionPreferences, TuiPreferences, TuiProviderState,
};
use crate::config::{
    BrandMarkMode, CopyButtonPosition, HeaderItemKind, TextSizingMode, ThemePreset,
};
use merry::providers::{AnthropicSpeed, OpenAiServiceTier, ReasoningEffort};
use serde::Deserialize;
use std::{collections::BTreeMap, num::NonZeroU64};

#[derive(Debug, Deserialize)]
pub(super) struct PreferencesVersion {
    #[serde(default = "legacy_preferences_version")]
    pub(super) version: u32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredTuiProviderStateV3 {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    service_tier: Option<OpenAiServiceTier>,
    #[serde(default)]
    speed: Option<AnthropicSpeed>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredTuiPreferencesV3 {
    #[serde(default = "legacy_preferences_version")]
    version: u32,
    #[serde(default)]
    code_theme: CodeTheme,
    #[serde(default)]
    theme_preset: Option<ThemePreset>,
    #[serde(default)]
    transparent_background: Option<bool>,
    #[serde(default)]
    animations: Option<bool>,
    #[serde(default)]
    brand_mark: Option<BrandMarkMode>,
    #[serde(default)]
    max_reading_width: Option<u16>,
    #[serde(default)]
    text_sizing: Option<TextSizingMode>,
    #[serde(default)]
    header_items: Option<Vec<HeaderItemKind>>,
    #[serde(default)]
    mouse_scroll_lines: Option<usize>,
    #[serde(default)]
    show_successful_command_output: Option<bool>,
    #[serde(default)]
    copy_button_position: Option<CopyButtonPosition>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    provider_states: BTreeMap<String, StoredTuiProviderStateV3>,
    #[serde(default)]
    context_compaction_model: Option<RoleModelOverride>,
    #[serde(default)]
    approval_review_model: Option<RoleModelOverride>,
    #[serde(default)]
    subagent_default_model: Option<RoleModelOverride>,
    #[serde(default)]
    subagent_roles: BTreeMap<String, SubagentRolePreferenceOverride>,
    #[serde(default)]
    context_window_tokens: Option<u64>,
    #[serde(default)]
    auto_compaction_enabled: Option<bool>,
    #[serde(default)]
    compaction_strategy: Option<CompactionStrategy>,
    #[serde(default)]
    retained_model_turns: Option<usize>,
    #[serde(default)]
    subagents_enabled: Option<bool>,
    #[serde(default)]
    subagent_max_threads: Option<usize>,
    #[serde(default)]
    subagent_limit_behavior: Option<SubagentLimitBehaviorPref>,
    #[serde(default)]
    max_parallel_tool_calls: Option<usize>,
    #[serde(default)]
    permissions: TuiPermissionPreferences,
    #[serde(default)]
    keymap: BTreeMap<String, String>,
}

impl StoredTuiPreferencesV3 {
    pub(super) fn migrate(
        self,
        default_provider: Option<&str>,
        default_model_lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<TuiPreferences, PreferencesError> {
        if self.version != 3 {
            return Err(PreferencesError::UnsupportedVersion {
                path_version: self.version,
                supported_version: PREFERENCES_VERSION,
            });
        }
        let global_window = match self.context_window_tokens {
            Some(0) => {
                return Err(PreferencesError::Invalid(
                    "context_window_tokens must be greater than zero".to_owned(),
                ));
            }
            Some(tokens) => NonZeroU64::new(tokens),
            None => None,
        };

        let mut provider_states = BTreeMap::new();
        for (alias, state_v3) in self.provider_states {
            let mut models = BTreeMap::new();
            if let Some(effort) = state_v3.reasoning_effort {
                let target_model = state_v3
                    .model
                    .clone()
                    .or_else(|| default_model_lookup(&alias));
                if let Some(model) = target_model {
                    models.insert(
                        model,
                        TuiModelState {
                            context_window_tokens: None,
                            reasoning_effort: Some(effort),
                        },
                    );
                } else {
                    tracing::debug!(
                        provider = %alias,
                        "dropping unanchored v3 provider reasoning_effort without known model"
                    );
                }
            }
            let migrated_state = TuiProviderState {
                model: state_v3.model,
                service_tier: state_v3.service_tier,
                speed: state_v3.speed,
                models,
            };
            if !migrated_state.is_empty() {
                provider_states.insert(alias, migrated_state);
            }
        }

        if let Some(tokens) = global_window {
            let active_provider = self.provider.as_deref().or(default_provider);
            let active_model = active_provider.and_then(|alias| {
                provider_states
                    .get(alias)
                    .and_then(|s| s.model.clone())
                    .or_else(|| default_model_lookup(alias))
            });
            if let (Some(alias), Some(model)) = (active_provider, active_model) {
                provider_states
                    .entry(alias.to_owned())
                    .or_default()
                    .models
                    .entry(model)
                    .or_default()
                    .context_window_tokens = Some(tokens);
            } else {
                tracing::debug!(
                    tokens = tokens.get(),
                    "dropping unanchored v3 global context_window_tokens without known provider/model"
                );
            }
        }

        let preferences = TuiPreferences {
            version: PREFERENCES_VERSION,
            code_theme: self.code_theme,
            theme_preset: self.theme_preset,
            transparent_background: self.transparent_background,
            animations: self.animations,
            brand_mark: self.brand_mark,
            max_reading_width: self.max_reading_width,
            text_sizing: self.text_sizing,
            header_items: self.header_items,
            mouse_scroll_lines: self.mouse_scroll_lines,
            show_successful_command_output: self.show_successful_command_output,
            copy_button_position: self.copy_button_position,
            provider: self.provider,
            provider_states,
            context_compaction_model: self.context_compaction_model,
            approval_review_model: self.approval_review_model,
            subagent_default_model: self.subagent_default_model,
            subagent_roles: self.subagent_roles,
            auto_compaction_enabled: self.auto_compaction_enabled,
            compaction_strategy: self.compaction_strategy,
            retained_model_turns: self.retained_model_turns,
            subagents_enabled: self.subagents_enabled,
            subagent_max_threads: self.subagent_max_threads,
            subagent_limit_behavior: self.subagent_limit_behavior,
            max_parallel_tool_calls: self.max_parallel_tool_calls,
            wait_on_quota_exhausted: None,
            permissions: self.permissions,
            keymap: self.keymap,
        };
        preferences.validate()?;
        Ok(preferences)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredTuiPreferencesV2 {
    #[serde(default = "legacy_preferences_version")]
    version: u32,
    #[serde(default)]
    code_theme: CodeTheme,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    models: BTreeMap<String, String>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    context_window_tokens: Option<u64>,
    #[serde(default)]
    auto_compaction_enabled: Option<bool>,
    #[serde(default)]
    compaction_strategy: Option<CompactionStrategy>,
    #[serde(default)]
    subagents_enabled: Option<bool>,
    #[serde(default)]
    subagent_max_threads: Option<usize>,
}

impl StoredTuiPreferencesV2 {
    pub(super) fn migrate(
        self,
        default_provider: Option<&str>,
        default_model_lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<TuiPreferences, PreferencesError> {
        if self.version != 2 {
            return Err(PreferencesError::UnsupportedVersion {
                path_version: self.version,
                supported_version: PREFERENCES_VERSION,
            });
        }
        LegacyPreferencesMigration {
            provider: self.provider,
            models: self.models,
            reasoning_effort: self.reasoning_effort,
            code_theme: self.code_theme,
            context_window_tokens: self.context_window_tokens,
            auto_compaction_enabled: self.auto_compaction_enabled,
            compaction_strategy: self.compaction_strategy,
            subagents_enabled: self.subagents_enabled,
            subagent_max_threads: self.subagent_max_threads,
        }
        .into_preferences(default_provider, default_model_lookup)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LegacyTuiPreferences {
    #[serde(default = "legacy_preferences_version")]
    version: u32,
    #[serde(default)]
    code_theme: CodeTheme,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    subagents_enabled: Option<bool>,
    #[serde(default)]
    subagent_max_threads: Option<usize>,
}

impl LegacyTuiPreferences {
    pub(super) fn migrate(
        self,
        default_provider: Option<&str>,
        default_model_lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<TuiPreferences, PreferencesError> {
        if self.version != 1 {
            return Err(PreferencesError::UnsupportedVersion {
                path_version: self.version,
                supported_version: PREFERENCES_VERSION,
            });
        }
        let mut models = BTreeMap::new();
        if let Some(model) = self.model {
            let provider = self
                .provider
                .as_deref()
                .or(default_provider)
                .ok_or_else(|| {
                    PreferencesError::Invalid(
                        "version 1 model preference cannot migrate without a provider".to_owned(),
                    )
                })?;
            models.insert(provider.to_owned(), model);
        }
        LegacyPreferencesMigration {
            provider: self.provider,
            models,
            reasoning_effort: self.reasoning_effort,
            code_theme: self.code_theme,
            context_window_tokens: None,
            auto_compaction_enabled: None,
            compaction_strategy: None,
            subagents_enabled: self.subagents_enabled,
            subagent_max_threads: self.subagent_max_threads,
        }
        .into_preferences(default_provider, default_model_lookup)
    }
}

struct LegacyPreferencesMigration {
    provider: Option<String>,
    models: BTreeMap<String, String>,
    reasoning_effort: Option<ReasoningEffort>,
    code_theme: CodeTheme,
    context_window_tokens: Option<u64>,
    auto_compaction_enabled: Option<bool>,
    compaction_strategy: Option<CompactionStrategy>,
    subagents_enabled: Option<bool>,
    subagent_max_threads: Option<usize>,
}

impl LegacyPreferencesMigration {
    fn into_preferences(
        self,
        default_provider: Option<&str>,
        default_model_lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<TuiPreferences, PreferencesError> {
        let mut provider_states = self
            .models
            .into_iter()
            .map(|(provider, model)| {
                (
                    provider,
                    StoredTuiProviderStateV3 {
                        model: Some(model),
                        ..StoredTuiProviderStateV3::default()
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        if let Some(reasoning_effort) = self.reasoning_effort
            && let Some(provider) = self.provider.as_deref().or(default_provider)
        {
            provider_states
                .entry(provider.to_owned())
                .or_default()
                .reasoning_effort = Some(reasoning_effort);
        }
        StoredTuiPreferencesV3 {
            version: 3,
            code_theme: self.code_theme,
            theme_preset: None,
            transparent_background: None,
            animations: None,
            brand_mark: None,
            max_reading_width: None,
            text_sizing: None,
            header_items: None,
            mouse_scroll_lines: None,
            show_successful_command_output: None,
            copy_button_position: None,
            provider: self.provider,
            provider_states,
            context_compaction_model: None,
            approval_review_model: None,
            subagent_default_model: None,
            subagent_roles: BTreeMap::new(),
            context_window_tokens: self.context_window_tokens,
            auto_compaction_enabled: self.auto_compaction_enabled,
            compaction_strategy: self.compaction_strategy,
            retained_model_turns: None,
            subagents_enabled: self.subagents_enabled,
            subagent_max_threads: self.subagent_max_threads,
            subagent_limit_behavior: None,
            max_parallel_tool_calls: None,
            permissions: TuiPermissionPreferences::default(),
            keymap: BTreeMap::new(),
        }
        .migrate(default_provider, default_model_lookup)
    }
}

fn legacy_preferences_version() -> u32 {
    1
}
