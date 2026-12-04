use super::{
    command::all_commands,
    input::{TextInput, TextInputViewport},
    provider_overlay::{
        ModelPickerOverlay, ProviderFormOverlay, ProviderManagerOverlay, ProviderOverlayAction,
    },
    reasoning_picker::{ReasoningPickerAction, ReasoningPickerOverlay},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub(crate) use super::command::{CommandSpec, PaletteCommand};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PlanPaletteContext {
    has_plans: bool,
}

impl PlanPaletteContext {
    pub(crate) fn from_plan_state(plan: &super::plan_view::PlanUiState) -> Self {
        Self {
            has_plans: plan.has_plans(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Overlay {
    CommandPalette(CommandPalette),
    Settings(SettingsOverlay),
    Skills(super::skills_overlay::SkillsOverlay),
    SessionPicker(super::session_picker::SessionPickerOverlay),
    ProviderManager(ProviderManagerOverlay),
    ProviderForm(ProviderFormOverlay),
    ModelPicker(ModelPickerOverlay),
    ReasoningPicker(ReasoningPickerOverlay),
    PlanView(super::plan_view::PlanViewOverlay),
    PermissionReview(PermissionReviewOverlay),
    Dialog(MessageDialogOverlay),
    CommandDetails(super::command_details::CommandDetails),
    SubagentInspect(super::subagent_view::SubagentTakeoverOverlay),
    BackgroundTaskInspect(super::task_dock::BackgroundTaskOverlay),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageDialogKind {
    Info,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MessageDialogOverlay {
    title: String,
    message: String,
    kind: MessageDialogKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionReviewOverlay {
    view: crate::permission_prompt::PermissionReviewView,
    selected_option: usize,
    note_input: TextInput,
    note_focused: bool,
    command_expanded: bool,
    scroll: u16,
}

impl PermissionReviewOverlay {
    #[cfg(test)]
    pub(crate) fn new(approval_id: String, body: String) -> Self {
        Self::from_view(
            crate::permission_prompt::PermissionReviewView::from_plain_text(approval_id, body),
        )
    }

    pub(crate) fn from_view(view: crate::permission_prompt::PermissionReviewView) -> Self {
        let selected_option = view.default_option_index();
        Self {
            view,
            selected_option,
            note_input: TextInput::default(),
            note_focused: false,
            command_expanded: false,
            scroll: 0,
        }
    }

    pub(crate) fn approval_id(&self) -> &str {
        &self.view.approval_id
    }

    pub(crate) fn view(&self) -> &crate::permission_prompt::PermissionReviewView {
        &self.view
    }

    pub(crate) const fn selected_option(&self) -> usize {
        self.selected_option
    }

    pub(crate) fn selected_action(&self) -> crate::permission_prompt::PermissionOptionAction {
        self.view.options.get(self.selected_option).map_or(
            crate::permission_prompt::PermissionOptionAction::Deny,
            |o| o.action,
        )
    }

    pub(crate) fn select_option(&mut self, index: usize) {
        if index < self.view.options.len() {
            self.selected_option = index;
        }
    }

    pub(crate) const fn is_note_focused(&self) -> bool {
        self.note_focused
    }

    pub(crate) fn set_note_focused(&mut self, focused: bool) {
        self.note_focused = focused;
    }

    pub(crate) fn note_text(&self) -> &str {
        self.note_input.text()
    }

    pub(crate) fn note_viewport(&self, max_width: usize) -> (String, usize) {
        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

        let text = self.note_input.text();
        let max_width = max_width.max(1);
        let cursor = self.note_input.cursor_byte_index().min(text.len());
        let cursor_col = UnicodeWidthStr::width(&text[..cursor]);
        let total_width = UnicodeWidthStr::width(text);
        if total_width <= max_width {
            return (text.to_owned(), cursor_col);
        }

        let scroll_col = cursor_col.saturating_sub(max_width.saturating_sub(1));
        let mut col = 0usize;
        let mut visible = String::new();
        let mut visible_width = 0usize;
        let mut actual_start_col = None;
        for ch in text.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if col < scroll_col {
                col += ch_width;
                continue;
            }
            if actual_start_col.is_none() {
                actual_start_col = Some(col);
            }
            if visible_width + ch_width > max_width {
                break;
            }
            visible.push(ch);
            visible_width += ch_width;
            col += ch_width;
        }
        let start_col = actual_start_col.unwrap_or(cursor_col);
        let cursor_offset = cursor_col
            .saturating_sub(start_col)
            .min(max_width.saturating_sub(1));
        (visible, cursor_offset)
    }

    pub(crate) fn trimmed_note(&self) -> Option<String> {
        crate::permission_prompt::sanitize_tui_user_note(self.note_input.text())
    }

    pub(crate) const fn is_command_expanded(&self) -> bool {
        self.command_expanded
    }

    pub(crate) fn toggle_command_expanded(&mut self) {
        self.command_expanded = !self.command_expanded;
    }

    pub(crate) const fn scroll(&self) -> u16 {
        self.scroll
    }

    pub(crate) fn scroll_up(&mut self, lines: u16) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    pub(crate) fn scroll_down(&mut self, lines: u16) {
        self.scroll = self.scroll.saturating_add(lines);
    }

    pub(crate) fn set_queue_total(&mut self, total: usize) {
        self.view.queue_total = total.max(1);
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        if !self.note_focused {
            return;
        }
        let single_line = crate::text::single_line_paste_collapsed(text);
        self.note_input.insert_str(&single_line);
    }

    fn resolve_selected(&self) -> OverlayKeyResult {
        OverlayKeyResult::ResolvePermission {
            approval_id: self.approval_id().to_owned(),
            action: self.selected_action(),
            note: self.trimmed_note(),
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayKeyResult {
        if self.note_focused {
            return match key.code {
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Esc => {
                    self.note_focused = false;
                    OverlayKeyResult::Consumed
                }
                KeyCode::Enter => self.resolve_selected(),
                KeyCode::Up | KeyCode::Down => OverlayKeyResult::Consumed,
                _ => {
                    self.note_input.handle_key(key);
                    OverlayKeyResult::Consumed
                }
            };
        }

        let option_count = self.view.options.len();
        let plain_key = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        match key.code {
            KeyCode::Up if plain_key => {
                self.selected_option = self.selected_option.saturating_sub(1);
                OverlayKeyResult::Consumed
            }
            KeyCode::Char('k') if plain_key => {
                self.selected_option = self.selected_option.saturating_sub(1);
                OverlayKeyResult::Consumed
            }
            KeyCode::Down if plain_key => {
                if option_count > 0 {
                    self.selected_option = (self.selected_option + 1).min(option_count - 1);
                }
                OverlayKeyResult::Consumed
            }
            KeyCode::Char('j') if plain_key => {
                if option_count > 0 {
                    self.selected_option = (self.selected_option + 1).min(option_count - 1);
                }
                OverlayKeyResult::Consumed
            }
            KeyCode::Char(digit @ '1'..='4') if plain_key => {
                let index = (digit as u8 - b'1') as usize;
                if index < option_count {
                    self.selected_option = index;
                }
                OverlayKeyResult::Consumed
            }
            KeyCode::Tab | KeyCode::BackTab if plain_key => {
                self.note_focused = true;
                OverlayKeyResult::Consumed
            }
            KeyCode::Char('v' | 'V') if plain_key => {
                self.toggle_command_expanded();
                OverlayKeyResult::Consumed
            }
            KeyCode::Enter if plain_key => self.resolve_selected(),
            KeyCode::Esc if plain_key => OverlayKeyResult::ResolvePermission {
                approval_id: self.approval_id().to_owned(),
                action: crate::permission_prompt::PermissionOptionAction::Deny,
                note: self.trimmed_note(),
            },
            KeyCode::PageUp if plain_key => {
                self.scroll_up(5);
                OverlayKeyResult::Consumed
            }
            KeyCode::PageDown if plain_key => {
                self.scroll_down(5);
                OverlayKeyResult::Consumed
            }
            _ => OverlayKeyResult::Consumed,
        }
    }
}

impl MessageDialogOverlay {
    pub(crate) fn new(kind: MessageDialogKind, title: &str, message: String) -> Self {
        Self {
            title: title.to_owned(),
            message,
            kind,
        }
    }

    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn kind(&self) -> MessageDialogKind {
        self.kind
    }
}

pub(crate) use super::settings_overlay::{SettingDirection, SettingItem, SettingsOverlay};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CommandPalette {
    query: TextInput,
    selected: usize,
    plan: PlanPaletteContext,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OverlayKeyResult {
    Consumed,
    PreviousCommand,
    NextCommand,
    CopyText(String),
    Close,
    Back,
    Run(PaletteCommand),
    AdjustSetting(SettingItem, SettingDirection),
    ResetSetting(SettingItem),
    BeginSettingEdit(SettingItem),
    CommitSettingEdit {
        item: SettingItem,
        value: String,
    },
    PickSettingModel(SettingItem),
    PickSettingReasoning(SettingItem),
    OpenSettingChoices(SettingItem),
    SelectSettingChoice {
        item: SettingItem,
        index: usize,
    },
    CaptureShortcut {
        action: super::keymap::KeyAction,
        key: KeyEvent,
    },
    RevokePermissionEntry(usize),
    ActivatePermissionEntry(usize),
    ResolvePermission {
        approval_id: String,
        action: crate::permission_prompt::PermissionOptionAction,
        note: Option<String>,
    },
    InsertSkill(String),
    SessionPicker(super::session_picker::SessionPickerCommand),
    Provider(ProviderOverlayAction),
    SubagentPrevious,
    SubagentNext,
    SubagentRefresh,
    SubagentStop(String),
    SubagentSendMessage {
        agent_id: String,
        message: String,
    },
    RefreshBackgroundTask(String),
    StopBackgroundTask(String),
}

impl CommandPalette {
    pub(crate) fn query(&self) -> &str {
        self.query.text()
    }

    pub(crate) fn query_viewport(&self, width: usize) -> TextInputViewport {
        self.query.viewport(width)
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn select(&mut self, index: usize) {
        let count = self.visible_commands().len();
        if count > 0 {
            self.selected = index.min(count - 1);
        }
    }

    pub(crate) fn visible_commands(&self) -> Vec<&'static CommandSpec> {
        let query = self.query.text().trim().to_ascii_lowercase();
        let slash_query = query.strip_prefix('/').unwrap_or(&query);
        all_commands()
            .iter()
            .filter(|command| command.show_in_palette())
            .filter(|command| plan_command_is_available(command.command, self.plan))
            .filter(|command| {
                query.is_empty()
                    || fuzzy_matches(command.label, &query)
                    || fuzzy_matches(command.category, &query)
                    || command
                        .all_slash_names()
                        .any(|name| fuzzy_matches(name, slash_query))
            })
            .collect()
    }

    fn insert_paste(&mut self, text: &str) {
        let single_line = crate::text::single_line_paste_collapsed(text);
        self.query.insert_str(&single_line);
        self.selected = 0;
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayKeyResult {
        match key.code {
            KeyCode::Esc => OverlayKeyResult::Close,
            KeyCode::Enter => self
                .visible_commands()
                .get(self.selected)
                .map_or(OverlayKeyResult::Consumed, |command| {
                    OverlayKeyResult::Run(command.command)
                }),
            KeyCode::Down => {
                let count = self.visible_commands().len();
                if count > 0 {
                    self.selected = (self.selected + 1).min(count - 1);
                }
                OverlayKeyResult::Consumed
            }
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                OverlayKeyResult::Consumed
            }
            _ => {
                self.query.handle_key(key);
                let count = self.visible_commands().len();
                self.selected = self.selected.min(count.saturating_sub(1));
                OverlayKeyResult::Consumed
            }
        }
    }
}

impl Overlay {
    pub(crate) fn command_palette_for_plan(plan: PlanPaletteContext) -> Self {
        Self::CommandPalette(CommandPalette {
            plan,
            ..CommandPalette::default()
        })
    }

    pub(crate) fn settings_for_viewport(compact: bool) -> Self {
        Self::Settings(SettingsOverlay::for_viewport(compact))
    }

    #[cfg(test)]
    pub(crate) fn permission_review(approval_id: String, body: String) -> Self {
        Self::PermissionReview(PermissionReviewOverlay::new(approval_id, body))
    }

    pub(crate) fn permission_review_view(
        view: crate::permission_prompt::PermissionReviewView,
    ) -> Self {
        Self::PermissionReview(PermissionReviewOverlay::from_view(view))
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> OverlayKeyResult {
        self.handle_key_with_permission_count(key, 0)
    }

    pub(crate) fn handle_key_with_permission_count(
        &mut self,
        key: KeyEvent,
        extra_permission_items: usize,
    ) -> OverlayKeyResult {
        if key.code == KeyCode::Char('x')
            && key.modifiers.contains(KeyModifiers::ALT)
            && !matches!(self, Self::PermissionReview(_))
            && !matches!(self, Self::Settings(settings) if settings.is_capturing_shortcut())
        {
            return OverlayKeyResult::Close;
        }

        match self {
            Self::CommandPalette(palette) => palette.handle_key(key),
            Self::CommandDetails(details) => details.handle_key(key),
            Self::Settings(settings) => settings.handle_key_with_extra(key, extra_permission_items),
            Self::Skills(picker) => match picker.handle_key(key) {
                super::skills_overlay::SkillsOverlayAction::Consumed => OverlayKeyResult::Consumed,
                super::skills_overlay::SkillsOverlayAction::Close => OverlayKeyResult::Close,
                super::skills_overlay::SkillsOverlayAction::Select(name) => {
                    OverlayKeyResult::InsertSkill(name)
                }
            },
            Self::SessionPicker(picker) => OverlayKeyResult::SessionPicker(picker.handle_key(key)),
            Self::ProviderManager(manager) => match manager.handle_key(key) {
                ProviderOverlayAction::Back => OverlayKeyResult::Back,
                action => OverlayKeyResult::Provider(action),
            },
            Self::ProviderForm(form) => match form.handle_key(key) {
                ProviderOverlayAction::Back => {
                    OverlayKeyResult::Provider(ProviderOverlayAction::OpenProviderManager)
                }
                action => OverlayKeyResult::Provider(action),
            },
            Self::ModelPicker(picker) => match picker.handle_key(key) {
                ProviderOverlayAction::Back
                    if matches!(
                        picker.target(),
                        super::provider_overlay::ModelPickerTarget::ProviderForm
                    ) =>
                {
                    OverlayKeyResult::Provider(ProviderOverlayAction::BackToProviderForm)
                }
                ProviderOverlayAction::Back
                    if matches!(
                        picker.target(),
                        super::provider_overlay::ModelPickerTarget::QuickSwitch
                    ) =>
                {
                    OverlayKeyResult::Close
                }
                ProviderOverlayAction::Back
                    if matches!(
                        picker.target(),
                        super::provider_overlay::ModelPickerTarget::SettingsActiveModel
                            | super::provider_overlay::ModelPickerTarget::RoleBinding(_)
                    ) =>
                {
                    OverlayKeyResult::Back
                }
                ProviderOverlayAction::Back => {
                    OverlayKeyResult::Provider(ProviderOverlayAction::OpenProviderManager)
                }
                action => OverlayKeyResult::Provider(action),
            },
            Self::ReasoningPicker(picker) => match picker.handle_key(key) {
                ReasoningPickerAction::Back => OverlayKeyResult::Back,
                ReasoningPickerAction::Consumed => OverlayKeyResult::Consumed,
                ReasoningPickerAction::SelectReasoning {
                    alias,
                    model,
                    reasoning_effort,
                    target,
                } => OverlayKeyResult::Provider(ProviderOverlayAction::SelectReasoning {
                    alias,
                    model,
                    reasoning_effort,
                    target,
                }),
            },
            Self::PlanView(_) => OverlayKeyResult::Consumed,
            Self::PermissionReview(review) => review.handle_key(key),
            Self::Dialog(_) => match key.code {
                KeyCode::Esc | KeyCode::Enter => OverlayKeyResult::Back,
                _ => OverlayKeyResult::Consumed,
            },
            Self::SubagentInspect(takeover) => match takeover.handle_key(key) {
                super::subagent_view::SubagentTakeoverAction::Consumed => {
                    OverlayKeyResult::Consumed
                }
                super::subagent_view::SubagentTakeoverAction::Back => OverlayKeyResult::Close,
                super::subagent_view::SubagentTakeoverAction::Previous => {
                    OverlayKeyResult::SubagentPrevious
                }
                super::subagent_view::SubagentTakeoverAction::Next => {
                    OverlayKeyResult::SubagentNext
                }
                super::subagent_view::SubagentTakeoverAction::Refresh => {
                    OverlayKeyResult::SubagentRefresh
                }
                super::subagent_view::SubagentTakeoverAction::CopyText(text) => {
                    OverlayKeyResult::CopyText(text)
                }
                super::subagent_view::SubagentTakeoverAction::Stop(agent_id) => {
                    OverlayKeyResult::SubagentStop(agent_id)
                }
                super::subagent_view::SubagentTakeoverAction::SendMessage { agent_id, message } => {
                    OverlayKeyResult::SubagentSendMessage { agent_id, message }
                }
            },
            Self::BackgroundTaskInspect(inspector) => match inspector.handle_key(key) {
                super::task_dock::BackgroundTaskOverlayAction::Consumed => {
                    OverlayKeyResult::Consumed
                }
                super::task_dock::BackgroundTaskOverlayAction::Close => OverlayKeyResult::Close,
                super::task_dock::BackgroundTaskOverlayAction::Refresh(id) => {
                    OverlayKeyResult::RefreshBackgroundTask(id)
                }
                super::task_dock::BackgroundTaskOverlayAction::Stop(id) => {
                    OverlayKeyResult::StopBackgroundTask(id)
                }
            },
        }
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        match self {
            Self::CommandPalette(palette) => palette.insert_paste(text),
            Self::Settings(settings) => settings.insert_paste(text),
            Self::Skills(picker) => picker.insert_paste(text),
            Self::SessionPicker(picker) => {
                // `controller/input.rs::handle_paste_event` intercepts `SessionPicker`
                // directly so pasted search text dispatches FTS queries; this arm
                // remains a fallback for non-controller callers.
                let _ = picker.handle_paste(text);
            }
            Self::ProviderForm(form) => form.insert_paste(text),
            Self::ProviderManager(manager) => manager.insert_paste(text),
            Self::SubagentInspect(takeover) => takeover.insert_paste(text),
            Self::PlanView(plan_view) => plan_view.insert_paste(text),
            Self::PermissionReview(review) => review.insert_paste(text),
            Self::CommandDetails(_)
            | Self::BackgroundTaskInspect(_)
            | Self::ModelPicker(_)
            | Self::Dialog(_) => {}
            Self::ReasoningPicker(picker) => picker.insert_paste(text),
        }
    }
}

fn fuzzy_matches(candidate: &str, query: &str) -> bool {
    let candidate = candidate.to_ascii_lowercase();
    if candidate.contains(query) {
        return true;
    }

    let mut query_chars = query.chars();
    let mut next = query_chars.next();
    for character in candidate.chars() {
        if Some(character) == next {
            next = query_chars.next();
            if next.is_none() {
                return true;
            }
        }
    }
    next.is_none()
}

fn plan_command_is_available(command: PaletteCommand, context: PlanPaletteContext) -> bool {
    match command {
        PaletteCommand::ViewPlans => context.has_plans,
        _ => true,
    }
}
