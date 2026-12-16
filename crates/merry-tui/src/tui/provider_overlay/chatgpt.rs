//! ChatGPT plan detail view model and non-blocking SIWC login UI state.

use super::{ProviderManagerOverlay, ProviderOverlayAction};
#[cfg(feature = "chatgpt-siwc")]
use crate::tui::input::{TextInput, TextInputViewport};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// High-level authentication badge shown on the ChatGPT provider detail pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChatGptAuthBadge {
    #[cfg(feature = "chatgpt-siwc")]
    SignedIn,
    #[cfg(feature = "chatgpt-siwc")]
    ReauthRequired,
    #[cfg(feature = "chatgpt-siwc")]
    SignedOut,
    #[cfg(not(feature = "chatgpt-siwc"))]
    FeatureDisabled,
    #[cfg(feature = "chatgpt-siwc")]
    Unknown,
}

impl ChatGptAuthBadge {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            #[cfg(feature = "chatgpt-siwc")]
            Self::SignedIn => "Signed in",
            #[cfg(feature = "chatgpt-siwc")]
            Self::ReauthRequired => "Re-auth required",
            #[cfg(feature = "chatgpt-siwc")]
            Self::SignedOut => "Signed out",
            #[cfg(not(feature = "chatgpt-siwc"))]
            Self::FeatureDisabled => "Unavailable (feature off)",
            #[cfg(feature = "chatgpt-siwc")]
            Self::Unknown => "Unknown",
        }
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) const fn is_signed_in_or_reauth(self) -> bool {
        matches!(self, Self::SignedIn | Self::ReauthRequired)
    }

    #[cfg(feature = "chatgpt-siwc")]
    pub(crate) const fn needs_sign_in(self) -> bool {
        matches!(self, Self::SignedOut | Self::ReauthRequired | Self::Unknown)
    }
}

/// Redacted account summary attached to a `ChatGptPlan` list item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatGptAccountSummary {
    pub(crate) auth_badge: ChatGptAuthBadge,
    pub(crate) email: Option<String>,
    pub(crate) subject_prefix: Option<String>,
    pub(crate) client_id_prefix: Option<String>,
}

impl ChatGptAccountSummary {
    pub(crate) fn account_label(&self) -> &str {
        self.email
            .as_deref()
            .or(self.subject_prefix.as_deref())
            .unwrap_or("Not signed in")
    }

    pub(crate) fn client_id_label(&self) -> &str {
        self.client_id_prefix.as_deref().unwrap_or("—")
    }

    #[cfg(not(feature = "chatgpt-siwc"))]
    pub(crate) fn feature_disabled() -> Self {
        Self {
            auth_badge: ChatGptAuthBadge::FeatureDisabled,
            email: None,
            subject_prefix: None,
            client_id_prefix: None,
        }
    }
}

/// Interactive rows in the ChatGPT account detail pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ChatGptDetailField {
    #[default]
    Model,
    ReasoningEffort,
    ServiceTier,
    Actions,
}

impl ChatGptDetailField {
    const ALL: [Self; 4] = [
        Self::Model,
        Self::ReasoningEffort,
        Self::ServiceTier,
        Self::Actions,
    ];

    pub(crate) fn step(self, delta: isize) -> Self {
        let idx = Self::ALL.iter().position(|c| *c == self).unwrap_or(0) as isize;
        Self::ALL[(idx + delta).rem_euclid(Self::ALL.len() as isize) as usize]
    }
}

/// Steps through `[None]` + `options` cyclically by `delta`.
pub(crate) fn cycle_optional_str(
    options: &[&'static str],
    current: Option<&str>,
    delta: isize,
) -> Option<&'static str> {
    let idx = current
        .and_then(|cur| options.iter().position(|opt| *opt == cur).map(|i| i + 1))
        .unwrap_or(0) as isize;
    let next = (idx + delta).rem_euclid((options.len() + 1) as isize) as usize;
    next.checked_sub(1).and_then(|i| options.get(i).copied())
}

pub(super) fn handle_chatgpt_detail_key(
    manager: &mut ProviderManagerOverlay,
    key: KeyEvent,
) -> ProviderOverlayAction {
    use ChatGptDetailField as F;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let field = manager.chatgpt_detail_field();
    match (key.code, field) {
        (KeyCode::Esc, _) => {
            manager.focus_list();
            ProviderOverlayAction::Consumed
        }
        (KeyCode::Up | KeyCode::BackTab, _) => {
            manager.set_chatgpt_detail_field(field.step(-1));
            ProviderOverlayAction::Consumed
        }
        (KeyCode::Down | KeyCode::Tab, _) => {
            manager.set_chatgpt_detail_field(field.step(1));
            ProviderOverlayAction::Consumed
        }
        (KeyCode::Left, F::ReasoningEffort | F::ServiceTier) => {
            manager.trigger_chatgpt_field(field, Some(-1))
        }
        (KeyCode::Right | KeyCode::Enter, F::ReasoningEffort | F::ServiceTier) => {
            manager.trigger_chatgpt_field(field, Some(1))
        }
        (KeyCode::Char(' '), F::ReasoningEffort | F::ServiceTier) if ctrl => {
            manager.trigger_chatgpt_field(field, Some(1))
        }
        (KeyCode::Backspace | KeyCode::Delete, F::ReasoningEffort | F::ServiceTier) => {
            manager.trigger_chatgpt_field(field, None)
        }
        (KeyCode::Enter, F::Model) | (KeyCode::Char('m' | 'M'), _) => {
            manager.trigger_chatgpt_browse_models()
        }
        (KeyCode::Enter, F::Actions) => {
            #[cfg(feature = "chatgpt-siwc")]
            if manager
                .selected_item()
                .is_some_and(super::ProviderListItem::chatgpt_actions_enter_triggers_sign_in)
            {
                return manager.trigger_chatgpt_sign_in();
            }
            match manager.selected_item() {
                Some(item) if item.model().is_some() => {
                    ProviderOverlayAction::SelectProvider(item.alias().to_owned())
                }
                Some(item) => ProviderOverlayAction::OpenModelPicker {
                    alias: item.alias().to_owned(),
                    target: super::ModelPickerTarget::ActiveProvider,
                },
                None => ProviderOverlayAction::Consumed,
            }
        }
        (KeyCode::Char('t' | 'T'), _) => manager.trigger_test_connection(),
        #[cfg(feature = "chatgpt-siwc")]
        (KeyCode::Char('s' | 'S' | 'c' | 'C'), _) => manager.trigger_chatgpt_sign_in(),
        #[cfg(feature = "chatgpt-siwc")]
        (KeyCode::Char('o' | 'O'), _) => manager.trigger_chatgpt_sign_out(),
        (KeyCode::Char('d' | 'D'), _) => manager.trigger_delete_selected(),
        _ => ProviderOverlayAction::Consumed,
    }
}

