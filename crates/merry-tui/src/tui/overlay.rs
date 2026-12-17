use super::{
    command::all_commands,
    fuzzy::fuzzy_match,
    input::{TextInput, TextInputViewport},
    provider_overlay::{ModelPickerOverlay, ProviderManagerOverlay, ProviderOverlayAction},
    reasoning_picker::{ReasoningPickerAction, ReasoningPickerOverlay},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub(crate) use super::command::PaletteCommand;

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
    ProviderManager(Box<ProviderManagerOverlay>),
    ModelPicker(ModelPickerOverlay),
    ReasoningPicker(ReasoningPickerOverlay),
    PlanView(super::plan_view::PlanViewOverlay),
    HandoffPreview(super::handoff_view::HandoffPreviewOverlay),
    PermissionReview(PermissionReviewOverlay),
    Dialog(MessageDialogOverlay),
    CommandDetails(super::command_details::CommandDetails),
    SubagentInspect(super::subagent_view::SubagentTakeoverOverlay),
    BackgroundTaskInspect(super::task_dock::BackgroundTaskOverlay),
}

impl Overlay {
    pub(crate) fn child_timeline_state(&self) -> Option<&super::state::TuiState> {
        match self {
            Self::PlanView(view) => Some(view.child_state()),
            Self::HandoffPreview(view) => Some(view.child_state()),
            Self::SubagentInspect(takeover) => Some(takeover.child_state()),
            _ => None,
        }
    }

    pub(crate) fn child_timeline_state_mut(&mut self) -> Option<&mut super::state::TuiState> {
        match self {
            Self::PlanView(view) => Some(view.child_state_mut()),
            Self::HandoffPreview(view) => Some(view.child_state_mut()),
            Self::SubagentInspect(takeover) => Some(takeover.child_state_mut()),
            _ => None,
        }
    }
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
    max_scroll: super::modal_frame::ScrollLimit,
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
            max_scroll: super::modal_frame::ScrollLimit::new(usize::from(u16::MAX)),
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
        let vp = self.note_input.viewport_single_line(max_width.max(1));
        (vp.text, vp.cursor_column)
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

    pub(crate) fn set_max_scroll(&self, max_scroll: u16) {
        self.max_scroll.set(usize::from(max_scroll));
    }

    pub(crate) fn scroll_up(&mut self, lines: u16) {
        let cap = u16::try_from(self.max_scroll.get()).unwrap_or(u16::MAX);
        self.scroll = self.scroll.min(cap).saturating_sub(lines);
    }

