//! Settings display formatting and token-count parsing for [`TuiState`].

use super::TuiState;
use crate::{
    config::BrandMarkMode,
    tui::{
        overlay::SettingItem,
        preferences::{CompactionStrategy, SubagentLimitBehaviorPref},
    },
};

impl TuiState {
    pub(crate) fn setting_value(&self, item: SettingItem) -> String {
        match item {
            SettingItem::CodeTheme => self.preferences.code_theme.label().to_owned(),
            SettingItem::UiTheme => self
                .preferences
                .theme_preset
                .map(|preset| preset.label().to_owned())
                .unwrap_or_else(|| {
                    format!("Inherit ({})", self.settings_defaults.theme_preset.label())
                }),
            SettingItem::TransparentBackground => opt_bool_value(
                self.preferences.transparent_background,
                self.settings_defaults.transparent_background,
            ),
            SettingItem::Animations => opt_bool_value(
                self.preferences.animations,
                self.settings_defaults.animations,
            ),
            SettingItem::BrandMark => self
                .preferences
                .brand_mark
                .map(brand_mark_label)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!(
                        "Inherit ({})",
                        brand_mark_label(self.settings_defaults.brand_mark)
                    )
                }),
            SettingItem::MaxReadingWidth => self
                .preferences
                .max_reading_width
                .map(format_reading_width)
                .unwrap_or_else(|| {
                    format!(
                        "Inherit ({})",
                        format_reading_width(self.settings_defaults.max_reading_width)
                    )
                }),
            SettingItem::HeaderItem(kind) => {
                let shown = self.header_items.contains(&kind);
                if self.preferences.header_items.is_some() {
                    if shown { "Shown" } else { "Hidden" }.to_owned()
                } else {
                    format!("Inherit ({})", if shown { "Shown" } else { "Hidden" })
                }
            }
            SettingItem::MouseScrollLines => self
                .preferences
                .mouse_scroll_lines
                .map(|lines| format!("{lines} lines"))
                .unwrap_or_else(|| {
                    format!(
                        "Inherit ({} lines)",
                        self.settings_defaults.mouse_scroll_lines
                    )
                }),
            SettingItem::ShowSuccessfulCommandOutput => opt_bool_value(
                self.preferences.show_successful_command_output,
                self.settings_defaults.show_successful_command_output,
            ),
            SettingItem::ShowTips => {
                opt_bool_value(self.preferences.show_tips, self.settings_defaults.show_tips)
            }
            SettingItem::CopyButtonPosition => self.preferences.copy_button_position.map_or_else(
                || {
                    format!(
                        "Inherit ({})",
                        self.settings_defaults.copy_button_position.label()
                    )
                },
                |position| position.label().to_owned(),
            ),
            SettingItem::ActiveProvider => inherited_value(
                self.preferences.provider.as_deref(),
                self.settings_defaults.provider.as_deref(),
            ),
            SettingItem::ActiveModel => {
                let provider = self.current_provider_alias();
                let value = inherited_value(
                    provider.and_then(|provider| self.preferences.model_for_provider(provider)),
                    self.settings_defaults.default_model_for_provider(provider),
                );
                format!("{value} ▸")
            }
            SettingItem::ReasoningEffort => {
                let explicit = self.current_provider_and_model().and_then(|(p, m)| {
                    self.preferences
                        .reasoning_label_for_model(&p, &m)
                        .map(str::to_owned)
                });
                let reasoning_unsupported = self
                    .active_model_card
                    .as_ref()
                    .and_then(|card| card.reasoning.as_ref())
                    .is_some_and(|r| !r.supported);
                let value = if let Some(explicit) = explicit {
                    explicit
                } else if reasoning_unsupported {
                    "Off (unsupported)".to_owned()
                } else {
                    let inherited = self
                        .settings_defaults
                        .reasoning_effort_for_provider(self.current_provider_alias())
                        .map(merry::providers::ReasoningEffort::as_str);
                    inherited_value(None, inherited)
                };
                format!("{value} ▸")
            }
            SettingItem::ServiceTier => {
                let Some(spec) = self.active_tier_spec() else {
                    return "N/A".to_owned();
                };
                let provider = self.current_provider_alias();
                let pref = provider.and_then(|p| {
                    let kind = self.tier_kind_for_provider(p, spec)?;
                    let proto = self.settings_defaults.provider_protocol(Some(p));
                    self.preferences.tier_for_provider(p, kind, proto)
                });
                inherited_value(pref, self.settings_defaults.tier_for_provider(provider))
            }
            SettingItem::ManageProviders => "Manage ▸".to_owned(),
            SettingItem::ContextWindow => self
                .current_provider_and_model()
                .and_then(|(p, m)| self.preferences.context_window_for_model(&p, &m))
                .map(|tokens| format_context_window_tokens(tokens.get()))
                .unwrap_or_else(|| {
                    if let Some(tokens) = self
                        .active_model_card
                        .as_ref()
                        .and_then(|card| card.effective_context_window())
                    {
                        let source = match self.active_card_window_source {
                            Some(
                                merry_app::model_cards::ModelCardWindowSource::ProviderCatalog,
                            ) => "provider",
                            _ => "catalog",
                        };
                        return format!(
                            "Inherit ({} {source})",
                            format_context_window_tokens(tokens.get())
                        );
                    }
                    let model_name = self
                        .current_provider_and_model()
                        .map(|(_, m)| m)
                        .unwrap_or_else(|| self.model_label().to_owned());
                    if let Some(bundled) =
                        merry::providers::bundled_model_context_window(&model_name)
                    {
                        return format!(
                            "Inherit ({} catalog)",
                            format_context_window_tokens(bundled)
                        );
                    }
                    format!(
                        "Inherit ({} fallback)",
                        format_context_window_tokens(self.settings_defaults.context_window_tokens)
                    )
                }),
            SettingItem::WaitOnQuotaExhausted => opt_bool_value(
                self.preferences.wait_on_quota_exhausted,
                self.settings_defaults.wait_on_quota_exhausted,
            ),
            SettingItem::AutoCompaction => opt_bool_value(
                self.preferences.auto_compaction_enabled,
                self.settings_defaults.auto_compaction_enabled,
            ),
            SettingItem::ContextStrategy => self
                .preferences
                .compaction_strategy
                .map(CompactionStrategy::label)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!("Inherit ({})", self.settings_defaults.compaction_strategy)
                }),
            SettingItem::RetainedModelTurns => self
                .preferences
                .retained_model_turns
                .map(|turns| format!("{turns} turns"))
                .unwrap_or_else(|| {
                    format!(
                        "Inherit ({} turns)",
                        self.settings_defaults.retained_model_turns
                    )
                }),
            SettingItem::Subagents => opt_bool_value(
                self.preferences.subagents_enabled,
                self.settings_defaults.subagents_enabled,
            ),
            SettingItem::MaxThreads => self
                .preferences
                .subagent_max_threads
                .map(|value| value.to_string())
                .unwrap_or_else(|| {
                    format!("Inherit ({})", self.settings_defaults.subagent_max_threads)
                }),
            SettingItem::SubagentLimitBehavior => self
                .preferences
                .subagent_limit_behavior
                .map(SubagentLimitBehaviorPref::label)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!(
                        "Inherit ({})",
                        self.settings_defaults.subagent_limit_behavior.label()
                    )
                }),
            SettingItem::MaxParallelToolCalls => self
                .preferences
                .max_parallel_tool_calls
                .map(|value| value.to_string())
                .unwrap_or_else(|| {
                    format!(
                        "Inherit ({})",
                        self.settings_defaults.max_parallel_tool_calls
                    )
                }),
            SettingItem::CompactionProvider
            | SettingItem::CompactionModel
            | SettingItem::CompactionReasoning
            | SettingItem::ApprovalReviewProvider
            | SettingItem::ApprovalReviewModel
            | SettingItem::ApprovalReviewReasoning
            | SettingItem::SubagentDefaultProvider
            | SettingItem::SubagentDefaultModel
            | SettingItem::SubagentDefaultReasoning
            | SettingItem::SubagentRoleSelector
            | SettingItem::SubagentRoleEnabled
            | SettingItem::SubagentRoleProvider
            | SettingItem::SubagentRoleModel
            | SettingItem::SubagentRoleReasoning
            | SettingItem::SubagentRoleMaxTurns
            | SettingItem::SubagentRoleTimeout => self.role_setting_value(item),
            SettingItem::PermissionSandbox
            | SettingItem::PermissionMode
            | SettingItem::PermissionAutoFallback
            | SettingItem::PermissionNetwork
            | SettingItem::PermissionSshAgent
            | SettingItem::PermissionGpgAgent
            | SettingItem::PermissionDbus => self.permission_setting_value(item),
            SettingItem::Shortcut(action) => self
                .keymap
                .binding_label_for(action)
                .unwrap_or_else(|| "Unbound".to_owned()),
        }
    }
}