/// Non-blocking waiting state shown inside the Provider Workbench during SIWC sign-in.
#[cfg(feature = "chatgpt-siwc")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatGptLoginView {
    pub(crate) alias: String,
    pub(crate) authorize_url: Option<String>,
    pub(crate) redirect_uri: Option<String>,
    pub(crate) ssh_or_headless: bool,
    pub(crate) phase_label: String,
    callback_input: TextInput,
    pub(crate) callback_focused: bool,
    pub(crate) error: Option<String>,
}

#[cfg(feature = "chatgpt-siwc")]
impl ChatGptLoginView {
    pub(crate) fn starting(alias: String, ssh_or_headless: bool) -> Self {
        Self {
            alias,
            authorize_url: None,
            redirect_uri: None,
            ssh_or_headless,
            phase_label: "Starting ChatGPT sign-in…".to_owned(),
            callback_input: TextInput::default(),
            callback_focused: ssh_or_headless,
            error: None,
        }
    }

    pub(crate) fn callback_viewport(&self, max_width: usize) -> TextInputViewport {
        self.callback_input.viewport_single_line(max_width.max(1))
    }

    pub(crate) fn set_started(&mut self, authorize_url: String, redirect_uri: String) {
        self.authorize_url = Some(authorize_url);
        self.redirect_uri = Some(redirect_uri);
        self.phase_label = "Waiting for ChatGPT sign-in in your browser…".to_owned();
        self.error = None;
    }

    pub(crate) fn set_completing(&mut self) {
        self.phase_label = "Completing ChatGPT sign-in…".to_owned();
        self.error = None;
    }

    pub(crate) fn ssh_forward_port(&self) -> Option<u16> {
        self.redirect_uri
            .as_deref()?
            .strip_prefix("http://127.0.0.1:")?
            .split('/')
            .next()?
            .parse::<u16>()
            .ok()
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        let single = crate::text::single_line_paste_collapsed(text);
        if !single.is_empty() {
            self.callback_focused = true;
            self.error = None;
            self.callback_input.insert_str(&single);
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ProviderOverlayAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain = !ctrl
            && !key.modifiers.contains(KeyModifiers::ALT)
            && !key.modifiers.contains(KeyModifiers::SUPER);

        if key.code == KeyCode::Esc && plain {
            return ProviderOverlayAction::CancelChatGptLogin;
        }
        if matches!(key.code, KeyCode::Char('y' | 'Y'))
            && ctrl
            && !key.modifiers.contains(KeyModifiers::ALT)
            && !key.modifiers.contains(KeyModifiers::SUPER)
        {
            return self.copy_url_action();
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) && plain {
            self.callback_focused = !self.callback_focused;
            return ProviderOverlayAction::Consumed;
        }
        if self.callback_focused {
            if key.code == KeyCode::Enter && plain {
                let raw = self.callback_input.text().trim();
                if raw.is_empty() {
                    self.error = Some(
                        "Paste the full callback URL from your browser before pressing Enter."
                            .to_owned(),
                    );
                    return ProviderOverlayAction::Consumed;
                }
                self.error = None;
                return ProviderOverlayAction::SubmitChatGptCallbackUrl(raw.to_owned());
            }
            self.error = None;
            self.callback_input.handle_key(key);
            return ProviderOverlayAction::Consumed;
        }
        if matches!(key.code, KeyCode::Char('y' | 'Y')) && plain {
            return self.copy_url_action();
        }
        if key.code == KeyCode::Enter && plain {
            let raw = self.callback_input.text().trim();
            if !raw.is_empty() {
                self.error = None;
                return ProviderOverlayAction::SubmitChatGptCallbackUrl(raw.to_owned());
            }
            self.callback_focused = true;
        }
        ProviderOverlayAction::Consumed
    }

    fn copy_url_action(&self) -> ProviderOverlayAction {
        self.authorize_url.clone().map_or(
            ProviderOverlayAction::Consumed,
            ProviderOverlayAction::CopyChatGptAuthorizeUrl,
        )
    }
}