    pub(crate) fn scroll_down(&mut self, lines: u16) {
        let cap = u16::try_from(self.max_scroll.get()).unwrap_or(u16::MAX);
        self.scroll = self.scroll.saturating_add(lines).min(cap);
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PaletteAction {
    Command(PaletteCommand),
    SwitchProvider(String),
    SetReasoning(Option<String>),
    OpenSetting(SettingItem),
    InsertSkill(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaletteEntry {
    pub(crate) group: String,
    pub(crate) label: String,
    pub(crate) detail: String,
    pub(crate) search_text: String,
    pub(crate) action: PaletteAction,
    pub(crate) is_active: bool,
    pub(crate) show_when_empty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VisiblePaletteEntry<'a> {
    pub(crate) entry: &'a PaletteEntry,
    pub(crate) label_positions: Vec<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CommandPalette {
    query: TextInput,
    selected: usize,
    scroll_offset: usize,
    entries: Vec<PaletteEntry>,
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
    SwitchProvider(String),
    SetReasoning(Option<String>),
    OpenSetting(SettingItem),
    AdjustSetting(SettingItem, SettingDirection),
    /// Enter/Space on an on/off setting: flip it and persist.
    ToggleSetting(SettingItem),
    ResetSetting(SettingItem),
    BeginSettingEdit(SettingItem),
    CommitSettingEdit {
        item: SettingItem,
        value: String,
    },
    PickSettingModel(SettingItem),
    PickSettingReasoning(SettingItem),
    OpenSettingChoices(SettingItem),
    /// Selection moved inside a choice list: apply the option live without persisting it.
    PreviewSettingChoice {
        item: SettingItem,
        index: usize,
    },
    /// Enter inside a choice list: keep the selected option and persist it.
    CommitSettingChoice,
    /// Esc inside a choice list: restore the value from before the list opened.
    CancelSettingChoice,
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
    ConfirmHandoff(super::handoff_launch::HandoffLaunchSpec),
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
    pub(crate) fn new(entries: Vec<PaletteEntry>) -> Self {
        Self {
            query: TextInput::default(),
            selected: 0,
            scroll_offset: 0,
            entries,
        }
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

    pub(crate) fn scroll_offset(
        &self,
        selected_row: usize,
        total_rows: usize,
        viewport_height: usize,
    ) -> usize {
        let height = viewport_height.max(1);
        let mut offset = self.scroll_offset;
        if selected_row < offset {
            offset = selected_row;
        } else if selected_row >= offset.saturating_add(height) {
            offset = selected_row.saturating_add(1).saturating_sub(height);
        }
        let max_offset = total_rows.saturating_sub(height);
        offset.min(max_offset)
    }

    pub(crate) fn total_entries(&self) -> usize {
        if self.query.text().trim().is_empty() {
            self.entries.iter().filter(|e| e.show_when_empty).count()
        } else {
            self.entries.len()
        }
    }

    pub(crate) fn clear_query(&mut self) {
        if !self.query.text().is_empty() {
            self.query.clear();
            self.selected = 0;
            self.scroll_offset = 0;
        }
    }

    pub(crate) fn select(&mut self, index: usize) {
        let count = self.visible_entries().len();
        if count > 0 {
            self.selected = index.min(count - 1);
            self.scroll_offset = self.scroll_offset(self.selected, count, 14);
        }
    }

    pub(crate) fn visible_entries(&self) -> Vec<VisiblePaletteEntry<'_>> {
        let raw_query = self.query.text().trim();
        if raw_query.is_empty() {
            return self
                .entries
                .iter()
                .filter(|entry| entry.show_when_empty)
                .map(|entry| VisiblePaletteEntry {
                    entry,
                    label_positions: Vec::new(),
                })
                .collect();
        }
        let query = raw_query.strip_prefix('/').unwrap_or(raw_query);
        let slash_prefixed = raw_query.starts_with('/');

        let mut scored: Vec<(i32, usize, VisiblePaletteEntry<'_>)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(order, entry)| {
                if slash_prefixed && !matches!(entry.action, PaletteAction::Command(_)) {
                    return None;
                }
                let label_hit = fuzzy_match(&entry.label, query);
                let search_hit = fuzzy_match(&entry.search_text, query);
                let group_hit = fuzzy_match(&entry.group, query);
                let detail_hit = fuzzy_match(&entry.detail, query);

                let (base_score, label_positions) = match label_hit {
                    Some(m) => {
                        let best = m
                            .score
                            .saturating_add(24)
                            .max(search_hit.as_ref().map_or(i32::MIN, |s| s.score + 8));
                        (best, m.positions)
                    }
                    None => {
                        let fallback = [
                            search_hit.map(|m| m.score + 4),
                            detail_hit.map(|m| m.score - 8),
                            group_hit.map(|m| m.score - 18),
                        ]
                        .into_iter()
                        .flatten()
                        .max()?;
                        (fallback, Vec::new())
                    }
                };
                // Prioritize top-level commands slightly over nested settings with similar names
                // (e.g. "settings" selects Settings command first, while "theme" hits UI theme).
                let kind_boost = match entry.action {
                    PaletteAction::Command(_) => 20,
                    PaletteAction::SwitchProvider(_) => 14,
                    PaletteAction::SetReasoning(_) => 10,
                    PaletteAction::InsertSkill(_) => 8,
                    PaletteAction::OpenSetting(_) => 0,
                };
                Some((
                    base_score + kind_boost,
                    order,
                    VisiblePaletteEntry {
                        entry,
                        label_positions,
                    },
                ))
            })
            .collect();

        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, _, item)| item).collect()
    }

    pub(crate) fn default_commands_for_plan(plan: PlanPaletteContext) -> Vec<PaletteEntry> {
        all_commands()
            .iter()
            .filter(|command| command.show_in_palette())
            .filter(|command| plan_command_is_available(command.command, plan))
            .map(|spec| {
                let slash = spec
                    .slash_name()
                    .map(|name| format!("/{name}"))
                    .unwrap_or_default();
                let mut search = format!("{} {}", spec.category, spec.label);
                for alias in spec.all_slash_names() {
                    search.push(' ');
                    search.push_str(alias);
                }
                if let Some(desc) = spec.slash_description() {
                    search.push(' ');
                    search.push_str(desc);
                }
                PaletteEntry {
                    group: spec.category.to_owned(),
                    label: spec.label.to_owned(),
                    detail: slash,
                    search_text: search,
                    action: PaletteAction::Command(spec.command),
                    is_active: false,
                    show_when_empty: true,
                }
            })
            .collect()
    }

    fn insert_paste(&mut self, text: &str) {
        let single_line = crate::text::single_line_paste_collapsed(text);
        self.query.insert_str(&single_line);
        self.selected = 0;
        self.scroll_offset = 0;
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.visible_entries().len();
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
        self.scroll_offset = self.scroll_offset(self.selected, count, 14);
    }

    fn handle_key(&mut self, key: KeyEvent) -> OverlayKeyResult {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                if !self.query.text().is_empty() {
                    self.clear_query();
                    OverlayKeyResult::Consumed
                } else {
                    OverlayKeyResult::Close
                }
            }
            KeyCode::Enter => self.visible_entries().get(self.selected).map_or(
                OverlayKeyResult::Consumed,
                |visible| match &visible.entry.action {
                    PaletteAction::Command(cmd) => OverlayKeyResult::Run(*cmd),
                    PaletteAction::SwitchProvider(alias) => {
                        OverlayKeyResult::SwitchProvider(alias.clone())
                    }
                    PaletteAction::SetReasoning(effort) => {
                        OverlayKeyResult::SetReasoning(effort.clone())
                    }
                    PaletteAction::OpenSetting(item) => OverlayKeyResult::OpenSetting(*item),
                    PaletteAction::InsertSkill(name) => OverlayKeyResult::InsertSkill(name.clone()),
                },
            ),
            KeyCode::Down => {
                self.move_selection(1);
                OverlayKeyResult::Consumed
            }
            KeyCode::Up => {
                self.move_selection(-1);
                OverlayKeyResult::Consumed
            }
            KeyCode::Char('n') if ctrl => {
                self.move_selection(1);
                OverlayKeyResult::Consumed
            }
            KeyCode::Char('p') if ctrl => {
                self.move_selection(-1);
                OverlayKeyResult::Consumed
            }
            KeyCode::PageDown => {
                self.move_selection(8);
                OverlayKeyResult::Consumed
            }
            KeyCode::PageUp => {
                self.move_selection(-8);
                OverlayKeyResult::Consumed
            }
            _ => {
                self.query.handle_key(key);
                self.selected = 0;
                self.scroll_offset = 0;
                OverlayKeyResult::Consumed
            }
        }
    }
}

