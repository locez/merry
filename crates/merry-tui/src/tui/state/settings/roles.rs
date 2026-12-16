//! Role model binding helpers for the Settings Workbench (Stage 2).

use super::{TuiState, values::cycle_optional_slice};
use crate::tui::{
    overlay::{Overlay, SettingDirection, SettingItem},
    preferences::{REASONING_EFFORT_PRESETS, RoleModelOverride, SubagentRolePreferenceOverride},
    provider_selection::{ModelBindingTarget, ModelPickerTarget, ReasoningBindingTarget},
};
use merry::providers::ReasoningEffort;

pub(super) const ROLE_MAX_TURNS: [Option<u32>; 10] = [
    None,
    Some(4),
    Some(8),
    Some(12),
    Some(16),
    Some(24),
    Some(32),
    Some(48),
    Some(64),
    Some(96),
];
pub(super) const ROLE_TIMEOUTS: [Option<u64>; 7] = [
    None,
    Some(60),
    Some(120),
    Some(180),
    Some(300),
    Some(600),
    Some(900),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RoleSlot {
    Compaction,
    ApprovalReview,
    SubagentDefault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleSlotField {
    Provider,
    Model,
    Reasoning,
}

impl RoleSlot {
    pub(super) fn from_provider_item(item: SettingItem) -> Option<Self> {
        match item {
            SettingItem::CompactionProvider => Some(Self::Compaction),
            SettingItem::ApprovalReviewProvider => Some(Self::ApprovalReview),
            SettingItem::SubagentDefaultProvider => Some(Self::SubagentDefault),
            _ => None,
        }
    }

    fn from_model_item(item: SettingItem) -> Option<Self> {
        match item {
            SettingItem::CompactionModel => Some(Self::Compaction),
            SettingItem::ApprovalReviewModel => Some(Self::ApprovalReview),
            SettingItem::SubagentDefaultModel => Some(Self::SubagentDefault),
            _ => None,
        }
    }

    fn from_reasoning_item(item: SettingItem) -> Option<Self> {
        match item {
            SettingItem::CompactionReasoning => Some(Self::Compaction),
            SettingItem::ApprovalReviewReasoning => Some(Self::ApprovalReview),
            SettingItem::SubagentDefaultReasoning => Some(Self::SubagentDefault),
            _ => None,
        }
    }

    fn from_item(item: SettingItem) -> Option<(Self, RoleSlotField)> {
        if let Some(slot) = Self::from_provider_item(item) {
            Some((slot, RoleSlotField::Provider))
        } else if let Some(slot) = Self::from_model_item(item) {
            Some((slot, RoleSlotField::Model))
        } else {
            Self::from_reasoning_item(item).map(|slot| (slot, RoleSlotField::Reasoning))
        }
    }

    fn from_model_target(target: &ModelBindingTarget) -> Option<Self> {
        match target {
            ModelBindingTarget::ContextCompaction => Some(Self::Compaction),
            ModelBindingTarget::ApprovalReview => Some(Self::ApprovalReview),
            ModelBindingTarget::SubagentDefault => Some(Self::SubagentDefault),
            ModelBindingTarget::SubagentRole(_) => None,
        }
    }

    fn from_reasoning_target(target: &ReasoningBindingTarget) -> Option<Self> {
        match target {
            ReasoningBindingTarget::Compaction => Some(Self::Compaction),
            ReasoningBindingTarget::ApprovalReview => Some(Self::ApprovalReview),
            ReasoningBindingTarget::SubagentDefault => Some(Self::SubagentDefault),
            ReasoningBindingTarget::ActiveProvider | ReasoningBindingTarget::SubagentRole(_) => {
                None
            }
        }
    }

    fn model_target(self) -> ModelBindingTarget {
        match self {
            Self::Compaction => ModelBindingTarget::ContextCompaction,
            Self::ApprovalReview => ModelBindingTarget::ApprovalReview,
            Self::SubagentDefault => ModelBindingTarget::SubagentDefault,
        }
    }

    fn reasoning_target(self) -> ReasoningBindingTarget {
        match self {
            Self::Compaction => ReasoningBindingTarget::Compaction,
            Self::ApprovalReview => ReasoningBindingTarget::ApprovalReview,
            Self::SubagentDefault => ReasoningBindingTarget::SubagentDefault,
        }
    }

    fn fallback_model_title(self) -> &'static str {
        match self {
            Self::Compaction => "Compaction",
            Self::ApprovalReview => "Approval review",
            Self::SubagentDefault => "Subagent default",
        }
    }

    fn fallback_reasoning_label(self) -> Option<&'static str> {
        match self {
            Self::Compaction => Some("primary"),
            Self::ApprovalReview => Some("low"),
            Self::SubagentDefault => None,
        }
    }

    fn applies_live(self) -> bool {
        matches!(self, Self::Compaction | Self::ApprovalReview)
    }
}

