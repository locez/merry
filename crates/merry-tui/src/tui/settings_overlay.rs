//! Grouped Settings Workbench state, focus/drill-down navigation, and key handling.

mod items;

pub(crate) use items::{SettingItem, SettingsCategory};

use super::{
    input::TextInput, keymap::KeyAction, overlay::OverlayKeyResult, preferences::TuiPreferences,
    provider_overlay::ProviderOverlayAction,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Which pane currently owns keyboard input in the Settings Workbench.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SettingsFocus {
    #[default]
    Categories,
    Items,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingDirection {
    Previous,
    Next,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingsInlineEditor {
    pub(crate) item: SettingItem,
    pub(crate) input: TextInput,
}

/// One selectable option in a Settings option list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingChoice {
    pub(crate) label: String,
    pub(crate) current: bool,
}

/// Option list opened with Enter on a multi-choice setting. Moving the selection previews the
/// option live; Enter keeps it and Esc (or closing Settings) restores the snapshot taken when
/// the list opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingsChoiceMenu {
    item: SettingItem,
    choices: Vec<SettingChoice>,
    selected: usize,
    original_preferences: TuiPreferences,
    original_role: String,
}

/// Values to restore when a choice list is cancelled.
pub(crate) struct ChoiceMenuSnapshot {
    pub(crate) preferences: TuiPreferences,
    pub(crate) role: String,
}

/// A choice list that was just closed: what was highlighted and what to restore.
pub(crate) struct ClosedChoiceMenu {
    pub(crate) item: SettingItem,
    pub(crate) index: usize,
    /// The highlighted option is the one that was active when the list opened.
    pub(crate) selects_original: bool,
    pub(crate) snapshot: ChoiceMenuSnapshot,
}

impl SettingsChoiceMenu {
    fn new(
        item: SettingItem,
        choices: Vec<SettingChoice>,
        original_preferences: TuiPreferences,
        original_role: String,
    ) -> Self {
        let selected = choices
            .iter()
            .position(|choice| choice.current)
            .unwrap_or(0);
        Self {
            item,
            choices,
            selected,
            original_preferences,
            original_role,
        }
    }

    pub(crate) fn item(&self) -> SettingItem {
        self.item
    }

    pub(crate) fn choices(&self) -> &[SettingChoice] {
        &self.choices
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn select(&mut self, index: usize) {
        if !self.choices.is_empty() {
            self.selected = index.min(self.choices.len() - 1);
        }
    }

    /// Whether `index` is the option that was active when the list opened. Choosing it must
    /// restore the snapshot rather than re-apply it: re-applying a provider option rewrites its
    /// paired model and would clobber a custom model override.
    fn is_original(&self, index: usize) -> bool {
        self.choices.get(index).is_some_and(|choice| choice.current)
    }

    /// The values from when the list opened, if `index` is the originally active option.
    pub(crate) fn original_snapshot(&self, index: usize) -> Option<(&TuiPreferences, &str)> {
        self.is_original(index)
            .then_some((&self.original_preferences, self.original_role.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingsOverlay {
    category: SettingsCategory,
    focus: SettingsFocus,
    compact: bool,
    selected: usize,
    selected_role: String,
    inline_editor: Option<SettingsInlineEditor>,
    choice_menu: Option<SettingsChoiceMenu>,
    capturing_shortcut: Option<KeyAction>,
    notice: Option<String>,
}

impl Default for SettingsOverlay {
    fn default() -> Self {
        Self::for_viewport(false)
    }
}

impl SettingsOverlay {
    pub(crate) fn for_viewport(compact: bool) -> Self {
        Self {
            category: SettingsCategory::default(),
            focus: SettingsFocus::Categories,
            compact,
            selected: 0,
            selected_role: "explore".to_owned(),
            inline_editor: None,
            choice_menu: None,
            capturing_shortcut: None,
            notice: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_compact(&self) -> bool {
        self.compact
    }

    pub(crate) fn set_compact(&mut self, compact: bool) {
        self.compact = compact;
    }

    pub(crate) fn category(&self) -> SettingsCategory {
        self.category
    }

    pub(crate) fn focus(&self) -> SettingsFocus {
        self.focus
    }

    pub(crate) fn selected_index(&self) -> usize {
        self.selected
    }

    pub(crate) fn selected_role(&self) -> &str {
        &self.selected_role
    }

    pub(crate) fn set_selected_role(&mut self, role: String) {
        self.selected_role = role;
    }

    pub(crate) fn choice_menu(&self) -> Option<&SettingsChoiceMenu> {
        self.choice_menu.as_ref()
    }

    pub(crate) fn choice_menu_mut(&mut self) -> Option<&mut SettingsChoiceMenu> {
        self.choice_menu.as_mut()
    }

    pub(crate) fn open_choice_menu(
        &mut self,
        item: SettingItem,
        choices: Vec<SettingChoice>,
        original_preferences: TuiPreferences,
    ) {
        if choices.is_empty() {
            return;
        }
        self.choice_menu = Some(SettingsChoiceMenu::new(
            item,
            choices,
            original_preferences,
            self.selected_role.clone(),
        ));
        self.notice = None;
    }

    /// Closes the choice list, returning its selection and the values to restore on cancel.
    pub(crate) fn take_choice_menu(&mut self) -> Option<ClosedChoiceMenu> {
        let menu = self.choice_menu.take()?;
        Some(ClosedChoiceMenu {
            item: menu.item,
            index: menu.selected,
            selects_original: menu.is_original(menu.selected),
            snapshot: ChoiceMenuSnapshot {
                preferences: menu.original_preferences,
                role: menu.original_role,
            },
        })
    }

    pub(crate) fn capturing_shortcut(&self) -> Option<KeyAction> {
        self.capturing_shortcut
    }

    pub(crate) fn is_capturing_shortcut(&self) -> bool {
        self.capturing_shortcut.is_some()
    }

    pub(crate) fn selected_item(&self) -> Option<SettingItem> {
        let items = self.category.items();
        if items.is_empty()
            || (self.category == SettingsCategory::Permissions && self.selected >= items.len())
        {
            None
        } else {
            Some(items[self.selected.min(items.len() - 1)])
        }
    }

    pub(crate) fn selected_permission_entry_index(&self) -> Option<usize> {
        if self.category != SettingsCategory::Permissions {
            return None;
        }
        let static_len = self.category.items().len();
        self.selected.checked_sub(static_len)
    }

    pub(crate) fn select_permission_entry(&mut self, managed_index: usize, extra_items: usize) {
        self.category = SettingsCategory::Permissions;
        self.focus = SettingsFocus::Items;
        self.choice_menu = None;
        self.capturing_shortcut = None;
        let static_len = SettingsCategory::Permissions.items().len();
        let max_index = static_len.saturating_add(extra_items).saturating_sub(1);
        self.selected = static_len.saturating_add(managed_index).min(max_index);
        self.notice = None;
    }

    pub(crate) fn clamp_selection(&mut self, extra_permission_items: usize) {
        let extra = if self.category == SettingsCategory::Permissions {
            extra_permission_items
        } else {
            0
        };
        let total = self.category.items().len().saturating_add(extra);
        if total == 0 {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(total - 1);
        }
    }

    pub(crate) fn select_category(&mut self, category: SettingsCategory) {
        if self.category != category {
            self.category = category;
            self.selected = 0;
            self.notice = None;
        }
        self.choice_menu = None;
        self.capturing_shortcut = None;
        self.focus = SettingsFocus::Items;
    }

    pub(crate) fn select_item(&mut self, item: SettingItem) {
        let category = item.category();
        self.category = category;
        self.focus = SettingsFocus::Items;
        self.choice_menu = None;
        self.capturing_shortcut = None;
        if let Some(index) = category
            .items()
            .iter()
            .position(|candidate| *candidate == item)
        {
            self.selected = index;
            self.notice = None;
        }
    }

    pub(crate) fn editor_for(&self, item: SettingItem) -> Option<&TextInput> {
        self.inline_editor
            .as_ref()
            .filter(|editor| editor.item == item)
            .map(|editor| &editor.input)
    }

    pub(crate) fn is_editing(&self) -> bool {
        self.inline_editor.is_some()
    }

    fn enter_result(item: SettingItem) -> OverlayKeyResult {
        match item {
            item if item.opens_inline_editor() => OverlayKeyResult::BeginSettingEdit(item),
            item if item.opens_model_picker() => OverlayKeyResult::PickSettingModel(item),
            item if item.opens_reasoning_picker() => OverlayKeyResult::PickSettingReasoning(item),
            SettingItem::ActiveProvider | SettingItem::ManageProviders => {
                OverlayKeyResult::Provider(ProviderOverlayAction::OpenProviderManager)
            }
            item if item.is_toggle() => OverlayKeyResult::ToggleSetting(item),
            item => OverlayKeyResult::OpenSettingChoices(item),
        }
    }

    pub(crate) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub(crate) fn begin_inline_edit(&mut self, item: SettingItem, value: String) {
        let mut input = TextInput::default();
        input.replace_text(value);
        self.inline_editor = Some(SettingsInlineEditor { item, input });
        self.choice_menu = None;
        self.notice = None;
    }

    pub(crate) fn set_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        if let Some(editor) = self.inline_editor.as_mut() {
            let single_line = crate::text::single_line_paste_stripped(text);
            editor.input.insert_str(&single_line);
        }
    }

    pub(crate) fn handle_key_with_extra(
        &mut self,
        key: KeyEvent,
        extra_permission_items: usize,
    ) -> OverlayKeyResult {
        if let Some(editor) = self.inline_editor.as_mut() {
            return match key.code {
                KeyCode::Esc => {
                    self.inline_editor = None;
                    OverlayKeyResult::Consumed
                }
                KeyCode::Enter => {
                    let item = editor.item;
                    let value = editor.input.text().to_owned();
                    self.inline_editor = None;
                    OverlayKeyResult::CommitSettingEdit { item, value }
                }
                _ => {
                    editor.input.handle_key(key);
                    OverlayKeyResult::Consumed
                }
            };
        }

        if let Some(action) = self.capturing_shortcut.take() {
            if key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE {
                return OverlayKeyResult::Consumed;
            }
            return OverlayKeyResult::CaptureShortcut { action, key };
        }

        if let Some(menu) = self.choice_menu.as_mut() {
            let last = menu.choices.len().saturating_sub(1);
            let previous = menu.selected;
            menu.selected = match key.code {
                KeyCode::Down => (menu.selected + 1).min(last),
                KeyCode::Up => menu.selected.saturating_sub(1),
                KeyCode::Home | KeyCode::PageUp => 0,
                KeyCode::End | KeyCode::PageDown => last,
                _ => menu.selected,
            };
            return match key.code {
                KeyCode::Esc | KeyCode::Left | KeyCode::Backspace => {
                    OverlayKeyResult::CancelSettingChoice
                }
                KeyCode::Enter | KeyCode::Char(' ') => OverlayKeyResult::CommitSettingChoice,
                _ if menu.selected != previous => OverlayKeyResult::PreviewSettingChoice {
                    item: menu.item,
                    index: menu.selected,
                },
                _ => OverlayKeyResult::Consumed,
            };
        }

        match key.code {
            KeyCode::Esc => {
                if self.focus == SettingsFocus::Items {
                    self.focus = SettingsFocus::Categories;
                    self.notice = None;
                    return OverlayKeyResult::Consumed;
                }
                return OverlayKeyResult::Close;
            }
            KeyCode::Char('[') | KeyCode::PageUp => {
                self.category = self.category.step(-1);
                self.selected = 0;
                self.notice = None;
                if self.category.items().is_empty() && !self.compact {
                    self.focus = SettingsFocus::Categories;
                }
                return OverlayKeyResult::Consumed;
            }
            KeyCode::Char(']') | KeyCode::PageDown => {
                self.category = self.category.step(1);
                self.selected = 0;
                self.notice = None;
                return OverlayKeyResult::Consumed;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    SettingsFocus::Categories => SettingsFocus::Items,
                    SettingsFocus::Items => SettingsFocus::Categories,
                };
                self.notice = None;
                return OverlayKeyResult::Consumed;
            }
            _ => {}
        }

        if self.focus == SettingsFocus::Categories {
            return match key.code {
                KeyCode::Down => {
                    self.category = self.category.step(1);
                    self.selected = 0;
                    self.notice = None;
                    OverlayKeyResult::Consumed
                }
                KeyCode::Up => {
                    self.category = self.category.step(-1);
                    self.selected = 0;
                    self.notice = None;
                    OverlayKeyResult::Consumed
                }
                KeyCode::Right | KeyCode::Enter => {
                    self.focus = SettingsFocus::Items;
                    OverlayKeyResult::Consumed
                }
                _ => OverlayKeyResult::Consumed,
            };
        }

        let items = self.category.items();
        let extra = if self.category == SettingsCategory::Permissions {
            extra_permission_items
        } else {
            0
        };
        let total_items = items.len().saturating_add(extra);
        if total_items == 0 {
            return OverlayKeyResult::Consumed;
        }
        let clamped_selected = self.selected.min(total_items - 1);
        self.selected = clamped_selected;

        if self.category == SettingsCategory::Permissions && clamped_selected >= items.len() {
            let managed_index = clamped_selected - items.len();
            return match key.code {
                KeyCode::Down => {
                    self.selected = (self.selected + 1).min(total_items - 1);
                    self.notice = None;
                    OverlayKeyResult::Consumed
                }
                KeyCode::Up => {
                    self.selected = self.selected.saturating_sub(1);
                    self.notice = None;
                    OverlayKeyResult::Consumed
                }
                KeyCode::Backspace | KeyCode::Delete => {
                    OverlayKeyResult::RevokePermissionEntry(managed_index)
                }
                KeyCode::Enter => OverlayKeyResult::ActivatePermissionEntry(managed_index),
                _ => OverlayKeyResult::Consumed,
            };
        }

        let selected_item = items[clamped_selected];

        match key.code {
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(total_items - 1);
                self.notice = None;
                OverlayKeyResult::Consumed
            }
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                self.notice = None;
                OverlayKeyResult::Consumed
            }
            KeyCode::Left => {
                if selected_item == SettingItem::ManageProviders {
                    OverlayKeyResult::Provider(ProviderOverlayAction::OpenProviderManager)
                } else if selected_item.is_action_only()
                    || matches!(selected_item, SettingItem::Shortcut(_))
                {
                    OverlayKeyResult::Consumed
                } else {
                    OverlayKeyResult::AdjustSetting(selected_item, SettingDirection::Previous)
                }
            }
            KeyCode::Right => {
                if selected_item == SettingItem::ManageProviders {
                    OverlayKeyResult::Provider(ProviderOverlayAction::OpenProviderManager)
                } else if selected_item.is_action_only()
                    || matches!(selected_item, SettingItem::Shortcut(_))
                {
                    OverlayKeyResult::Consumed
                } else {
                    OverlayKeyResult::AdjustSetting(selected_item, SettingDirection::Next)
                }
            }
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Char('r') => {
                if selected_item.is_action_only()
                    || selected_item == SettingItem::SubagentRoleSelector
                {
                    OverlayKeyResult::Consumed
                } else {
                    OverlayKeyResult::ResetSetting(selected_item)
                }
            }
            KeyCode::Enter => match selected_item {
                SettingItem::Shortcut(action) => {
                    self.capturing_shortcut = Some(action);
                    self.notice = None;
                    OverlayKeyResult::Consumed
                }
                item => Self::enter_result(item),
            },
            KeyCode::Char(' ') if selected_item.is_toggle() => {
                OverlayKeyResult::ToggleSetting(selected_item)
            }
            _ => OverlayKeyResult::Consumed,
        }
    }
}