impl Overlay {
    pub(crate) fn command_palette(entries: Vec<PaletteEntry>) -> Self {
        Self::CommandPalette(CommandPalette::new(entries))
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
            Self::ModelPicker(picker) => match picker.handle_key(key) {
                ProviderOverlayAction::Back
                    if matches!(
                        picker.target(),
                        super::provider_overlay::ModelPickerTarget::QuickSwitch
                    ) =>
                {
                    OverlayKeyResult::Close
                }
                ProviderOverlayAction::Back => OverlayKeyResult::Back,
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
            Self::HandoffPreview(preview) => match preview.handle_key(key) {
                super::handoff_view::HandoffPreviewAction::Consumed => OverlayKeyResult::Consumed,
                super::handoff_view::HandoffPreviewAction::Cancel => OverlayKeyResult::Close,
                super::handoff_view::HandoffPreviewAction::Confirm(spec) => {
                    OverlayKeyResult::ConfirmHandoff(spec)
                }
            },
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
            Self::ProviderManager(manager) => manager.insert_paste(text),
            Self::ModelPicker(picker) => picker.insert_paste(text),
            Self::SubagentInspect(takeover) => takeover.insert_paste(text),
            Self::PlanView(plan_view) => plan_view.insert_paste(text),
            Self::PermissionReview(review) => review.insert_paste(text),
            Self::CommandDetails(_)
            | Self::BackgroundTaskInspect(_)
            | Self::Dialog(_)
            | Self::HandoffPreview(_) => {}
            Self::ReasoningPicker(picker) => picker.insert_paste(text),
        }
    }
}

fn plan_command_is_available(command: PaletteCommand, context: PlanPaletteContext) -> bool {
    match command {
        PaletteCommand::ViewPlans => context.has_plans,
        _ => true,
    }
}