impl TuiState {
    pub(super) fn role_override(&self, slot: RoleSlot) -> Option<&RoleModelOverride> {
        match slot {
            RoleSlot::Compaction => self.preferences.context_compaction_model.as_ref(),
            RoleSlot::ApprovalReview => self.preferences.approval_review_model.as_ref(),
            RoleSlot::SubagentDefault => self.preferences.subagent_default_model.as_ref(),
        }
    }

    pub(super) fn role_override_mut(&mut self, slot: RoleSlot) -> &mut Option<RoleModelOverride> {
        match slot {
            RoleSlot::Compaction => &mut self.preferences.context_compaction_model,
            RoleSlot::ApprovalReview => &mut self.preferences.approval_review_model,
            RoleSlot::SubagentDefault => &mut self.preferences.subagent_default_model,
        }
    }

    pub(super) fn role_default(
        &self,
        slot: RoleSlot,
    ) -> (Option<&str>, Option<&str>, Option<&ReasoningEffort>) {
        match slot {
            RoleSlot::Compaction => (
                self.settings_defaults
                    .context_compaction_model
                    .as_ref()
                    .map(|(provider, _)| provider.as_str()),
                self.settings_defaults
                    .context_compaction_model
                    .as_ref()
                    .map(|(_, model)| model.as_str()),
                None,
            ),
            RoleSlot::ApprovalReview => (
                self.settings_defaults
                    .approval_review_model
                    .as_ref()
                    .map(|(provider, _)| provider.as_str()),
                self.settings_defaults
                    .approval_review_model
                    .as_ref()
                    .map(|(_, model)| model.as_str()),
                None,
            ),
            RoleSlot::SubagentDefault => (
                self.settings_defaults
                    .subagent_default_model
                    .provider
                    .as_deref(),
                self.settings_defaults
                    .subagent_default_model
                    .model
                    .as_deref(),
                self.settings_defaults
                    .subagent_default_model
                    .reasoning_effort
                    .as_ref(),
            ),
        }
    }

    pub(crate) fn selected_settings_role(&self) -> &str {
        match self.overlay() {
            Some(Overlay::Settings(settings)) => settings.selected_role(),
            _ => "explore",
        }
    }

    pub(crate) fn active_or_first_provider_alias(&self) -> Option<String> {
        self.current_provider_alias()
            .or_else(|| {
                self.settings_defaults
                    .provider_aliases
                    .first()
                    .map(String::as_str)
            })
            .map(str::to_owned)
    }

    pub(crate) fn settings_model_picker_request(
        &self,
        item: SettingItem,
    ) -> Option<(String, ModelPickerTarget)> {
        if item == SettingItem::ActiveModel {
            let provider = self.active_or_first_provider_alias()?;
            return Some((provider, ModelPickerTarget::SettingsActiveModel));
        }
        let target = if let Some(slot) = RoleSlot::from_model_item(item) {
            slot.model_target()
        } else if item == SettingItem::SubagentRoleModel {
            ModelBindingTarget::SubagentRole(self.selected_settings_role().to_owned())
        } else {
            return None;
        };
        let provider = self.effective_provider_for_role_target(&target)?;
        Some((provider.to_owned(), ModelPickerTarget::RoleBinding(target)))
    }