pub(in crate::tui::state::settings) fn opt_bool_value(
    value: Option<bool>,
    inherited: bool,
) -> String {
    value
        .map(on_off)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Inherit ({})", on_off(inherited)))
}

pub(in crate::tui::state::settings) fn inherited_value(
    value: Option<&str>,
    inherited: Option<&str>,
) -> String {
    value.map(str::to_owned).unwrap_or_else(|| {
        inherited
            .map(|value| format!("Inherit ({value})"))
            .unwrap_or_else(|| "Inherit".to_owned())
    })
}

fn on_off(value: bool) -> &'static str {
    if value { "On" } else { "Off" }
}

pub(in crate::tui::state::settings) fn brand_mark_label(mode: BrandMarkMode) -> &'static str {
    match mode {
        BrandMarkMode::Emoji => "Emoji",
        BrandMarkMode::Snowflake => "Snowflake",
    }
}

fn format_reading_width(width: u16) -> String {
    if width == 0 {
        "Unlimited".to_owned()
    } else {
        format!("{width} cols")
    }
}

/// Cycles through `[None (Inherit), choices[0], choices[1], ...]`.
///
/// Returns `None` when `choices` is empty, `Some(None)` for Inherit, or
/// `Some(Some(value))` for a concrete entry.
pub(super) fn cycle_optional_slice<'a, T: AsRef<str>>(
    current: Option<&str>,
    choices: &'a [T],
    direction: crate::tui::overlay::SettingDirection,
) -> Option<Option<&'a str>> {
    if choices.is_empty() {
        return None;
    }
    let current_idx = current
        .and_then(|value| choices.iter().position(|choice| choice.as_ref() == value))
        .map(|index| index + 1)
        .unwrap_or(0);
    let count = choices.len() + 1;
    let next = match direction {
        crate::tui::overlay::SettingDirection::Previous => (current_idx + count - 1) % count,
        crate::tui::overlay::SettingDirection::Next => (current_idx + 1) % count,
    };
    Some((next > 0).then(|| choices[next - 1].as_ref()))
}

pub(super) fn parse_context_window_tokens(value: &str) -> Result<u64, String> {
    let normalized = value.trim().to_ascii_lowercase();
    let (digits, multiplier) = if let Some(digits) = normalized.strip_suffix('k') {
        (digits, 1_000)
    } else if let Some(digits) = normalized.strip_suffix('m') {
        (digits, 1_000_000)
    } else {
        (normalized.as_str(), 1)
    };
    let tokens = digits
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(multiplier))
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            "Context window must be a positive token count (for example 272k)".to_owned()
        })?;
    Ok(tokens)
}

fn format_context_window_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        format!("{}m", tokens / 1_000_000)
    } else if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}
