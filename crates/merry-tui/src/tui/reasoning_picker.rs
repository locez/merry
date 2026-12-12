use super::{
    fuzzy::fuzzy_match,
    input::{TextInput, TextInputViewport},
    preferences::REASONING_EFFORT_PRESETS,
    provider_selection::ModelPickerTarget,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::providers::{ReasoningCapability, ReasoningEffort};

const PAGE_STEP: usize = 6;
pub(crate) const DEFAULT_REASONING_LABEL: &str = "Default (auto)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReasoningOptionRow {
    pub(crate) label: String,
    pub(crate) value: Option<String>,
    pub(crate) is_model_default: bool,
    pub(crate) positions: Vec<usize>,
    pub(crate) is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReasoningPickerOverlay {
    alias: String,
    model: String,
    target: ModelPickerTarget,
    active_effort: Option<String>,
    presets: Vec<String>,
    model_default_effort: Option<String>,
    reasoning_unsupported: bool,
    capability_resolved: bool,
    query: TextInput,
    selected: usize,
    scroll_offset: usize,
    error: Option<String>,
}

impl ReasoningPickerOverlay {
    pub(crate) fn new(alias: String, model: String, target: ModelPickerTarget) -> Self {
        Self {
            alias,
            model,
            target,
            active_effort: None,
            presets: REASONING_EFFORT_PRESETS
                .iter()
                .map(|preset| (*preset).to_owned())
                .collect(),
            model_default_effort: None,
            reasoning_unsupported: false,
            capability_resolved: false,
            query: TextInput::default(),
            selected: 0,
            scroll_offset: 0,
            error: None,
        }
    }

    pub(crate) fn needs_capability_resolution(&self) -> bool {
        !self.capability_resolved
    }

    pub(crate) fn apply_capability(&mut self, capability: Option<&ReasoningCapability>) {
        self.capability_resolved = true;
        match capability {
            Some(cap) if !cap.supported => {
                self.presets.clear();
                self.model_default_effort = None;
                self.reasoning_unsupported = true;
            }
            Some(cap) => {
                self.reasoning_unsupported = false;
                self.presets = if cap.supported_efforts.is_empty() {
                    REASONING_EFFORT_PRESETS
                        .iter()
                        .map(|preset| (*preset).to_owned())
                        .collect()
                } else {
                    cap.supported_efforts
                        .iter()
                        .map(|effort| effort.as_str().to_owned())
                        .collect()
                };
                self.model_default_effort = cap
                    .default_effort
                    .as_ref()
                    .map(|effort| effort.as_str().to_owned());
            }
            None => {
                self.reasoning_unsupported = false;
                self.presets = REASONING_EFFORT_PRESETS
                    .iter()
                    .map(|preset| (*preset).to_owned())
                    .collect();
                self.model_default_effort = None;
            }
        }
        if self.query.text().trim().is_empty() {
            self.selected = self
                .active_effort
                .as_deref()
                .and_then(|active| self.presets.iter().position(|preset| preset == active))
                .map_or(0, |index| index + 1);
        }
        let count = self.option_count();
        self.selected = if count == 0 {
            0
        } else {
            self.selected.min(count - 1)
        };
        self.scroll_offset = if self.selected == 0 {
            0
        } else {
            self.scroll_offset(10)
        };
    }

    pub(crate) fn with_initial_value(mut self, initial: Option<&str>) -> Self {
        let trimmed = initial.map(str::trim).filter(|value| !value.is_empty());
        self.active_effort = trimmed.map(str::to_owned);
        if let Some(initial) = trimmed {
            if let Some(index) = self.presets.iter().position(|preset| preset == initial) {
                // Row 0 is "Default (auto)", presets follow at 1..=N.
                self.selected = index + 1;
            } else {
                self.query.replace_text(initial.to_owned());
                self.selected = 0;
            }
        } else {
            self.selected = 0;
        }
        self
    }

    pub(crate) fn is_reasoning_unsupported(&self) -> bool {
        self.reasoning_unsupported
    }

    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn query(&self) -> &str {
        self.query.text()
    }

    pub(crate) fn query_viewport(&self, width: usize) -> TextInputViewport {
        self.query.viewport_single_line(width)
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn scroll_offset(&self, viewport_height: usize) -> usize {
        let height = viewport_height.max(1);
        let mut offset = self.scroll_offset;
        if self.selected < offset {
            offset = self.selected;
        } else if self.selected >= offset.saturating_add(height) {
            offset = self.selected.saturating_add(1).saturating_sub(height);
        }
        let max_offset = self.option_count().saturating_sub(height);
        offset.min(max_offset)
    }

    pub(crate) fn select(&mut self, index: usize) {
        let count = self.option_count();
        if index < count {
            self.selected = index;
            self.scroll_offset = self.scroll_offset(10);
        }
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn clear_query(&mut self) {
        if !self.query.text().is_empty() {
            self.query.clear();
            self.selected = 0;
            self.scroll_offset = 0;
            self.error = None;
        }
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        let single_line = crate::text::single_line_paste_collapsed(text);
        self.query.insert_str(&single_line);
        self.selected = 0;
        self.scroll_offset = 0;
        self.error = None;
    }

    pub(crate) fn visible_options(&self) -> Vec<ReasoningOptionRow> {
        let query = self.query.text().trim();
        let default_active = self.active_effort.is_none();

        if query.is_empty() {
            let mut rows = Vec::with_capacity(self.presets.len() + 1);
            rows.push(ReasoningOptionRow {
                label: DEFAULT_REASONING_LABEL.to_owned(),
                value: None,
                is_model_default: false,
                positions: Vec::new(),
                is_active: default_active,
            });
            for preset in &self.presets {
                rows.push(ReasoningOptionRow {
                    label: preset.clone(),
                    value: Some(preset.clone()),
                    is_model_default: self.model_default_effort.as_deref() == Some(preset.as_str()),
                    positions: Vec::new(),
                    is_active: self.active_effort.as_deref() == Some(preset.as_str()),
                });
            }
            return rows;
        }

        let mut scored: Vec<(i32, usize, ReasoningOptionRow)> = Vec::new();
        if let Some(m) = fuzzy_match(DEFAULT_REASONING_LABEL, query) {
            scored.push((
                m.score,
                0,
                ReasoningOptionRow {
                    label: DEFAULT_REASONING_LABEL.to_owned(),
                    value: None,
                    is_model_default: false,
                    positions: m.positions,
                    is_active: default_active,
                },
            ));
        }
        for (idx, preset) in self.presets.iter().enumerate() {
            if let Some(m) = fuzzy_match(preset, query) {
                scored.push((
                    m.score,
                    idx + 1,
                    ReasoningOptionRow {
                        label: preset.clone(),
                        value: Some(preset.clone()),
                        is_model_default: self.model_default_effort.as_deref()
                            == Some(preset.as_str()),
                        positions: m.positions,
                        is_active: self.active_effort.as_deref() == Some(preset.as_str()),
                    },
                ));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, _, row)| row).collect()
    }

    pub(crate) fn custom_candidate(&self) -> Option<&str> {
        let query = self.query.text().trim();
        let lower = query.to_ascii_lowercase();
        (!query.is_empty()
            && !matches!(lower.as_str(), "default" | "inherit" | "off" | "none")
            && !self.presets.iter().any(|preset| preset == query))
        .then_some(query)
    }

    pub(crate) fn option_count(&self) -> usize {
        self.visible_options().len() + usize::from(self.custom_candidate().is_some())
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ReasoningPickerAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                if !self.query.text().is_empty() {
                    self.clear_query();
                    ReasoningPickerAction::Consumed
                } else {
                    ReasoningPickerAction::Back
                }
            }
            KeyCode::Down => {
                self.move_selection(1);
                ReasoningPickerAction::Consumed
            }
            KeyCode::Up => {
                self.move_selection(-1);
                ReasoningPickerAction::Consumed
            }
            KeyCode::Char('n') if ctrl => {
                self.move_selection(1);
                ReasoningPickerAction::Consumed
            }
            KeyCode::Char('p') if ctrl => {
                self.move_selection(-1);
                ReasoningPickerAction::Consumed
            }
            KeyCode::PageDown => {
                self.move_selection(PAGE_STEP as isize);
                ReasoningPickerAction::Consumed
            }
            KeyCode::PageUp => {
                self.move_selection(-(PAGE_STEP as isize));
                ReasoningPickerAction::Consumed
            }
            KeyCode::Enter => {
                let options = self.visible_options();
                if let Some(option) = options.get(self.selected) {
                    let reasoning_effort = option.value.as_deref().map(|value| {
                        ReasoningEffort::new(value)
                            .expect("preset reasoning effort should validate")
                    });
                    ReasoningPickerAction::SelectReasoning {
                        alias: self.alias.clone(),
                        model: self.model.clone(),
                        reasoning_effort,
                        target: self.target.clone(),
                    }
                } else if let Some(custom) = self.custom_candidate() {
                    match ReasoningEffort::new(custom) {
                        Ok(reasoning_effort) => ReasoningPickerAction::SelectReasoning {
                            alias: self.alias.clone(),
                            model: self.model.clone(),
                            reasoning_effort: Some(reasoning_effort),
                            target: self.target.clone(),
                        },
                        Err(error) => {
                            self.error = Some(error.to_string());
                            ReasoningPickerAction::Consumed
                        }
                    }
                } else {
                    ReasoningPickerAction::Consumed
                }
            }
            _ => {
                self.query.handle_key(key);
                self.selected = 0;
                self.scroll_offset = 0;
                self.error = None;
                ReasoningPickerAction::Consumed
            }
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.option_count();
        if count == 0 {
            self.selected = 0;
            self.scroll_offset = 0;
            return;
        }
        self.selected = if delta < 0 {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected
                .saturating_add(delta as usize)
                .min(count.saturating_sub(1))
        };
        self.scroll_offset = self.scroll_offset(10);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReasoningPickerAction {
    Consumed,
    Back,
    SelectReasoning {
        alias: String,
        model: String,
        reasoning_effort: Option<ReasoningEffort>,
        target: ModelPickerTarget,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_picker_includes_default_inherit_and_preselects_active_effort() {
        let mut picker = ReasoningPickerOverlay::new(
            "opencode".to_owned(),
            "model-a".to_owned(),
            ModelPickerTarget::QuickReasoning,
        )
        .with_initial_value(Some("high"));
        assert_eq!(picker.option_count(), REASONING_EFFORT_PRESETS.len() + 1);
        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ReasoningPickerAction::SelectReasoning {
                alias: "opencode".to_owned(),
                model: "model-a".to_owned(),
                reasoning_effort: Some(ReasoningEffort::new("high").expect("preset is valid")),
                target: ModelPickerTarget::QuickReasoning,
            }
        );

        let mut default_picker = ReasoningPickerOverlay::new(
            "opencode".to_owned(),
            "model-a".to_owned(),
            ModelPickerTarget::QuickReasoning,
        );
        assert_eq!(
            default_picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ReasoningPickerAction::SelectReasoning {
                alias: "opencode".to_owned(),
                model: "model-a".to_owned(),
                reasoning_effort: None,
                target: ModelPickerTarget::QuickReasoning,
            }
        );
    }

    #[test]
    fn reasoning_picker_fuzzy_filters_presets_and_keeps_custom_value_selectable() {
        let mut picker = ReasoningPickerOverlay::new(
            "opencode".to_owned(),
            "model-a".to_owned(),
            ModelPickerTarget::ActiveProvider,
        );
        picker.insert_paste("hi");
        let labels: Vec<String> = picker
            .visible_options()
            .into_iter()
            .map(|r| r.label)
            .collect();
        assert_eq!(labels, vec!["high", "xhigh"]);
        assert_eq!(picker.custom_candidate(), Some("hi"));
        assert_eq!(picker.option_count(), 3);

        let _ = picker.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let _ = picker.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ReasoningPickerAction::SelectReasoning {
                alias: "opencode".to_owned(),
                model: "model-a".to_owned(),
                reasoning_effort: Some(ReasoningEffort::new("hi").expect("custom is valid")),
                target: ModelPickerTarget::ActiveProvider,
            }
        );
    }

    #[test]
    fn reasoning_picker_adapts_to_model_card_capability_states() {
        let cap = ReasoningCapability {
            supported: true,
            supported_efforts: vec![
                ReasoningEffort::new("low").unwrap(),
                ReasoningEffort::new("high").unwrap(),
            ],
            default_effort: Some(ReasoningEffort::new("low").unwrap()),
        };
        let mut picker = ReasoningPickerOverlay::new(
            "openai".to_owned(),
            "gpt-5.4".to_owned(),
            ModelPickerTarget::QuickReasoning,
        );
        picker.apply_capability(Some(&cap));
        let rows = picker.visible_options();
        assert_eq!(
            rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            vec![DEFAULT_REASONING_LABEL, "low", "high"]
        );
        assert!(rows[1].is_model_default);
        assert!(!rows[2].is_model_default);
        assert!(!picker.is_reasoning_unsupported());

        let unsupported = ReasoningCapability {
            supported: false,
            supported_efforts: Vec::new(),
            default_effort: None,
        };
        let mut non_thinking = ReasoningPickerOverlay::new(
            "openai".to_owned(),
            "gpt-4o-mini".to_owned(),
            ModelPickerTarget::QuickReasoning,
        );
        non_thinking.apply_capability(Some(&unsupported));
        assert!(non_thinking.is_reasoning_unsupported());
        assert_eq!(non_thinking.visible_options().len(), 1);
        non_thinking.insert_paste("high");
        assert_eq!(non_thinking.custom_candidate(), Some("high"));

        // Shrinking presets after initial selection realigns/clamps selected so Enter still works.
        let mut role_picker = ReasoningPickerOverlay::new(
            "openai".to_owned(),
            "gpt-4o-mini".to_owned(),
            ModelPickerTarget::ActiveProvider,
        )
        .with_initial_value(Some("xhigh"));
        assert!(role_picker.needs_capability_resolution());
        assert!(role_picker.selected() > 1);
        role_picker.apply_capability(Some(&unsupported));
        assert!(!role_picker.needs_capability_resolution());
        assert_eq!(role_picker.selected(), 0);
        assert_eq!(
            role_picker.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ReasoningPickerAction::SelectReasoning {
                alias: "openai".to_owned(),
                model: "gpt-4o-mini".to_owned(),
                reasoning_effort: None,
                target: ModelPickerTarget::ActiveProvider,
            }
        );
    }
}