    pub(crate) fn open_settings_reasoning_picker(&mut self, item: SettingItem) -> bool {
        let (alias, model, initial, target) =
            if let Some(slot) = RoleSlot::from_reasoning_item(item) {
                let alias = self
                    .effective_provider_for_role_target(&slot.model_target())
                    .unwrap_or("default")
                    .to_owned();
                let (_, default_model, default_effort) = self.role_default(slot);
                let override_binding = self.role_override(slot);
                let model = override_binding
                    .and_then(|binding| binding.model.as_deref())
                    .or(default_model)
                    .unwrap_or_else(|| slot.fallback_model_title())
                    .to_owned();
                let initial = override_binding
                    .and_then(|binding| binding.reasoning_effort.as_ref())
                    .or(default_effort)
                    .map(|effort| effort.as_str().to_owned());
                (alias, model, initial, slot.reasoning_target())
            } else {
                match item {
                    SettingItem::ReasoningEffort => {
                        let Some(alias) = self.current_provider_alias().map(str::to_owned) else {
                            return false;
                        };
                        let model = self
                            .preferences
                            .model_for_provider(&alias)
                            .or_else(|| {
                                self.settings_defaults
                                    .default_model_for_provider(Some(&alias))
                            })
                            .unwrap_or("Active model")
                            .to_owned();
                        let initial = self
                            .preferences
                            .reasoning_label_for_model(&alias, &model)
                            .or_else(|| {
                                self.settings_defaults
                                    .reasoning_effort_for_provider(Some(&alias))
                                    .map(ReasoningEffort::as_str)
                            })
                            .map(str::to_owned);
                        (
                            alias,
                            model,
                            initial,
                            ReasoningBindingTarget::ActiveProvider,
                        )
                    }
                    SettingItem::SubagentRoleReasoning => {
                        let role = self.selected_settings_role().to_owned();
                        let alias = self
                            .effective_provider_for_role_target(&ModelBindingTarget::SubagentRole(
                                role.clone(),
                            ))
                            .unwrap_or("default")
                            .to_owned();
                        let model = self
                            .preferences
                            .subagent_roles
                            .get(&role)
                            .and_then(|cfg| cfg.model.clone())
                            .or_else(|| {
                                self.settings_defaults
                                    .subagent_roles
                                    .get(&role)
                                    .and_then(|cfg| cfg.model.clone())
                            })
                            .unwrap_or_else(|| format!("Subagent role: {role}"));
                        let initial = self
                            .preferences
                            .subagent_roles
                            .get(&role)
                            .and_then(|cfg| cfg.reasoning_effort.as_ref())
                            .or_else(|| {
                                self.settings_defaults
                                    .subagent_roles
                                    .get(&role)
                                    .and_then(|cfg| cfg.reasoning_effort.as_ref())
                            })
                            .map(|effort| effort.as_str().to_owned());
                        (
                            alias,
                            model,
                            initial,
                            ReasoningBindingTarget::SubagentRole(role),
                        )
                    }
                    _ => return false,
                }
            };
        let capability = matches!(target, ReasoningBindingTarget::ActiveProvider)
            .then(|| {
                self.active_model_card
                    .as_ref()
                    .and_then(|card| card.reasoning.clone())
            })
            .flatten();
        self.open_reasoning_picker_with_initial(
            alias,
            model,
            initial.as_deref(),
            capability.as_ref(),
            ModelPickerTarget::SettingsReasoning(target),
        )
    }

