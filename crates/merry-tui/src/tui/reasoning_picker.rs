use super::{
    fuzzy::fuzzy_match,
    input::{TextInput, TextInputViewport},
    preferences::REASONING_EFFORT_PRESETS,
    provider_selection::ModelPickerTarget,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::providers::ReasoningEffort;

const PAGE_STEP: usize = 6;
pub(crate) const DEFAULT_REASONING_LABEL: &str = "Default (auto)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReasoningOptionRow {
    pub(crate) label: &'static str,
    pub(crate) value: Option<&'static str>,
    pub(crate) positions: Vec<usize>,
    pub(crate) is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReasoningPickerOverlay {
    alias: String,
    model: String,
    target: ModelPickerTarget,
    active_effort: Option<String>,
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
            query: TextInput::default(),
            selected: 0,
            scroll_offset: 0,
            error: None,
        }
    }

    pub(crate) fn with_initial_value(mut self, initial: Option<&str>) -> Self {
        let trimmed = initial.map(str::trim).filter(|value| !value.is_empty());
        self.active_effort = trimmed.map(str::to_owned);
        if let Some(initial) = trimmed {
            if let Some(index) = REASONING_EFFORT_PRESETS
                .iter()
                .position(|preset| *preset == initial)
            {
                // Row 0 is "Default (inherit)", presets follow at 1..=N.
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
            let mut rows = Vec::with_capacity(REASONING_EFFORT_PRESETS.len() + 1);
            rows.push(ReasoningOptionRow {
                label: DEFAULT_REASONING_LABEL,
                value: None,
                positions: Vec::new(),
                is_active: default_active,
            });
            for preset in REASONING_EFFORT_PRESETS {
                rows.push(ReasoningOptionRow {
                    label: preset,
                    value: Some(preset),
                    positions: Vec::new(),
                    is_active: self.active_effort.as_deref() == Some(preset),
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
                    label: DEFAULT_REASONING_LABEL,
                    value: None,
                    positions: m.positions,
                    is_active: default_active,
                },
            ));
        }
        for (idx, preset) in REASONING_EFFORT_PRESETS.iter().enumerate() {
            if let Some(m) = fuzzy_match(preset, query) {
                scored.push((
                    m.score,
                    idx + 1,
                    ReasoningOptionRow {
                        label: preset,
                        value: Some(preset),
                        positions: m.positions,
                        is_active: self.active_effort.as_deref() == Some(*preset),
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
            && !REASONING_EFFORT_PRESETS.contains(&query))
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
                    let reasoning_effort = option.value.map(|value| {
                        ReasoningEffort::new(value)
                            .expect("built-in reasoning effort should validate")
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
        let labels: Vec<&str> = picker.visible_options().iter().map(|r| r.label).collect();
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
}
