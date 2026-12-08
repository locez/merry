#[cfg(feature = "chatgpt-siwc")]
use super::chatgpt::{ChatGptLoginKeyAction, ChatGptLoginView};
use super::{
    ChatGptAccountSummary, ChatGptDetailField, ProviderFormField, ProviderFormOverlay,
    ProviderFormSeed, ProviderOverlayAction,
};
use crate::{
    config::{ConfiguredProviderKind, derive_provider_alias},
    tui::preferences::REASONING_EFFORT_PRESETS,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::providers::{OpenAiProtocol, ReasoningEffort, ServiceTier};
use std::collections::BTreeSet;

/// Which pane currently owns keyboard input in the two-column Provider Workbench.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ProviderWorkbenchFocus {
    #[default]
    List,
    Detail,
}

/// Active cursor target in the left column of the Providers workbench.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderListSelection {
    Provider(usize),
    AddProvider,
    #[cfg(feature = "chatgpt-siwc")]
    SignInChatGpt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderListItem {
    alias: String,
    display_name: String,
    kind: ConfiguredProviderKind,
    protocol: Option<OpenAiProtocol>,
    /// Currently active model for this provider (preference or default).
    model: Option<String>,
    /// Provider profile's configured default model (used to seed the edit form
    /// so saving `providers.toml` never snaps back to a stale preference).
    default_model: Option<String>,
    base_url: Option<String>,
    reasoning_effort: Option<String>,
    service_tier: Option<ServiceTier>,
    /// True when stored in `providers.toml` (editable/deletable in TUI); false
    /// when defined via `config.toml` or environment variables.
    managed: bool,
    /// Redacted ChatGPT SIWC account metadata when `kind == ChatGptPlan`.
    chatgpt_account: Option<ChatGptAccountSummary>,
}

impl ProviderListItem {
    pub(crate) fn new(
        alias: &str,
        display_name: &str,
        kind: ConfiguredProviderKind,
        protocol: Option<OpenAiProtocol>,
        model: Option<&str>,
    ) -> Self {
        Self {
            alias: alias.to_owned(),
            display_name: display_name.to_owned(),
            kind,
            protocol,
            model: model.map(str::to_owned),
            default_model: model.map(str::to_owned),
            base_url: None,
            reasoning_effort: None,
            service_tier: None,
            managed: true,
            chatgpt_account: None,
        }
    }

    pub(crate) fn with_details(
        mut self,
        base_url: Option<String>,
        reasoning_effort: Option<String>,
    ) -> Self {
        self.base_url = base_url;
        self.reasoning_effort = reasoning_effort;
        self
    }

    pub(crate) fn with_service_tier(mut self, service_tier: Option<ServiceTier>) -> Self {
        self.service_tier = service_tier;
        self
    }

    pub(crate) fn with_default_model(mut self, default_model: Option<String>) -> Self {
        if default_model.is_some() {
            self.default_model = default_model;
        }
        self
    }

    pub(crate) fn with_managed(mut self, managed: bool) -> Self {
        self.managed = managed;
        self
    }