    pub(crate) fn apply_reasoning_binding(
        &mut self,
        target: &ReasoningBindingTarget,
        alias: &str,
        model: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) {
        if let Some(slot) = RoleSlot::from_reasoning_target(target) {
            let entry = self
                .role_override_mut(slot)
                .get_or_insert_with(RoleModelOverride::default);
            entry.reasoning_effort = reasoning_effort;
            self.set_settings_notice(Some(role_notice(slot.applies_live()).to_owned()));
            return;
        }
        match target {
            ReasoningBindingTarget::ActiveProvider => {
                let _ =
                    self.preferences
                        .set_reasoning_effort_for_model(alias, model, reasoning_effort);
                self.set_settings_notice(Some("Applied".to_owned()));
            }
            ReasoningBindingTarget::SubagentRole(role) => {
                let entry = self
                    .preferences
                    .subagent_roles
                    .entry(role.clone())
                    .or_default();
                entry.reasoning_effort = reasoning_effort;
                self.set_settings_notice(Some("Saved (applies on next session)".to_owned()));
            }
            ReasoningBindingTarget::Compaction
            | ReasoningBindingTarget::ApprovalReview
            | ReasoningBindingTarget::SubagentDefault => unreachable!(),
        }
    }

    pub(crate) fn apply_role_model_binding(
        &mut self,
        target: &ModelBindingTarget,
        alias: &str,
        model: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) {
        let live = if let Some(slot) = RoleSlot::from_model_target(target) {
            set_role_override_binding(self.role_override_mut(slot), alias, model, reasoning_effort);
            slot.applies_live()
        } else if let ModelBindingTarget::SubagentRole(role) = target {
            let entry = self
                .preferences
                .subagent_roles
                .entry(role.clone())
                .or_default();
            entry.provider = Some(alias.to_owned());
            entry.model = Some(model.to_owned());
            if let Some(effort) = reasoning_effort {
                entry.reasoning_effort = Some(effort);
            }
            false
        } else {
            return;
        };
        self.set_settings_notice(Some(role_notice(live).to_owned()));
    }

    pub(super) fn effective_provider_for_role_target(
        &self,
        target: &ModelBindingTarget,
    ) -> Option<&str> {
        let fallback = self.current_provider_alias().or_else(|| {
            self.settings_defaults
                .provider_aliases
                .first()
                .map(String::as_str)
        });
        let specific = if let Some(slot) = RoleSlot::from_model_target(target) {
            self.role_override(slot)
                .and_then(|binding| binding.provider.as_deref())
                .or(self.role_default(slot).0)
        } else if let ModelBindingTarget::SubagentRole(role) = target {
            self.preferences
                .subagent_roles
                .get(role)
                .and_then(|cfg| cfg.provider.as_deref())
                .or_else(|| {
                    self.settings_defaults
                        .subagent_roles
                        .get(role)
                        .and_then(|cfg| cfg.provider.as_deref())
                })
                .or_else(|| {
                    self.role_override(RoleSlot::SubagentDefault)
                        .and_then(|binding| binding.provider.as_deref())
                })
                .or(self.role_default(RoleSlot::SubagentDefault).0)
        } else {
            None
        };
        specific.or(fallback)
    }

    pub(super) fn set_role_slot_provider(&mut self, slot: RoleSlot, next_provider: Option<String>) {
        let model = next_provider
            .as_deref()
            .and_then(|provider| self.default_or_preferred_model(provider))
            .map(str::to_owned);
        let binding = self.role_override_mut(slot);
        let entry = binding.get_or_insert_with(RoleModelOverride::default);
        match next_provider {
            Some(provider) => {
                entry.provider = Some(provider);
                entry.model = model;
            }
            None => {
                entry.provider = None;
                entry.model = None;
            }
        }
        if entry.is_empty() {
            *binding = None;
        }
    }

    pub(super) fn mutate_selected_subagent_role(
        &mut self,
        mutate: impl FnOnce(&mut SubagentRolePreferenceOverride),
    ) {
        let role = self.selected_settings_role().to_owned();
        let entry = self
            .preferences
            .subagent_roles
            .entry(role.clone())
            .or_default();
        mutate(entry);
        if entry.is_empty() {
            self.preferences.subagent_roles.remove(&role);
        }
    }

    fn clear_selected_subagent_role_field(
        &mut self,
        clear: impl FnOnce(&mut SubagentRolePreferenceOverride),
    ) {
        let role = self.selected_settings_role().to_owned();
        if let Some(entry) = self.preferences.subagent_roles.get_mut(&role) {
            clear(entry);
            if entry.is_empty() {
                self.preferences.subagent_roles.remove(&role);
            }
        }
    }

