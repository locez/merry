mod choices;
mod permissions;
mod roles;
mod values;

use values::{brand_mark_label, inherited_value, opt_bool_value, parse_context_window_tokens};

use super::TuiState;
use crate::{
    config::{
        BrandMarkMode, ConfiguredProviderKind, CopyButtonPosition, HeaderItemKind,
        MAX_MAX_READING_WIDTH, MAX_MOUSE_SCROLL_LINES, MIN_MAX_READING_WIDTH,
    },
    tui::{
        input::TextInput,
        keymap::{
            KeyAction, KeyBinding, alt_modifier_name, normalize_command_key, parse_binding_str,
        },
        overlay::{Overlay, SettingDirection, SettingItem},
        preferences::{
            CodeTheme, CompactionStrategy, SubagentLimitBehaviorPref, TuiPreferences,
            TuiSettingsDefaults,
        },
        settings_overlay::ChoiceMenuSnapshot,
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::providers::ProviderTierSpec;

pub(crate) fn tier_display_label(spec: ProviderTierSpec) -> &'static str {
    match spec.param_name {
        "speed" => "Fast mode",
        "service_tier" => "Service tier",
        other => other,
    }
}

pub(super) const BRAND_MARKS: [Option<BrandMarkMode>; 3] = [
    None,
    Some(BrandMarkMode::Emoji),
    Some(BrandMarkMode::Snowflake),
];
pub(super) const COPY_BUTTON_POSITIONS: [Option<CopyButtonPosition>; 5] = [
    None,
    Some(CopyButtonPosition::TopLeft),
    Some(CopyButtonPosition::TopRight),
    Some(CopyButtonPosition::BottomLeft),
    Some(CopyButtonPosition::BottomRight),
];
pub(super) const COMPACTION_STRATEGIES: [Option<CompactionStrategy>; 4] = [
    None,
    Some(CompactionStrategy::Compact),
    Some(CompactionStrategy::Balanced),
    Some(CompactionStrategy::PreserveDetail),
];
pub(super) const SUBAGENT_LIMIT_BEHAVIORS: [Option<SubagentLimitBehaviorPref>; 3] = [
    None,
    Some(SubagentLimitBehaviorPref::Queue),
    Some(SubagentLimitBehaviorPref::Fail),
];

impl TuiState {
    pub(crate) fn configure_preferences(
        &mut self,
        preferences: TuiPreferences,
        defaults: TuiSettingsDefaults,
    ) {
        self.preferences = preferences;
        self.settings_defaults = defaults;
        self.sync_active_permission_posture(
            crate::tui::resolve_effective_sandbox(
                self.settings_defaults.explicit_cli_flags,
                &self.preferences,
                self.settings_defaults.sandbox,
            ),
            crate::tui::resolve_effective_permission_mode(
                self.settings_defaults.explicit_cli_flags,
                &self.preferences,
                self.settings_defaults.permission_mode,
            ),
        );
        self.sync_active_ui_preferences();
    }

    pub(crate) fn restore_preferences(&mut self, preferences: TuiPreferences) {
        self.preferences = preferences;
        self.sync_active_ui_preferences();
    }

    pub(crate) fn preferences(&self) -> &TuiPreferences {
        &self.preferences
    }

    pub(crate) fn settings_defaults(&self) -> &TuiSettingsDefaults {
        &self.settings_defaults
    }

    pub(crate) fn code_theme(&self) -> CodeTheme {
        self.preferences.code_theme
    }

    #[cfg(test)]
    pub(crate) fn selected_setting(&self) -> Option<SettingItem> {
        match self.overlay() {
            Some(Overlay::Settings(settings)) => settings.selected_item(),
            _ => None,
        }
    }

    pub(crate) fn settings_editor_open(&self) -> bool {
        match self.overlay() {
            Some(Overlay::Settings(settings)) => {
                settings.is_editing() || settings.is_capturing_shortcut()
            }
            _ => false,
        }
    }

    pub(crate) fn settings_editor_for(&self, item: SettingItem) -> Option<&TextInput> {
        match self.overlay() {
            Some(Overlay::Settings(settings)) => settings.editor_for(item),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn settings_notice(&self) -> Option<&str> {
        match self.overlay() {
            Some(Overlay::Settings(settings)) => settings.notice(),
            _ => None,
        }
    }

    pub(crate) fn begin_settings_inline_edit(&mut self, item: SettingItem) {
        let value = match item {
            SettingItem::ContextWindow => self
                .current_provider_and_model()
                .and_then(|(p, m)| self.preferences.context_window_for_model(&p, &m))
                .map(|tokens| tokens.get().to_string())
                .unwrap_or_default(),
            SettingItem::MaxReadingWidth => self
                .preferences
                .max_reading_width
                .unwrap_or(self.settings_defaults.max_reading_width)
                .to_string(),
            _ => return,
        };
        if let Some(Overlay::Settings(settings)) = self.overlay_mut() {
            settings.begin_inline_edit(item, value);
        }
    }

    pub(crate) fn commit_settings_inline_edit(&mut self, item: SettingItem, value: String) -> bool {
        match item {
            SettingItem::ContextWindow => self.commit_settings_context_window(value),
            SettingItem::MaxReadingWidth => self.commit_settings_reading_width(value),
            _ => false,
        }
    }

    fn commit_settings_context_window(&mut self, value: String) -> bool {
        let Some((provider, model)) = self.current_provider_and_model() else {
            self.set_settings_notice(Some("Select an active provider and model first".to_owned()));
            return false;
        };
        match parse_context_window_tokens(&value) {
            Ok(tokens) => {
                if let Err(error) = self.preferences.set_context_window_for_model(
                    &provider,
                    &model,
                    std::num::NonZeroU64::new(tokens),
                ) {
                    self.set_settings_notice(Some(error.to_string()));
                    return false;
                }
                self.set_settings_notice(Some("Applied".to_owned()));
                true
            }
            Err(error) => {
                self.set_settings_notice(Some(error));
                false
            }
        }
    }

    fn commit_settings_reading_width(&mut self, value: String) -> bool {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            self.preferences.max_reading_width = None;
            self.sync_active_ui_preferences();
            self.set_settings_notice(Some("Reset to inherited value".to_owned()));
            return true;
        }
        let Ok(width) = trimmed.parse::<u16>() else {
            self.set_settings_notice(Some(format!(
                "Reading width must be 0 (unlimited) or {MIN_MAX_READING_WIDTH}..={MAX_MAX_READING_WIDTH}"
            )));
            return false;
        };
        if width != 0 && !(MIN_MAX_READING_WIDTH..=MAX_MAX_READING_WIDTH).contains(&width) {
            self.set_settings_notice(Some(format!(
                "Reading width must be 0 (unlimited) or {MIN_MAX_READING_WIDTH}..={MAX_MAX_READING_WIDTH}"
            )));
            return false;
        }
        self.preferences.max_reading_width = Some(width);
        self.sync_active_ui_preferences();
        self.set_settings_notice(Some("Applied".to_owned()));
        true
    }

    /// Steps `item` and reports it as applied; the caller persists the change.
    pub(crate) fn adjust_setting(
        &mut self,
        item: SettingItem,
        direction: SettingDirection,
    ) -> bool {
        let changed = self.step_setting(item, direction);
        if changed {
            self.set_settings_notice(Some(saved_notice(item).to_owned()));
        }
        changed
    }

    /// Flips an on/off setting from its effective value; the caller persists the change.
    pub(crate) fn toggle_setting(&mut self, item: SettingItem) -> bool {
        let defaults = &self.settings_defaults;
        let prefs = &mut self.preferences;
        let flip = |slot: &mut Option<bool>, inherited: bool| {
            *slot = Some(!slot.unwrap_or(inherited));
        };
        match item {
            SettingItem::TransparentBackground => flip(
                &mut prefs.transparent_background,
                defaults.transparent_background,
            ),
            SettingItem::Animations => flip(&mut prefs.animations, defaults.animations),
            SettingItem::ShowSuccessfulCommandOutput => flip(
                &mut prefs.show_successful_command_output,
                defaults.show_successful_command_output,
            ),
            SettingItem::ShowTips => flip(&mut prefs.show_tips, defaults.show_tips),
            SettingItem::WaitOnQuotaExhausted => flip(
                &mut prefs.wait_on_quota_exhausted,
                defaults.wait_on_quota_exhausted,
            ),
            SettingItem::AutoCompaction => flip(
                &mut prefs.auto_compaction_enabled,
                defaults.auto_compaction_enabled,
            ),
            SettingItem::Subagents => {
                flip(&mut prefs.subagents_enabled, defaults.subagents_enabled);
            }
            SettingItem::HeaderItem(kind) => self.toggle_header_item(kind),
            SettingItem::SubagentRoleEnabled => self.toggle_selected_role_enabled(),
            _ => return false,
        }
        self.sync_active_ui_preferences();
        self.set_settings_notice(Some(saved_notice(item).to_owned()));
        true
    }

    /// Opens the option list for `item`, snapshotting preferences so Esc can restore them.
    /// Returns false when the setting has no option list.
    pub(crate) fn open_settings_choice_menu(&mut self, item: SettingItem) -> bool {
        let Some(choices) = self.settings_choices_for(item) else {
            return false;
        };
        let original = self.preferences.clone();
        match self.overlay_mut() {
            Some(Overlay::Settings(settings)) => {
                settings.open_choice_menu(item, choices, original);
                true
            }
            _ => false,
        }
    }

    /// Applies a highlighted option live while the list is open; nothing is persisted.
    /// Highlighting the originally active option restores the snapshot instead of re-applying it.
    pub(crate) fn preview_setting_choice(&mut self, item: SettingItem, index: usize) {
        let original = match self.overlay() {
            Some(Overlay::Settings(settings)) => settings
                .choice_menu()
                .and_then(|menu| menu.original_snapshot(index))
                .map(|(preferences, role)| ChoiceMenuSnapshot {
                    preferences: preferences.clone(),
                    role: role.to_owned(),
                }),
            _ => None,
        };
        match original {
            Some(snapshot) => self.restore_choice_snapshot(snapshot),
            None => self.apply_setting_choice(item, index),
        }
    }

    /// Closes the option list keeping the highlighted option. Returns the item when its
    /// preferences changed and need persisting.
    pub(crate) fn commit_settings_choice(&mut self) -> Option<SettingItem> {
        let Some(Overlay::Settings(settings)) = self.overlay_mut() else {
            return None;
        };
        let closed = settings.take_choice_menu()?;
        if closed.selects_original {
            self.restore_choice_snapshot(closed.snapshot);
            self.set_settings_notice(None);
            return None;
        }
        self.apply_setting_choice(closed.item, closed.index);
        if self.preferences == closed.snapshot.preferences {
            self.set_settings_notice(None);
            return None;
        }
        self.set_settings_notice(Some(saved_notice(closed.item).to_owned()));
        Some(closed.item)
    }

    /// Closes the option list restoring the value from before it opened.
    pub(crate) fn cancel_settings_choice(&mut self) {
        if self.revert_settings_choice() {
            self.set_settings_notice(None);
        }
    }

    /// Restores the snapshot of any open option list in a Settings overlay, so a live preview
    /// never outlives the list. Returns whether a list was open.
    pub(super) fn revert_settings_choice(&mut self) -> bool {
        let original = self.overlays_mut().find_map(|overlay| match overlay {
            Overlay::Settings(settings) => settings.take_choice_menu().map(|closed| {
                settings.set_selected_role(closed.snapshot.role);
                closed.snapshot.preferences
            }),
            _ => None,
        });
        let Some(original) = original else {
            return false;
        };
        if original != self.preferences {
            self.restore_preferences(original);
        }
        true
    }

    /// Puts back the role and preferences captured when the top Settings option list opened.
    fn restore_choice_snapshot(&mut self, snapshot: ChoiceMenuSnapshot) {
        if let Some(Overlay::Settings(settings)) = self.overlay_mut() {
            settings.set_selected_role(snapshot.role);
        }
        if snapshot.preferences != self.preferences {
            self.restore_preferences(snapshot.preferences);
        }
    }

    fn step_setting(&mut self, item: SettingItem, direction: SettingDirection) -> bool {
        if item.is_action_only() {
            return false;
        }
        match item {
            SettingItem::CodeTheme => {
                self.preferences.code_theme = match direction {
                    SettingDirection::Previous => self.preferences.code_theme.previous(),
                    SettingDirection::Next => self.preferences.code_theme.next(),
                };
                true
            }
            SettingItem::UiTheme => {
                let current = self
                    .preferences
                    .theme_preset
                    .unwrap_or(self.settings_defaults.theme_preset);
                let next = match direction {
                    SettingDirection::Previous => current.previous(),
                    SettingDirection::Next => current.next(),
                };
                self.preferences.theme_preset = Some(next);
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::TransparentBackground => {
                cycle_opt_bool(&mut self.preferences.transparent_background, direction);
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::Animations => {
                cycle_opt_bool(&mut self.preferences.animations, direction);
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::BrandMark => {
                cycle_slice(&mut self.preferences.brand_mark, &BRAND_MARKS, direction);
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::MaxReadingWidth => {
                const VALUES: [Option<u16>; 8] = [
                    None,
                    Some(0),
                    Some(80),
                    Some(96),
                    Some(104),
                    Some(120),
                    Some(140),
                    Some(160),
                ];
                cycle_slice(&mut self.preferences.max_reading_width, &VALUES, direction);
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::HeaderItem(kind) => {
                self.toggle_header_item(kind);
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::MouseScrollLines => {
                let effective = self
                    .preferences
                    .mouse_scroll_lines
                    .unwrap_or(self.settings_defaults.mouse_scroll_lines);
                self.preferences.mouse_scroll_lines = Some(match direction {
                    SettingDirection::Previous => effective.saturating_sub(1).max(1),
                    SettingDirection::Next => {
                        effective.saturating_add(1).min(MAX_MOUSE_SCROLL_LINES)
                    }
                });
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::ShowSuccessfulCommandOutput => {
                cycle_opt_bool(
                    &mut self.preferences.show_successful_command_output,
                    direction,
                );
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::ShowTips => {
                cycle_opt_bool(&mut self.preferences.show_tips, direction);
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::CopyButtonPosition => {
                cycle_slice(
                    &mut self.preferences.copy_button_position,
                    &COPY_BUTTON_POSITIONS,
                    direction,
                );
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::ActiveProvider => self.adjust_provider(direction),
            SettingItem::ActiveModel => false,
            SettingItem::ReasoningEffort => self.adjust_reasoning(direction),
            SettingItem::ServiceTier => self.adjust_service_tier(direction),
            SettingItem::ContextWindow => {
                let Some((provider, model)) = self.current_provider_and_model() else {
                    return false;
                };
                const VALUES: [Option<u64>; 7] = [
                    None,
                    Some(64_000),
                    Some(128_000),
                    Some(256_000),
                    Some(272_000),
                    Some(372_000),
                    Some(1_000_000),
                ];
                let mut current = self
                    .preferences
                    .context_window_for_model(&provider, &model)
                    .map(std::num::NonZeroU64::get);
                cycle_slice(&mut current, &VALUES, direction);
                let _ = self.preferences.set_context_window_for_model(
                    &provider,
                    &model,
                    current.and_then(std::num::NonZeroU64::new),
                );
                true
            }
            SettingItem::WaitOnQuotaExhausted => {
                cycle_opt_bool(&mut self.preferences.wait_on_quota_exhausted, direction);
                true
            }
            SettingItem::AutoCompaction => {
                cycle_opt_bool(&mut self.preferences.auto_compaction_enabled, direction);
                true
            }
            SettingItem::ContextStrategy => {
                cycle_slice(
                    &mut self.preferences.compaction_strategy,
                    &COMPACTION_STRATEGIES,
                    direction,
                );
                true
            }
            SettingItem::RetainedModelTurns => {
                const VALUES: [Option<usize>; 11] = [
                    None,
                    Some(1),
                    Some(2),
                    Some(3),
                    Some(4),
                    Some(5),
                    Some(6),
                    Some(7),
                    Some(8),
                    Some(9),
                    Some(10),
                ];
                cycle_slice(
                    &mut self.preferences.retained_model_turns,
                    &VALUES,
                    direction,
                );
                true
            }
            SettingItem::Subagents => {
                cycle_opt_bool(&mut self.preferences.subagents_enabled, direction);
                true
            }
            SettingItem::MaxThreads => {
                let effective = self
                    .preferences
                    .subagent_max_threads
                    .unwrap_or(self.settings_defaults.subagent_max_threads);
                self.preferences.subagent_max_threads = Some(match direction {
                    SettingDirection::Previous => effective.saturating_sub(1).max(1),
                    SettingDirection::Next => effective.saturating_add(1),
                });
                true
            }
            SettingItem::SubagentLimitBehavior => {
                cycle_slice(
                    &mut self.preferences.subagent_limit_behavior,
                    &SUBAGENT_LIMIT_BEHAVIORS,
                    direction,
                );
                true
            }
            SettingItem::MaxParallelToolCalls => {
                let effective = self
                    .preferences
                    .max_parallel_tool_calls
                    .unwrap_or(self.settings_defaults.max_parallel_tool_calls);
                self.preferences.max_parallel_tool_calls = Some(match direction {
                    SettingDirection::Previous => effective.saturating_sub(1).max(1),
                    SettingDirection::Next => effective.saturating_add(1).min(32),
                });
                true
            }
            item if self.adjust_role_setting(item, direction) => true,
            item if self.adjust_permission_setting(item, direction) => true,
            _ => false,
        }
    }

    pub(crate) fn reset_setting(&mut self, item: SettingItem) -> bool {
        if item.is_action_only() {
            return false;
        }
        let reset = match item {
            SettingItem::CodeTheme => {
                self.preferences.code_theme = CodeTheme::default();
                true
            }
            SettingItem::UiTheme => {
                self.preferences.theme_preset = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::TransparentBackground => {
                self.preferences.transparent_background = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::Animations => {
                self.preferences.animations = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::BrandMark => {
                self.preferences.brand_mark = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::MaxReadingWidth => {
                self.preferences.max_reading_width = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::HeaderItem(_) => {
                self.preferences.header_items = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::MouseScrollLines => {
                self.preferences.mouse_scroll_lines = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::ShowSuccessfulCommandOutput => {
                self.preferences.show_successful_command_output = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::ShowTips => {
                self.preferences.show_tips = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::CopyButtonPosition => {
                self.preferences.copy_button_position = None;
                self.sync_active_ui_preferences();
                true
            }
            SettingItem::ActiveProvider => {
                self.preferences.provider = None;
                true
            }
            SettingItem::ActiveModel => {
                if let Some(provider) = self.current_provider_alias().map(str::to_owned) {
                    let _ = self.preferences.set_model_for_provider(&provider, None);
                }
                true
            }
            SettingItem::ReasoningEffort => {
                if let Some((provider, model)) = self.current_provider_and_model() {
                    let _ = self
                        .preferences
                        .set_reasoning_effort_for_model(&provider, &model, None);
                }
                true
            }
            SettingItem::ServiceTier => {
                if let (Some(provider), Some(spec)) = (
                    self.current_provider_alias().map(str::to_owned),
                    self.active_tier_spec(),
                ) && let Some(kind) = self.tier_kind_for_provider(&provider, spec)
                {
                    let protocol = self.settings_defaults.provider_protocol(Some(&provider));
                    let _ = self
                        .preferences
                        .set_tier_for_provider(&provider, kind, protocol, None);
                }
                true
            }
            SettingItem::ContextWindow => {
                if let Some((provider, model)) = self.current_provider_and_model() {
                    let _ = self
                        .preferences
                        .set_context_window_for_model(&provider, &model, None);
                }
                true
            }
            SettingItem::WaitOnQuotaExhausted => {
                self.preferences.wait_on_quota_exhausted = None;
                true
            }
            SettingItem::AutoCompaction => {
                self.preferences.auto_compaction_enabled = None;
                true
            }
            SettingItem::ContextStrategy => {
                self.preferences.compaction_strategy = None;
                true
            }
            SettingItem::RetainedModelTurns => {
                self.preferences.retained_model_turns = None;
                true
            }
            SettingItem::Subagents => {
                self.preferences.subagents_enabled = None;
                true
            }
            SettingItem::MaxThreads => {
                self.preferences.subagent_max_threads = None;
                true
            }
            SettingItem::SubagentLimitBehavior => {
                self.preferences.subagent_limit_behavior = None;
                true
            }
            SettingItem::MaxParallelToolCalls => {
                self.preferences.max_parallel_tool_calls = None;
                true
            }
            SettingItem::Shortcut(action) => {
                let Some(config_key) = action.config_key() else {
                    return false;
                };
                self.preferences.keymap.remove(config_key);
                self.sync_active_ui_preferences();
                true
            }
            item if self.reset_role_setting(item) => true,
            item if self.reset_permission_setting(item) => true,
            _ => false,
        };
        if reset {
            self.set_settings_notice(Some("Reset to inherited value".to_owned()));
        }
        reset
    }

    pub(crate) fn apply_shortcut_capture(&mut self, action: KeyAction, key: KeyEvent) -> bool {
        let normalized = normalize_command_key(key);
        let is_reserved_palette = matches!(normalized.code, KeyCode::Char('x' | 'X'))
            && normalized.modifiers.contains(KeyModifiers::ALT)
            && !normalized.modifiers.contains(KeyModifiers::CONTROL)
            && !normalized.modifiers.contains(KeyModifiers::SUPER);
        if is_reserved_palette {
            self.set_settings_notice(Some(format!(
                "{}+X is reserved for Command palette",
                alt_modifier_name()
            )));
            return false;
        }
        let Some(canonical) = KeyBinding::canonical_from_key_event(normalized) else {
            self.set_settings_notice(Some(
                "Unsupported key (use Ctrl+<key>, Alt+<key>, Enter, Alt+Enter, Up/Down, or PageUp/PageDown)"
                    .to_owned(),
            ));
            return false;
        };
        let Some(config_key) = action.config_key() else {
            return false;
        };
        if let Ok(new_binding) = parse_binding_str(&canonical) {
            self.preferences
                .keymap
                .retain(|_, existing| parse_binding_str(existing).ok() != Some(new_binding));
        }
        self.preferences
            .keymap
            .insert(config_key.to_owned(), canonical.clone());
        self.sync_active_ui_preferences();
        let label = self.keymap.binding_label_for(action).unwrap_or(canonical);
        self.set_settings_notice(Some(format!("Bound to {label}")));
        true
    }

    pub(crate) fn is_setting_overridden(&self, item: SettingItem) -> bool {
        let provider = self.current_provider_alias();
        match item {
            SettingItem::CodeTheme => self.preferences.code_theme != CodeTheme::default(),
            SettingItem::UiTheme => self.preferences.theme_preset.is_some(),
            SettingItem::TransparentBackground => self.preferences.transparent_background.is_some(),
            SettingItem::Animations => self.preferences.animations.is_some(),
            SettingItem::BrandMark => self.preferences.brand_mark.is_some(),
            SettingItem::MaxReadingWidth => self.preferences.max_reading_width.is_some(),
            SettingItem::HeaderItem(_) => self.preferences.header_items.is_some(),
            SettingItem::MouseScrollLines => self.preferences.mouse_scroll_lines.is_some(),
            SettingItem::ShowSuccessfulCommandOutput => {
                self.preferences.show_successful_command_output.is_some()
            }
            SettingItem::ShowTips => self.preferences.show_tips.is_some(),
            SettingItem::CopyButtonPosition => self.preferences.copy_button_position.is_some(),
            SettingItem::ActiveProvider => self.preferences.provider.is_some(),
            SettingItem::ActiveModel => {
                provider.is_some_and(|p| self.preferences.model_for_provider(p).is_some())
            }
            SettingItem::ReasoningEffort => {
                self.current_provider_and_model().is_some_and(|(p, m)| {
                    self.preferences
                        .reasoning_effort_for_model(&p, &m)
                        .is_some()
                })
            }
            SettingItem::ServiceTier => {
                provider
                    .zip(self.active_tier_spec())
                    .is_some_and(|(p, spec)| {
                        self.tier_kind_for_provider(p, spec).is_some_and(|kind| {
                            let proto = self.settings_defaults.provider_protocol(Some(p));
                            self.preferences.tier_for_provider(p, kind, proto).is_some()
                        })
                    })
            }
            SettingItem::ContextWindow => self
                .current_provider_and_model()
                .is_some_and(|(p, m)| self.preferences.context_window_for_model(&p, &m).is_some()),
            SettingItem::WaitOnQuotaExhausted => self.preferences.wait_on_quota_exhausted.is_some(),
            SettingItem::AutoCompaction => self.preferences.auto_compaction_enabled.is_some(),
            SettingItem::ContextStrategy => self.preferences.compaction_strategy.is_some(),
            SettingItem::RetainedModelTurns => self.preferences.retained_model_turns.is_some(),
            SettingItem::Subagents => self.preferences.subagents_enabled.is_some(),
            SettingItem::MaxThreads => self.preferences.subagent_max_threads.is_some(),
            SettingItem::SubagentLimitBehavior => {
                self.preferences.subagent_limit_behavior.is_some()
            }
            SettingItem::MaxParallelToolCalls => self.preferences.max_parallel_tool_calls.is_some(),
            SettingItem::Shortcut(action) => action
                .config_key()
                .is_some_and(|key| self.preferences.keymap.contains_key(key)),
            item if self.is_role_setting_overridden(item) => true,
            item if self.is_permission_setting_overridden(item) => true,
            _ => false,
        }
    }

    fn adjust_provider(&mut self, direction: SettingDirection) -> bool {
        let Some(next) = values::cycle_optional_slice(
            self.preferences.provider.as_deref(),
            &self.settings_defaults.provider_aliases,
            direction,
        ) else {
            return false;
        };
        self.preferences.provider = next.map(str::to_owned);
        true
    }

    fn adjust_reasoning(&mut self, direction: SettingDirection) -> bool {
        let Some((provider, model)) = self.current_provider_and_model() else {
            return false;
        };
        let capability = self
            .active_model_card
            .as_ref()
            .and_then(|card| card.reasoning.as_ref());
        if capability.is_some_and(|r| !r.supported) {
            if self
                .preferences
                .reasoning_label_for_model(&provider, &model)
                .is_some()
            {
                let _ = self
                    .preferences
                    .set_reasoning_effort_for_model(&provider, &model, None);
                return true;
            }
            return false;
        }
        let card_presets: Option<Vec<&str>> = capability
            .filter(|r| !r.supported_efforts.is_empty())
            .map(|r| {
                r.supported_efforts
                    .iter()
                    .map(merry::providers::ReasoningEffort::as_str)
                    .collect()
            });
        let presets = card_presets
            .as_deref()
            .unwrap_or(&crate::tui::preferences::REASONING_EFFORT_PRESETS);
        let reasoning_effort = values::cycle_optional_slice(
            self.preferences
                .reasoning_label_for_model(&provider, &model),
            presets,
            direction,
        )
        .flatten()
        .map(|preset| {
            merry::providers::ReasoningEffort::new(preset)
                .expect("preset reasoning effort should validate")
        });
        let _ =
            self.preferences
                .set_reasoning_effort_for_model(&provider, &model, reasoning_effort);
        true
    }

    pub(crate) fn setting_label(&self, item: SettingItem) -> &'static str {
        match (item, self.active_tier_spec()) {
            (SettingItem::ServiceTier, Some(spec)) => tier_display_label(spec),
            _ => item.label(),
        }
    }

    pub(crate) fn active_tier_spec(&self) -> Option<ProviderTierSpec> {
        self.settings_defaults
            .tier_spec_for_provider(self.current_provider_alias())
    }

    pub(crate) fn tier_kind_for_provider(
        &self,
        provider: &str,
        spec: ProviderTierSpec,
    ) -> Option<ConfiguredProviderKind> {
        self.settings_defaults
            .provider_kind(Some(provider))
            .or_else(|| crate::tui::runtime::tier_kind_for_param(spec.param_name))
    }

    pub(crate) fn active_tier(&self) -> Option<&str> {
        let (spec, provider) = (self.active_tier_spec()?, self.current_provider_alias()?);
        let proto = self.settings_defaults.provider_protocol(Some(provider));
        self.tier_kind_for_provider(provider, spec)
            .and_then(|kind| self.preferences.tier_for_provider(provider, kind, proto))
            .or_else(|| self.settings_defaults.tier_for_provider(Some(provider)))
    }

    pub(super) fn tier_choices(&self) -> Option<Vec<Option<&'static str>>> {
        let opts = self.active_tier_spec()?.options;
        Some(
            std::iter::once(None)
                .chain(opts.iter().copied().map(Some))
                .collect(),
        )
    }

    fn adjust_service_tier(&mut self, direction: SettingDirection) -> bool {
        let Some(provider) = self.current_provider_alias().map(str::to_owned) else {
            return false;
        };
        let Some(spec) = self.active_tier_spec() else {
            self.set_settings_notice(Some(
                "Active provider does not support configurable service tiers".to_owned(),
            ));
            return false;
        };
        let Some(kind) = self.tier_kind_for_provider(&provider, spec) else {
            return false;
        };
        let protocol = self.settings_defaults.provider_protocol(Some(&provider));
        let delta = if direction == SettingDirection::Previous {
            -1
        } else {
            1
        };
        let cur = self
            .preferences
            .tier_for_provider(&provider, kind, protocol);
        let next = crate::tui::provider_overlay::cycle_optional_str(spec.options, cur, delta);
        self.preferences
            .set_tier_for_provider(&provider, kind, protocol, next)
            .is_ok()
    }

    fn toggle_selected_role_enabled(&mut self) {
        let role = self.selected_settings_role();
        let inherited = self
            .settings_defaults
            .subagent_roles
            .get(role)
            .is_none_or(|defaults| defaults.enabled);
        self.mutate_selected_subagent_role(|entry| {
            entry.enabled = Some(!entry.enabled.unwrap_or(inherited));
        });
    }

    fn toggle_header_item(&mut self, kind: HeaderItemKind) {
        let mut items = self
            .preferences
            .header_items
            .clone()
            .unwrap_or_else(|| self.settings_defaults.header_items.clone());
        if let Some(pos) = items.iter().position(|existing| *existing == kind) {
            items.remove(pos);
        } else {
            items.push(kind);
            items.sort_by_key(|item| {
                HeaderItemKind::ALL
                    .iter()
                    .position(|candidate| candidate == item)
                    .unwrap_or(usize::MAX)
            });
        }
        self.preferences.header_items = Some(items);
    }

    pub(crate) fn set_settings_notice(&mut self, notice: Option<String>) {
        if let Some(Overlay::Settings(settings)) = self.overlay_mut() {
            settings.set_notice(notice);
        }
    }
}

fn saved_notice(item: SettingItem) -> &'static str {
    if item.is_next_session() {
        "Saved (applies on next session)"
    } else {
        "Applied"
    }
}

pub(super) fn cycle_slice<T: Copy + PartialEq>(
    slot: &mut T,
    values: &[T],
    direction: SettingDirection,
) {
    let current = values.iter().position(|value| *value == *slot).unwrap_or(0);
    let next = match direction {
        SettingDirection::Previous => (current + values.len() - 1) % values.len(),
        SettingDirection::Next => (current + 1) % values.len(),
    };
    *slot = values[next];
}

pub(super) fn cycle_opt_bool(slot: &mut Option<bool>, direction: SettingDirection) {
    const VALUES: [Option<bool>; 3] = [None, Some(true), Some(false)];
    cycle_slice(slot, &VALUES, direction);
}
