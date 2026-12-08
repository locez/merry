//! ChatGPT plan detail view model and non-blocking SIWC login UI state.

#[cfg(feature = "chatgpt-siwc")]
use crate::tui::input::{TextInput, TextInputViewport};
#[cfg(feature = "chatgpt-siwc")]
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
    Actions,
}

impl ChatGptDetailField {
    pub(crate) const ALL: [Self; 3] = [Self::Model, Self::ReasoningEffort, Self::Actions];

    pub(crate) fn step(self, delta: isize) -> Self {
        let idx = Self::ALL
            .iter()
            .position(|candidate| *candidate == self)
            .unwrap_or(0);
        let len = Self::ALL.len();
        let next = if delta < 0 {
            (idx + len - (delta.unsigned_abs() % len)) % len
        } else {
            (idx + (delta as usize)) % len
        };
        Self::ALL[next]
    }
}

/// Action emitted by key handling on the non-blocking ChatGPT sign-in waiting view.
#[cfg(feature = "chatgpt-siwc")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChatGptLoginKeyAction {
    Consumed,
    Cancel,
    CopyAuthorizeUrl(String),
    SubmitCallbackUrl(String),
}

/// Non-blocking waiting state shown inside the Provider Workbench while
/// `ChatGptSiwcLoginSession` is awaiting browser/manual OAuth callback.
#[cfg(feature = "chatgpt-siwc")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatGptLoginView {
    alias: String,
    authorize_url: Option<String>,
    redirect_uri: Option<String>,
    ssh_or_headless: bool,
    phase_label: String,
    callback_input: TextInput,
    callback_focused: bool,
    error: Option<String>,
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

    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    pub(crate) fn authorize_url(&self) -> Option<&str> {
        self.authorize_url.as_deref()
    }

    pub(crate) const fn ssh_or_headless(&self) -> bool {
        self.ssh_or_headless
    }

    pub(crate) fn phase_label(&self) -> &str {
        &self.phase_label
    }

    pub(crate) const fn is_callback_focused(&self) -> bool {
        self.callback_focused
    }

    pub(crate) fn set_callback_focused(&mut self, focused: bool) {
        self.callback_focused = focused;
    }

    pub(crate) fn callback_viewport(&self, max_width: usize) -> TextInputViewport {
        self.callback_input.viewport_single_line(max_width.max(1))
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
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

    pub(crate) fn set_error(&mut self, message: Option<String>) {
        self.error = message;
    }

    pub(crate) fn ssh_forward_port(&self) -> Option<u16> {
        let uri = self.redirect_uri.as_deref()?;
        let rest = uri.strip_prefix("http://127.0.0.1:")?;
        let port_str = rest.split('/').next()?;
        port_str.parse::<u16>().ok()
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        let single_line = crate::text::single_line_paste_collapsed(text);
        if single_line.is_empty() {
            return;
        }
        self.callback_focused = true;
        self.error = None;
        self.callback_input.insert_str(&single_line);
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ChatGptLoginKeyAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);

        if key.code == KeyCode::Esc && !ctrl && !alt && !super_key {
            return ChatGptLoginKeyAction::Cancel;
        }
        if matches!(key.code, KeyCode::Char('y' | 'Y')) && ctrl && !alt && !super_key {
            return self.copy_url_action();
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) && !ctrl && !alt && !super_key {
            self.callback_focused = !self.callback_focused;
            return ChatGptLoginKeyAction::Consumed;
        }
        if self.callback_focused {
            if key.code == KeyCode::Enter && !ctrl && !alt && !super_key {
                let raw = self.callback_input.text().trim();
                if raw.is_empty() {
                    self.error = Some(
                        "Paste the full callback URL from your browser before pressing Enter."
                            .to_owned(),
                    );
                    return ChatGptLoginKeyAction::Consumed;
                }
                self.error = None;
                return ChatGptLoginKeyAction::SubmitCallbackUrl(raw.to_owned());
            }
            self.error = None;
            self.callback_input.handle_key(key);
            return ChatGptLoginKeyAction::Consumed;
        }

        if matches!(key.code, KeyCode::Char('y' | 'Y')) && !ctrl && !alt && !super_key {
            return self.copy_url_action();
        }
        if key.code == KeyCode::Enter && !ctrl && !alt && !super_key {
            let raw = self.callback_input.text().trim();
            if !raw.is_empty() {
                self.error = None;
                return ChatGptLoginKeyAction::SubmitCallbackUrl(raw.to_owned());
            }
            self.callback_focused = true;
        }
        ChatGptLoginKeyAction::Consumed
    }

    fn copy_url_action(&self) -> ChatGptLoginKeyAction {
        self.authorize_url
            .clone()
            .map_or(ChatGptLoginKeyAction::Consumed, |url| {
                ChatGptLoginKeyAction::CopyAuthorizeUrl(url)
            })
    }
}