    fn cycle_role_slot_provider(&mut self, slot: RoleSlot, direction: SettingDirection) -> bool {
        let current = self
            .role_override(slot)
            .and_then(|binding| binding.provider.as_deref());
        let Some(next_provider) =
            cycle_optional_slice(current, &self.settings_defaults.provider_aliases, direction)
        else {
            return false;
        };
        let next_provider = next_provider.map(str::to_owned);
        self.set_role_slot_provider(slot, next_provider);
        true
    }

    pub(super) fn adjust_role_setting(
        &mut self,
        item: SettingItem,
        direction: SettingDirection,
    ) -> bool {
        if let Some((slot, field)) = RoleSlot::from_item(item) {
            return match field {
                RoleSlotField::Provider => self.cycle_role_slot_provider(slot, direction),
                RoleSlotField::Reasoning => {
                    cycle_role_override_reasoning(self.role_override_mut(slot), direction);
                    true
                }
                RoleSlotField::Model => false,
            };
        }
        match item {
            SettingItem::SubagentRoleSelector => {
                let roles = self.subagent_role_names();
                if roles.is_empty() {
                    return false;
                }
                let current = self.selected_settings_role().to_owned();
                let index = roles.iter().position(|name| name == &current).unwrap_or(0);
                let len = roles.len();
                let next = match direction {
                    SettingDirection::Previous => (index + len - 1) % len,
                    SettingDirection::Next => (index + 1) % len,
                };
                if let Some(Overlay::Settings(settings)) = self.overlay_mut() {
                    settings.set_selected_role(roles[next].clone());
                }
                false
            }
            SettingItem::SubagentRoleEnabled => {
                self.mutate_selected_subagent_role(|entry| {
                    super::cycle_opt_bool(&mut entry.enabled, direction);
                });
                true
            }
            SettingItem::SubagentRoleProvider => {
                let role = self.selected_settings_role().to_owned();
                let current = self
                    .preferences
                    .subagent_roles
                    .get(&role)
                    .and_then(|cfg| cfg.provider.as_deref());
                let Some(next_provider) = cycle_optional_slice(
                    current,
                    &self.settings_defaults.provider_aliases,
                    direction,
                ) else {
                    return false;
                };
                let next_provider = next_provider.map(str::to_owned);
                let model = next_provider
                    .as_deref()
                    .and_then(|provider| self.default_or_preferred_model(provider))
                    .map(str::to_owned);
                self.mutate_selected_subagent_role(|entry| {
                    entry.provider = next_provider;
                    entry.model = model;
                });
                true
            }
            SettingItem::SubagentRoleReasoning => {
                let current = self
                    .preferences
                    .subagent_roles
                    .get(self.selected_settings_role())
                    .and_then(|cfg| cfg.reasoning_effort.as_ref())
                    .map(ReasoningEffort::as_str);
                let next = cycle_reasoning_preset(current, direction);
                self.mutate_selected_subagent_role(|entry| {
                    entry.reasoning_effort = next;
                });
                true
            }
            SettingItem::SubagentRoleMaxTurns => {
                self.mutate_selected_subagent_role(|entry| {
                    super::cycle_slice(&mut entry.max_model_turns, &ROLE_MAX_TURNS, direction);
                });
                true
            }
            SettingItem::SubagentRoleTimeout => {
                self.mutate_selected_subagent_role(|entry| {
                    super::cycle_slice(&mut entry.timeout_secs, &ROLE_TIMEOUTS, direction);
                });
                true
            }
            _ => false,
        }
    }