    #[cfg(any(test, not(feature = "chatgpt-siwc")))]
    pub(crate) fn with_chatgpt_account(mut self, account: Option<ChatGptAccountSummary>) -> Self {
        self.chatgpt_account = account;
        self
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn set_chatgpt_account(&mut self, account: Option<ChatGptAccountSummary>) {
        self.chatgpt_account = account;
    }

    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    pub(crate) fn display_name(&self) -> &str {
        &self.display_name
    }

    pub(crate) fn kind(&self) -> ConfiguredProviderKind {
        self.kind
    }

    pub(crate) fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    pub(crate) fn default_model(&self) -> Option<&str> {
        self.default_model.as_deref()
    }

    pub(crate) fn reasoning_effort(&self) -> Option<&str> {
        self.reasoning_effort.as_deref()
    }

    pub(crate) fn protocol(&self) -> Option<OpenAiProtocol> {
        self.protocol
    }

    pub(crate) fn is_managed(&self) -> bool {
        self.managed
    }

    pub(crate) fn chatgpt_account(&self) -> Option<&ChatGptAccountSummary> {
        self.chatgpt_account.as_ref()
    }

    /// Returns whether pressing `Enter` on the ChatGPT Actions row should launch
    /// sign-in/re-authentication (true) versus activating the provider (false).
    pub(crate) fn chatgpt_actions_enter_triggers_sign_in(&self) -> bool {
        #[cfg(feature = "chatgpt-siwc")]
        {
            self.chatgpt_account()
                .is_some_and(|account| account.auth_badge.needs_sign_in())
        }
        #[cfg(not(feature = "chatgpt-siwc"))]
        {
            false
        }
    }

    fn to_form_seed(&self) -> ProviderFormSeed {
        let kind = self.kind;
        let default_url = match kind {
            ConfiguredProviderKind::OpenAiCompatible | ConfiguredProviderKind::ChatGptPlan => {
                "https://api.openai.com/v1"
            }
            ConfiguredProviderKind::Anthropic => "https://api.anthropic.com",
        };
        let reasoning_effort = self
            .reasoning_effort
            .as_deref()
            .and_then(|value| ReasoningEffort::new(value).ok());
        ProviderFormSeed {
            original_alias: self.alias.clone(),
            display_name: self.display_name.clone(),
            alias: self.alias.clone(),
            kind,
            protocol: self.protocol,
            base_url: self
                .base_url
                .clone()
                .unwrap_or_else(|| default_url.to_owned()),
            model: self
                .default_model
                .clone()
                .or_else(|| self.model.clone())
                .unwrap_or_default(),
            reasoning_effort,
            service_tier: self.service_tier,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderManagerOverlay {
    items: Vec<ProviderListItem>,
    selected: usize,
    scroll_offset: usize,
    current_alias: Option<String>,
    notice: Option<String>,
    pending_delete_alias: Option<String>,
    focus: ProviderWorkbenchFocus,
    adding_new: bool,
    detail_form: Option<ProviderFormOverlay>,
    chatgpt_detail_field: ChatGptDetailField,
    #[cfg(feature = "chatgpt-siwc")]
    chatgpt_login: Option<ChatGptLoginView>,
}

impl ProviderManagerOverlay {
    pub(crate) fn new(items: Vec<ProviderListItem>, current_alias: Option<&str>) -> Self {
        let selected = current_alias
            .and_then(|alias| items.iter().position(|item| item.alias() == alias))
            .unwrap_or(0);
        let mut manager = Self {
            items,
            selected,
            scroll_offset: 0,
            current_alias: current_alias.map(str::to_owned),
            notice: None,
            pending_delete_alias: None,
            focus: ProviderWorkbenchFocus::List,
            adding_new: false,
            detail_form: None,
            chatgpt_detail_field: ChatGptDetailField::Model,
            #[cfg(feature = "chatgpt-siwc")]
            chatgpt_login: None,
        };
        manager.sync_detail_form();
        manager
    }

    pub(crate) fn new_adding(items: Vec<ProviderListItem>, current_alias: Option<&str>) -> Self {
        let mut manager = Self::new(items, current_alias);
        manager.start_inline_add();
        manager
    }

    pub(crate) fn items(&self) -> &[ProviderListItem] {
        &self.items
    }

    #[cfg(test)]
    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn list_row_count(&self) -> usize {
        self.items.len() + 1 + usize::from(self.show_chatgpt_signin_entry())
    }

    pub(crate) fn list_selection(&self) -> ProviderListSelection {
        if self.selected < self.items.len() {
            ProviderListSelection::Provider(self.selected)
        } else if self.selected == self.items.len() {
            ProviderListSelection::AddProvider
        } else {
            #[cfg(feature = "chatgpt-siwc")]
            if self.show_chatgpt_signin_entry() {
                return ProviderListSelection::SignInChatGpt;
            }
            ProviderListSelection::AddProvider
        }
    }

    pub(crate) fn select_alias(&mut self, alias: &str) -> bool {
        let Some(idx) = self.items.iter().position(|item| item.alias() == alias) else {
            return false;
        };
        self.selected = idx;
        self.scroll_offset = self.scroll_offset(12);
        self.adding_new = false;
        self.pending_delete_alias = None;
        self.sync_detail_form();
        true
    }

    pub(crate) fn focus_chatgpt_detail_field(&mut self, field: ChatGptDetailField) {
        if self.selected_is_chatgpt_plan() {
            self.focus = ProviderWorkbenchFocus::Detail;
            self.chatgpt_detail_field = field;
        }
    }

    pub(crate) fn scroll_offset(&self, viewport_height: usize) -> usize {
        let height = viewport_height.max(1);
        let item_selected = self.selected.min(self.items.len().saturating_sub(1));
        let mut offset = self.scroll_offset;
        if item_selected < offset {
            offset = item_selected;
        } else if item_selected >= offset.saturating_add(height) {
            offset = item_selected.saturating_add(1).saturating_sub(height);
        }
        let max_offset = self.items.len().saturating_sub(height);
        offset.min(max_offset)
    }

    pub(crate) fn selected_item(&self) -> Option<&ProviderListItem> {
        self.items.get(self.selected)
    }

    pub(crate) fn selected_is_managed(&self) -> bool {
        self.adding_new
            || self
                .selected_item()
                .is_some_and(ProviderListItem::is_managed)
    }

    pub(crate) fn focus(&self) -> ProviderWorkbenchFocus {
        self.focus
    }

    pub(crate) fn is_adding(&self) -> bool {
        self.adding_new
    }

    pub(crate) fn detail_form(&self) -> Option<&ProviderFormOverlay> {
        self.detail_form.as_ref()
    }

    pub(crate) fn detail_form_mut(&mut self) -> Option<&mut ProviderFormOverlay> {
        self.detail_form.as_mut()
    }

    pub(crate) fn has_chatgpt_plan(&self) -> bool {
        self.items
            .iter()
            .any(|item| item.kind() == ConfiguredProviderKind::ChatGptPlan)
    }

    pub(crate) fn show_chatgpt_signin_entry(&self) -> bool {
        cfg!(feature = "chatgpt-siwc") && !self.has_chatgpt_plan()
    }

    pub(crate) fn selected_is_chatgpt_plan(&self) -> bool {
        !self.adding_new
            && self
                .selected_item()
                .is_some_and(|item| item.kind() == ConfiguredProviderKind::ChatGptPlan)
    }

    pub(crate) fn chatgpt_detail_field(&self) -> ChatGptDetailField {
        self.chatgpt_detail_field
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn chatgpt_login(&self) -> Option<&ChatGptLoginView> {
        self.chatgpt_login.as_ref()
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn is_chatgpt_login_active(&self) -> bool {
        self.chatgpt_login.is_some()
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn begin_chatgpt_login(&mut self, alias: String, ssh_or_headless: bool) {
        self.adding_new = false;
        self.pending_delete_alias = None;
        self.notice = None;
        self.focus = ProviderWorkbenchFocus::Detail;
        self.chatgpt_login = Some(ChatGptLoginView::starting(alias, ssh_or_headless));
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn update_chatgpt_login_started(
        &mut self,
        authorize_url: String,
        redirect_uri: String,
    ) {
        if let Some(login) = self.chatgpt_login.as_mut() {
            login.set_started(authorize_url, redirect_uri);
        }
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn mark_chatgpt_login_completing(&mut self) {
        if let Some(login) = self.chatgpt_login.as_mut() {
            login.set_completing();
        }
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn set_chatgpt_login_error(&mut self, error: Option<String>) {
        if let Some(login) = self.chatgpt_login.as_mut() {
            login.set_error(error);
        }
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn finish_chatgpt_login(&mut self) {
        self.chatgpt_login = None;
        self.focus = ProviderWorkbenchFocus::List;
        self.sync_detail_form();
    }

    pub(crate) fn select(&mut self, index: usize) {
        if self.items.is_empty() {
            return;
        }
        self.selected = index.min(self.items.len() - 1);
        self.scroll_offset = self.scroll_offset(12);
        self.adding_new = false;
        self.focus = ProviderWorkbenchFocus::List;
        self.pending_delete_alias = None;
        self.notice = None;
        self.sync_detail_form();
    }

    pub(crate) fn start_inline_add(&mut self) {
        let used = self.used_aliases();
        let alias = derive_provider_alias("Provider", &used)
            .map(|alias| alias.as_str().to_owned())
            .unwrap_or_else(|_| "provider".to_owned());
        self.adding_new = true;
        self.pending_delete_alias = None;
        self.notice = None;
        self.detail_form = Some(ProviderFormOverlay::new(alias, used));
        self.focus = ProviderWorkbenchFocus::Detail;
    }

    pub(crate) fn focus_detail(&mut self) -> bool {
        if self.selected_is_chatgpt_plan() {
            self.focus = ProviderWorkbenchFocus::Detail;
            self.notice = None;
            return true;
        }
        if !self.selected_is_managed() {
            self.notice = Some(
                "Defined in config.toml/env (read-only here) — press M for models or T to test"
                    .to_owned(),
            );
            return false;
        }
        if self.detail_form.is_some() {
            self.focus = ProviderWorkbenchFocus::Detail;
            self.notice = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn focus_list(&mut self) {
        let was_adding = self.adding_new;
        self.adding_new = false;
        self.focus = ProviderWorkbenchFocus::List;
        self.notice = None;
        if was_adding {
            self.sync_detail_form();
        }
    }

    pub(crate) fn click_detail_field(&mut self, field: ProviderFormField) -> ProviderOverlayAction {
        if !self.selected_is_managed() {
            self.notice = Some("Defined in config.toml/env (read-only here)".to_owned());
            return ProviderOverlayAction::Consumed;
        }
        let Some(form) = self.detail_form.as_mut() else {
            return ProviderOverlayAction::Consumed;
        };
        self.focus = ProviderWorkbenchFocus::Detail;
        self.notice = None;
        form.click_field(field)
    }

    pub(crate) fn trigger_detail_model_discovery(&mut self) -> ProviderOverlayAction {
        if !self.selected_is_managed() {
            return self
                .selected_item()
                .map_or(ProviderOverlayAction::Consumed, |item| {
                    ProviderOverlayAction::OpenModelPicker(item.alias.clone())
                });
        }
        let Some(form) = self.detail_form.as_mut() else {
            return ProviderOverlayAction::Consumed;
        };
        self.focus = ProviderWorkbenchFocus::Detail;
        form.select_field(ProviderFormField::Model);
        form.trigger_model_discovery()
    }

    pub(crate) fn trigger_detail_copy_api_key(&mut self) -> ProviderOverlayAction {
        let Some(form) = self.detail_form.as_mut() else {
            return ProviderOverlayAction::Consumed;
        };
        self.focus = ProviderWorkbenchFocus::Detail;
        form.trigger_copy_api_key()
    }

    pub(crate) fn trigger_test_connection(&mut self) -> ProviderOverlayAction {
        if self.selected_is_chatgpt_plan()
            && let Some(alias) = self.selected_item().map(|item| item.alias.clone())
        {
            self.notice = Some("Testing provider connection…".to_owned());
            return ProviderOverlayAction::TestSavedProvider(alias);
        }
        let Some(form) = self.detail_form.as_ref() else {
            return ProviderOverlayAction::Consumed;
        };
        self.notice = Some("Testing provider connection…".to_owned());
        form.trigger_test_connection()
    }

    pub(crate) fn trigger_chatgpt_browse_models(&mut self) -> ProviderOverlayAction {
        let Some(alias) = self
            .selected_item()
            .filter(|item| item.kind() == ConfiguredProviderKind::ChatGptPlan)
            .map(|item| item.alias.clone())
        else {
            return ProviderOverlayAction::Consumed;
        };
        self.focus = ProviderWorkbenchFocus::Detail;
        self.chatgpt_detail_field = ChatGptDetailField::Model;
        ProviderOverlayAction::OpenModelPicker(alias)
    }

    pub(crate) fn trigger_chatgpt_cycle_reasoning(
        &mut self,
        delta: isize,
    ) -> ProviderOverlayAction {
        let Some((alias, is_managed, current)) = self
            .selected_item()
            .filter(|item| item.kind() == ConfiguredProviderKind::ChatGptPlan)
            .map(|item| {
                (
                    item.alias.clone(),
                    item.is_managed(),
                    item.reasoning_effort().map(str::to_owned),
                )
            })
        else {
            return ProviderOverlayAction::Consumed;
        };
        if !is_managed {
            self.notice = Some("Defined in config.toml (read-only here)".to_owned());
            return ProviderOverlayAction::Consumed;
        }
        self.focus = ProviderWorkbenchFocus::Detail;
        self.chatgpt_detail_field = ChatGptDetailField::ReasoningEffort;
        let next_preset = next_reasoning_preset(current.as_deref(), delta);
        let parsed = next_preset.and_then(|value| ReasoningEffort::new(value).ok());
        ProviderOverlayAction::UpdateChatGptReasoning {
            alias,
            reasoning_effort: parsed,
        }
    }

    pub(crate) fn trigger_chatgpt_clear_reasoning(&mut self) -> ProviderOverlayAction {
        let Some(item) = self
            .selected_item()
            .filter(|item| item.kind() == ConfiguredProviderKind::ChatGptPlan)
        else {
            return ProviderOverlayAction::Consumed;
        };
        if !item.is_managed() {
            self.notice = Some("Defined in config.toml (read-only here)".to_owned());
            return ProviderOverlayAction::Consumed;
        }
        ProviderOverlayAction::UpdateChatGptReasoning {
            alias: item.alias.clone(),
            reasoning_effort: None,
        }
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn trigger_chatgpt_sign_in(&mut self) -> ProviderOverlayAction {
        if let Some(item) = self
            .selected_item()
            .filter(|item| item.kind() == ConfiguredProviderKind::ChatGptPlan)
        {
            let reauth = item
                .chatgpt_account()
                .is_some_and(|account| account.auth_badge.is_signed_in_or_reauth());
            return ProviderOverlayAction::StartChatGptLogin {
                alias: item.alias.clone(),
                reauth,
            };
        }
        if self.show_chatgpt_signin_entry() {
            return ProviderOverlayAction::StartChatGptLogin {
                alias: "chatgpt".to_owned(),
                reauth: false,
            };
        }
        ProviderOverlayAction::Consumed
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn trigger_chatgpt_sign_out(&mut self) -> ProviderOverlayAction {
        let Some(item) = self
            .selected_item()
            .filter(|item| item.kind() == ConfiguredProviderKind::ChatGptPlan)
        else {
            return ProviderOverlayAction::Consumed;
        };
        ProviderOverlayAction::SignOutChatGpt(item.alias.clone())
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn click_chatgpt_callback_input(&mut self) {
        if let Some(login) = self.chatgpt_login.as_mut() {
            login.set_callback_focused(true);
        }
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn trigger_chatgpt_copy_url(&self) -> ProviderOverlayAction {
        self.chatgpt_login
            .as_ref()
            .and_then(|login| login.authorize_url().map(str::to_owned))
            .map_or(
                ProviderOverlayAction::Consumed,
                ProviderOverlayAction::CopyChatGptAuthorizeUrl,
            )
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) fn trigger_chatgpt_cancel_login(&self) -> ProviderOverlayAction {
        if self.chatgpt_login.is_some() {
            ProviderOverlayAction::CancelChatGptLogin
        } else {
            ProviderOverlayAction::Consumed
        }
    }

    pub(crate) fn set_notice(&mut self, notice: Option<String>) {
        self.notice = notice.clone();
        if let Some(form) = self.detail_form.as_mut() {
            form.set_notice(notice);
        }
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        #[cfg(feature = "chatgpt-siwc")]
        if let Some(login) = self.chatgpt_login.as_mut() {
            login.insert_paste(text);
            return;
        }
        if self.focus == ProviderWorkbenchFocus::Detail
            && self.selected_is_managed()
            && let Some(form) = self.detail_form.as_mut()
        {
            form.insert_paste(text);
        }
    }

    pub(crate) fn trigger_delete_selected(&mut self) -> ProviderOverlayAction {
        let Some(item) = self.items.get(self.selected) else {
            return ProviderOverlayAction::Consumed;
        };
        if !item.is_managed() {
            self.notice = Some("Config/env providers cannot be deleted here".to_owned());
            return ProviderOverlayAction::Consumed;
        }
        if self.current_alias() == Some(item.alias()) {
            self.notice = Some("Switch provider before deleting the active one".to_owned());
            return ProviderOverlayAction::Consumed;
        }
        if self.pending_delete_alias.as_deref() == Some(item.alias()) {
            ProviderOverlayAction::DeleteProvider(item.alias.clone())
        } else {
            self.pending_delete_alias = Some(item.alias.clone());
            self.notice = Some(format!("Press d again to delete {}", item.display_name()));
            ProviderOverlayAction::Consumed
        }
    }

    pub(crate) fn current_alias(&self) -> Option<&str> {
        self.current_alias.as_deref()
    }

    pub(crate) fn notice(&self) -> Option<&str> {
        if self.focus == ProviderWorkbenchFocus::Detail
            && let Some(form_notice) = self
                .detail_form
                .as_ref()
                .and_then(ProviderFormOverlay::notice)
        {
            return Some(form_notice);
        }
        self.notice.as_deref()
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ProviderOverlayAction {
        #[cfg(feature = "chatgpt-siwc")]
        if let Some(login) = self.chatgpt_login.as_mut() {
            return match login.handle_key(key) {
                ChatGptLoginKeyAction::Consumed => ProviderOverlayAction::Consumed,
                ChatGptLoginKeyAction::Cancel => ProviderOverlayAction::CancelChatGptLogin,
                ChatGptLoginKeyAction::CopyAuthorizeUrl(url) => {
                    ProviderOverlayAction::CopyChatGptAuthorizeUrl(url)
                }
                ChatGptLoginKeyAction::SubmitCallbackUrl(url) => {
                    ProviderOverlayAction::SubmitChatGptCallbackUrl(url)
                }
            };
        }

        if self.focus == ProviderWorkbenchFocus::Detail && self.selected_is_chatgpt_plan() {
            return self.handle_chatgpt_detail_key(key);
        }

        if self.focus == ProviderWorkbenchFocus::Detail
            && let Some(form) = self.detail_form.as_mut()
        {
            if key.code == KeyCode::Esc {
                if self.items.is_empty() && !self.show_chatgpt_signin_entry() {
                    return ProviderOverlayAction::Back;
                }
                self.focus_list();
                return ProviderOverlayAction::Consumed;
            }
            return form.handle_key(key);
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => ProviderOverlayAction::Back,
            KeyCode::Up | KeyCode::Char('k') => {
                self.step_selection(-1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.step_selection(1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Char('p') if ctrl => {
                self.step_selection(-1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Char('n') if ctrl => {
                self.step_selection(1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::PageUp => {
                self.step_selection(-6);
                ProviderOverlayAction::Consumed
            }
            KeyCode::PageDown => {
                self.step_selection(6);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('e' | 'E') => {
                match self.list_selection() {
                    ProviderListSelection::Provider(_) => {
                        let _ = self.focus_detail();
                        ProviderOverlayAction::Consumed
                    }
                    ProviderListSelection::AddProvider => {
                        self.start_inline_add();
                        ProviderOverlayAction::Consumed
                    }
                    #[cfg(feature = "chatgpt-siwc")]
                    ProviderListSelection::SignInChatGpt => self.trigger_chatgpt_sign_in(),
                }
            }
            KeyCode::Enter => match self.list_selection() {
                ProviderListSelection::AddProvider => {
                    self.start_inline_add();
                    ProviderOverlayAction::Consumed
                }
                #[cfg(feature = "chatgpt-siwc")]
                ProviderListSelection::SignInChatGpt => self.trigger_chatgpt_sign_in(),
                ProviderListSelection::Provider(idx) => match self.items.get(idx) {
                    Some(item) => match item.model() {
                        Some(_) => ProviderOverlayAction::SelectProvider(item.alias().to_owned()),
                        None => ProviderOverlayAction::OpenModelPicker(item.alias().to_owned()),
                    },
                    None => ProviderOverlayAction::Consumed,
                },
            },
            KeyCode::Char('m' | 'M') => self
                .items
                .get(self.selected)
                .map_or(ProviderOverlayAction::Consumed, |item| {
                    ProviderOverlayAction::OpenModelPicker(item.alias.clone())
                }),
            KeyCode::Char('t' | 'T') => self.trigger_test_connection(),
            #[cfg(feature = "chatgpt-siwc")]
            KeyCode::Char('c' | 'C') => self.trigger_chatgpt_sign_in(),
            #[cfg(feature = "chatgpt-siwc")]
            KeyCode::Char('s' | 'S') if self.selected_is_chatgpt_plan() => {
                self.trigger_chatgpt_sign_in()
            }
            #[cfg(feature = "chatgpt-siwc")]
            KeyCode::Char('o' | 'O') if self.selected_is_chatgpt_plan() => {
                self.trigger_chatgpt_sign_out()
            }
            KeyCode::Char('n' | 'N') => {
                self.start_inline_add();
                ProviderOverlayAction::Consumed
            }
            KeyCode::Char('d' | 'D') => self.trigger_delete_selected(),
            _ => ProviderOverlayAction::Consumed,
        }
    }

    fn handle_chatgpt_detail_key(&mut self, key: KeyEvent) -> ProviderOverlayAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.focus_list();
                ProviderOverlayAction::Consumed
            }
            KeyCode::Up | KeyCode::BackTab => {
                self.chatgpt_detail_field = self.chatgpt_detail_field.step(-1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Down | KeyCode::Tab => {
                self.chatgpt_detail_field = self.chatgpt_detail_field.step(1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Left if self.chatgpt_detail_field == ChatGptDetailField::ReasoningEffort => {
                self.trigger_chatgpt_cycle_reasoning(-1)
            }
            KeyCode::Right if self.chatgpt_detail_field == ChatGptDetailField::ReasoningEffort => {
                self.trigger_chatgpt_cycle_reasoning(1)
            }
            KeyCode::Char(' ')
                if ctrl && self.chatgpt_detail_field == ChatGptDetailField::ReasoningEffort =>
            {
                self.trigger_chatgpt_cycle_reasoning(1)
            }
            KeyCode::Backspace | KeyCode::Delete
                if self.chatgpt_detail_field == ChatGptDetailField::ReasoningEffort =>
            {
                self.trigger_chatgpt_clear_reasoning()
            }
            KeyCode::Enter => match self.chatgpt_detail_field {
                ChatGptDetailField::Model => self.trigger_chatgpt_browse_models(),
                ChatGptDetailField::ReasoningEffort => self.trigger_chatgpt_cycle_reasoning(1),
                ChatGptDetailField::Actions => {
                    #[cfg(feature = "chatgpt-siwc")]
                    if self
                        .selected_item()
                        .is_some_and(ProviderListItem::chatgpt_actions_enter_triggers_sign_in)
                    {
                        return self.trigger_chatgpt_sign_in();
                    }
                    match self.selected_item() {
                        Some(item) if item.model().is_some() => {
                            ProviderOverlayAction::SelectProvider(item.alias().to_owned())
                        }
                        Some(item) => {
                            ProviderOverlayAction::OpenModelPicker(item.alias().to_owned())
                        }
                        None => ProviderOverlayAction::Consumed,
                    }
                }
            },
            KeyCode::Char('m' | 'M') => self.trigger_chatgpt_browse_models(),
            KeyCode::Char('t' | 'T') => self.trigger_test_connection(),
            #[cfg(feature = "chatgpt-siwc")]
            KeyCode::Char('s' | 'S' | 'c' | 'C') => self.trigger_chatgpt_sign_in(),
            #[cfg(feature = "chatgpt-siwc")]
            KeyCode::Char('o' | 'O') => self.trigger_chatgpt_sign_out(),
            KeyCode::Char('d' | 'D') => self.trigger_delete_selected(),
            _ => ProviderOverlayAction::Consumed,
        }
    }

    fn step_selection(&mut self, delta: isize) {
        let max_index = self.list_row_count().saturating_sub(1);
        self.selected = if delta < 0 {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected.saturating_add(delta as usize).min(max_index)
        };
        self.scroll_offset = self.scroll_offset(12);
        self.adding_new = false;
        self.pending_delete_alias = None;
        self.notice = None;
        self.sync_detail_form();
    }

    fn used_aliases(&self) -> BTreeSet<String> {
        self.items
            .iter()
            .map(|item| item.alias().to_owned())
            .collect()
    }

    fn sync_detail_form(&mut self) {
        self.chatgpt_detail_field = ChatGptDetailField::Model;
        let used = self.used_aliases();
        self.detail_form = self.items.get(self.selected).and_then(|item| {
            if item.kind() == ConfiguredProviderKind::ChatGptPlan {
                None
            } else {
                Some(ProviderFormOverlay::edit(item.to_form_seed(), used))
            }
        });
    }
}

fn next_reasoning_preset(current: Option<&str>, delta: isize) -> Option<&'static str> {
    let mut options: Vec<Option<&'static str>> =
        Vec::with_capacity(REASONING_EFFORT_PRESETS.len() + 1);
    options.push(None);
    options.extend(REASONING_EFFORT_PRESETS.iter().copied().map(Some));
    let idx = options
        .iter()
        .position(|candidate| *candidate == current)
        .unwrap_or(0);
    let len = options.len();
    let next = if delta < 0 {
        (idx + len - (delta.unsigned_abs() % len)) % len
    } else {
        (idx + (delta as usize)) % len
    };
    options[next]
}