    pub(super) fn reset_role_setting(&mut self, item: SettingItem) -> bool {
        if let Some((slot, field)) = RoleSlot::from_item(item) {
            match field {
                RoleSlotField::Provider | RoleSlotField::Model => {
                    clear_role_provider_model(self.role_override_mut(slot));
                }
                RoleSlotField::Reasoning => clear_role_reasoning(self.role_override_mut(slot)),
            }
            return true;
        }
        match item {
            SettingItem::SubagentRoleEnabled => {
                self.clear_selected_subagent_role_field(|entry| entry.enabled = None);
                true
            }
            SettingItem::SubagentRoleProvider | SettingItem::SubagentRoleModel => {
                self.clear_selected_subagent_role_field(|entry| {
                    entry.provider = None;
                    entry.model = None;
                });
                true
            }
            SettingItem::SubagentRoleReasoning => {
                self.clear_selected_subagent_role_field(|entry| entry.reasoning_effort = None);
                true
            }
            SettingItem::SubagentRoleMaxTurns => {
                self.clear_selected_subagent_role_field(|entry| entry.max_model_turns = None);
                true
            }
            SettingItem::SubagentRoleTimeout => {
                self.clear_selected_subagent_role_field(|entry| entry.timeout_secs = None);
                true
            }
            _ => false,
        }
    }

    pub(super) fn is_role_setting_overridden(&self, item: SettingItem) -> bool {
        if let Some((slot, field)) = RoleSlot::from_item(item) {
            return self.role_override(slot).is_some_and(|binding| match field {
                RoleSlotField::Provider => binding.provider.is_some(),
                RoleSlotField::Model => binding.model.is_some(),
                RoleSlotField::Reasoning => binding.reasoning_effort.is_some(),
            });
        }
        let role = self.selected_settings_role();
        let role_pref = self.preferences.subagent_roles.get(role);
        match item {
            SettingItem::SubagentRoleEnabled => role_pref.is_some_and(|r| r.enabled.is_some()),
            SettingItem::SubagentRoleProvider => role_pref.is_some_and(|r| r.provider.is_some()),
            SettingItem::SubagentRoleModel => role_pref.is_some_and(|r| r.model.is_some()),
            SettingItem::SubagentRoleReasoning => {
                role_pref.is_some_and(|r| r.reasoning_effort.is_some())
            }
            SettingItem::SubagentRoleMaxTurns => {
                role_pref.is_some_and(|r| r.max_model_turns.is_some())
            }
            SettingItem::SubagentRoleTimeout => role_pref.is_some_and(|r| r.timeout_secs.is_some()),
            _ => false,
        }
    }

    pub(super) fn role_setting_value(&self, item: SettingItem) -> String {
        if let Some((slot, field)) = RoleSlot::from_item(item) {
            let override_binding = self.role_override(slot);
            let (default_provider, default_model, default_effort) = self.role_default(slot);
            return match field {
                RoleSlotField::Provider => super::inherited_value(
                    override_binding.and_then(|binding| binding.provider.as_deref()),
                    default_provider.or(Some("primary")),
                ),
                RoleSlotField::Model => format_pickable_model(
                    override_binding.and_then(|binding| binding.model.as_deref()),
                    default_model,
                ),
                RoleSlotField::Reasoning => format!(
                    "{} ▸",
                    super::inherited_value(
                        override_binding
                            .and_then(|binding| binding.reasoning_effort.as_ref())
                            .map(ReasoningEffort::as_str),
                        default_effort
                            .map(ReasoningEffort::as_str)
                            .or_else(|| slot.fallback_reasoning_label()),
                    )
                ),
            };
        }
        let role = self.selected_settings_role();
        let role_pref = self.preferences.subagent_roles.get(role);
        let role_default = self.settings_defaults.subagent_roles.get(role);
        match item {
            SettingItem::SubagentRoleSelector => format!("◂ {role} ▸"),
            SettingItem::SubagentRoleEnabled => super::opt_bool_value(
                role_pref.and_then(|r| r.enabled),
                role_default.is_none_or(|r| r.enabled),
            ),
            SettingItem::SubagentRoleProvider => super::inherited_value(
                role_pref.and_then(|r| r.provider.as_deref()),
                role_default
                    .and_then(|r| r.provider.as_deref())
                    .or(Some("subagent default")),
            ),
            SettingItem::SubagentRoleModel => format_pickable_model(
                role_pref.and_then(|r| r.model.as_deref()),
                role_default.and_then(|r| r.model.as_deref()),
            ),
            SettingItem::SubagentRoleReasoning => format!(
                "{} ▸",
                super::inherited_value(
                    role_pref
                        .and_then(|r| r.reasoning_effort.as_ref())
                        .map(ReasoningEffort::as_str),
                    role_default
                        .and_then(|r| r.reasoning_effort.as_ref())
                        .map(ReasoningEffort::as_str),
                )
            ),
            SettingItem::SubagentRoleMaxTurns => role_pref
                .and_then(|r| r.max_model_turns)
                .map(|turns| format!("{turns} turns"))
                .unwrap_or_else(|| {
                    role_default
                        .and_then(|r| r.max_model_turns)
                        .map(|turns| format!("Inherit ({turns})"))
                        .unwrap_or_else(|| "Inherit".to_owned())
                }),
            SettingItem::SubagentRoleTimeout => role_pref
                .and_then(|r| r.timeout_secs)
                .map(|secs| format!("{secs}s"))
                .unwrap_or_else(|| {
                    role_default
                        .and_then(|r| r.timeout_secs)
                        .map(|secs| format!("Inherit ({secs}s)"))
                        .unwrap_or_else(|| "Inherit".to_owned())
                }),
            _ => String::new(),
        }
    }

    pub(super) fn subagent_role_names(&self) -> Vec<String> {
        let mut names = self.settings_defaults.subagent_role_names.clone();
        for name in self.preferences.subagent_roles.keys() {
            if !names.iter().any(|existing| existing == name) {
                names.push(name.clone());
            }
        }
        names
    }

    pub(super) fn default_or_preferred_model(&self, provider: &str) -> Option<&str> {
        self.preferences.model_for_provider(provider).or_else(|| {
            self.settings_defaults
                .default_model_for_provider(Some(provider))
        })
    }
}

fn role_notice(applies_live: bool) -> &'static str {
    if applies_live {
        "Applied"
    } else {
        "Saved (applies on next session)"
    }
}

fn set_role_override_binding(
    slot: &mut Option<RoleModelOverride>,
    alias: &str,
    model: &str,
    reasoning_effort: Option<ReasoningEffort>,
) {
    let entry = slot.get_or_insert_with(RoleModelOverride::default);
    entry.provider = Some(alias.to_owned());
    entry.model = Some(model.to_owned());
    if let Some(effort) = reasoning_effort {
        entry.reasoning_effort = Some(effort);
    }
}

fn clear_role_provider_model(slot: &mut Option<RoleModelOverride>) {
    if let Some(entry) = slot.as_mut() {
        entry.provider = None;
        entry.model = None;
        if entry.is_empty() {
            *slot = None;
        }
    }
}

fn clear_role_reasoning(slot: &mut Option<RoleModelOverride>) {
    if let Some(entry) = slot.as_mut() {
        entry.reasoning_effort = None;
        if entry.is_empty() {
            *slot = None;
        }
    }
}

fn cycle_role_override_reasoning(
    slot: &mut Option<RoleModelOverride>,
    direction: SettingDirection,
) {
    let current = slot
        .as_ref()
        .and_then(|binding| binding.reasoning_effort.as_ref())
        .map(ReasoningEffort::as_str);
    let next = cycle_reasoning_preset(current, direction);
    let entry = slot.get_or_insert_with(RoleModelOverride::default);
    entry.reasoning_effort = next;
    if entry.is_empty() {
        *slot = None;
    }
}

fn cycle_reasoning_preset(
    current: Option<&str>,
    direction: SettingDirection,
) -> Option<ReasoningEffort> {
    cycle_optional_slice(current, &REASONING_EFFORT_PRESETS, direction)
        .flatten()
        .map(|preset| {
            ReasoningEffort::new(preset).expect("preset reasoning effort should validate")
        })
}

fn format_pickable_model(override_model: Option<&str>, inherited: Option<&str>) -> String {
    match override_model {
        Some(model) => format!("{model} ▸"),
        None => match inherited {
            Some(model) => format!("Inherit ({model}) ▸"),
            None => "Inherit ▸".to_owned(),
        },
    }
}
