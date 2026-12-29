use super::ProviderOverlayAction;
use crate::{
    config::{ConfiguredProviderKind, ProviderAlias, derive_provider_alias, provider_tier_spec},
    provider_management::{ProviderDraft, ProviderManagementError},
    tui::{
        input::{TextInput, TextInputViewport},
        preferences::REASONING_EFFORT_PRESETS,
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::providers::{AnthropicSpeed, OpenAiProtocol, OpenAiServiceTier, ReasoningEffort};
use std::{collections::BTreeSet, fmt};

const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";

const DISPLAY_NAME_INPUT: usize = 0;
const BASE_URL_INPUT: usize = 1;
const API_KEY_INPUT: usize = 2;
const MODEL_INPUT: usize = 3;
const REASONING_EFFORT_INPUT: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderFormField {
    DisplayName,
    Kind,
    Protocol,
    BaseUrl,
    ApiKey,
    Model,
    ReasoningEffort,
    ServiceTier,
    Save,
}

impl ProviderFormField {
    pub(crate) const ALL: [Self; 9] = [
        Self::DisplayName,
        Self::Kind,
        Self::Protocol,
        Self::BaseUrl,
        Self::ApiKey,
        Self::Model,
        Self::ReasoningEffort,
        Self::ServiceTier,
        Self::Save,
    ];
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProviderFormValues {
    pub(crate) display_name: String,
    pub(crate) alias: String,
    pub(crate) kind: ConfiguredProviderKind,
    pub(crate) protocol: Option<OpenAiProtocol>,
    pub(crate) base_url: String,
    pub(crate) api_key: String,
    pub(crate) model: String,
    pub(crate) reasoning_effort: String,
    pub(crate) tier: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderDraftMode {
    Create,
    Update,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderFormSeed {
    pub(crate) original_alias: String,
    pub(crate) display_name: String,
    pub(crate) alias: String,
    pub(crate) kind: ConfiguredProviderKind,
    pub(crate) protocol: Option<OpenAiProtocol>,
    pub(crate) base_url: String,
    pub(crate) model: String,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) tier: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProviderFormMode {
    Add,
    Edit { original_alias: String },
}

impl fmt::Debug for ProviderFormValues {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderFormValues")
            .field("display_name", &self.display_name)
            .field("alias", &self.alias)
            .field("kind", &self.kind)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("tier", &self.tier)
            .finish()
    }
}

impl ProviderFormValues {
    pub(crate) fn to_draft(
        &self,
        mode: ProviderDraftMode,
    ) -> Result<(ProviderAlias, merry::providers::ModelName, ProviderDraft), ProviderManagementError>
    {
        let alias = ProviderAlias::new(self.alias.trim())
            .map_err(|error| ProviderManagementError::Invalid(error.to_string()))?;
        let model = merry::providers::ModelName::new(self.model.trim())
            .map_err(|error| ProviderManagementError::Invalid(error.to_string()))?;
        let draft = match mode {
            ProviderDraftMode::Update => ProviderDraft::for_update(
                self.display_name.trim(),
                alias.clone(),
                self.kind,
                self.protocol,
                self.base_url.trim(),
                (!self.api_key.trim().is_empty()).then_some(self.api_key.trim()),
                model.clone(),
            )?,
            ProviderDraftMode::Create => ProviderDraft::new(
                self.display_name.trim(),
                alias.clone(),
                self.kind,
                self.protocol,
                self.base_url.trim(),
                &self.api_key,
                model.clone(),
            )?,
        };
        let draft = draft
            .with_reasoning_effort_text(&self.reasoning_effort)?
            .with_tier(self.tier)?;
        Ok((alias, model, draft))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProviderFormOverlay {
    fields: [TextInput; 5],
    alias: String,
    used_aliases: BTreeSet<String>,
    mode: ProviderFormMode,
    kind: ConfiguredProviderKind,
    openai_protocol: OpenAiProtocol,
    openai_service_tier: Option<OpenAiServiceTier>,
    anthropic_speed: Option<AnthropicSpeed>,
    selected: usize,
    notice: Option<String>,
}

impl fmt::Debug for ProviderFormOverlay {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderFormOverlay")
            .field("display_name", &self.field(ProviderFormField::DisplayName))
            .field("alias", &self.alias)
            .field("kind", &self.kind)
            .field("protocol", &self.protocol())
            .field("base_url", &self.field(ProviderFormField::BaseUrl))
            .field("api_key", &"<redacted>")
            .field("model", &self.field(ProviderFormField::Model))
            .field("reasoning_effort", &self.reasoning_effort_text())
            .field("tier", &self.tier())
            .field("selected", &self.selected)
            .field("notice", &self.notice)
            .finish()
    }
}

impl ProviderFormOverlay {
    pub(crate) fn new(used_aliases: BTreeSet<String>) -> Self {
        let kind = ConfiguredProviderKind::OpenAiCompatible;
        let alias = derive_add_alias("", kind, &used_aliases);
        let mut fields = std::array::from_fn(|_| TextInput::default());
        fields[BASE_URL_INPUT].replace_text(DEFAULT_OPENAI_BASE_URL.to_owned());
        Self {
            fields,
            alias,
            used_aliases,
            mode: ProviderFormMode::Add,
            kind,
            openai_protocol: OpenAiProtocol::Responses,
            openai_service_tier: None,
            anthropic_speed: None,
            selected: 0,
            notice: None,
        }
    }

    pub(crate) fn edit(seed: ProviderFormSeed, used_aliases: BTreeSet<String>) -> Self {
        let mut fields = std::array::from_fn(|_| TextInput::default());
        fields[DISPLAY_NAME_INPUT].replace_text(seed.display_name);
        fields[BASE_URL_INPUT].replace_text(seed.base_url);
        fields[MODEL_INPUT].replace_text(seed.model);
        if let Some(reasoning_effort) = seed.reasoning_effort {
            fields[REASONING_EFFORT_INPUT].replace_text(reasoning_effort.as_str().to_owned());
        }
        let (openai_service_tier, anthropic_speed) = match (seed.kind, seed.tier) {
            (ConfiguredProviderKind::Anthropic, s) => {
                (None, s.and_then(|v| AnthropicSpeed::new(v).ok()))
            }
            (_, t) => (t.and_then(|v| OpenAiServiceTier::new(v).ok()), None),
        };
        Self {
            fields,
            alias: seed.alias,
            used_aliases,
            mode: ProviderFormMode::Edit {
                original_alias: seed.original_alias,
            },
            kind: seed.kind,
            openai_protocol: seed.protocol.unwrap_or(OpenAiProtocol::Responses),
            openai_service_tier,
            anthropic_speed,
            selected: 0,
            notice: None,
        }
    }

    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    pub(crate) fn is_editing(&self) -> bool {
        matches!(self.mode, ProviderFormMode::Edit { .. })
    }

    pub(crate) fn editing_alias(&self) -> Option<&str> {
        match &self.mode {
            ProviderFormMode::Edit { original_alias } => Some(original_alias.as_str()),
            ProviderFormMode::Add => None,
        }
    }

    pub(crate) fn selected_field(&self) -> ProviderFormField {
        ProviderFormField::ALL[self.selected.min(ProviderFormField::ALL.len() - 1)]
    }

    pub(crate) fn select_field(&mut self, field: ProviderFormField) {
        if let Some(index) = ProviderFormField::ALL
            .iter()
            .position(|candidate| *candidate == field)
        {
            self.selected = index;
        }
    }

    pub(crate) fn click_field(&mut self, field: ProviderFormField) -> ProviderOverlayAction {
        self.notice = None;
        self.select_field(field);
        match field {
            ProviderFormField::Kind => {
                self.toggle_kind();
                ProviderOverlayAction::Consumed
            }
            ProviderFormField::Protocol => {
                self.toggle_protocol();
                ProviderOverlayAction::Consumed
            }
            ProviderFormField::ServiceTier => {
                self.cycle_service_tier(1);
                ProviderOverlayAction::Consumed
            }
            ProviderFormField::Save => self.save_action(),
            _ => ProviderOverlayAction::Consumed,
        }
    }

    pub(crate) fn trigger_model_discovery(&self) -> ProviderOverlayAction {
        let (original_alias, values) = self.discovery_request();
        ProviderOverlayAction::DiscoverFormModels {
            original_alias,
            values,
        }
    }

    pub(crate) fn trigger_copy_api_key(&mut self) -> ProviderOverlayAction {
        self.select_field(ProviderFormField::ApiKey);
        if !self.has_copyable_api_key() {
            self.notice = Some("No API key to copy".to_owned());
            return ProviderOverlayAction::Consumed;
        }
        ProviderOverlayAction::CopyApiKey
    }

    pub(crate) fn has_copyable_api_key(&self) -> bool {
        self.is_editing() || !self.field(ProviderFormField::ApiKey).trim().is_empty()
    }

    pub(crate) fn api_key_copy_source(&self) -> (Option<String>, Option<String>) {
        let draft = self.field(ProviderFormField::ApiKey).trim();
        let draft_api_key = (!draft.is_empty()).then(|| draft.to_owned());
        (self.editing_alias().map(str::to_owned), draft_api_key)
    }

    pub(crate) fn kind(&self) -> ConfiguredProviderKind {
        self.kind
    }

    pub(crate) fn protocol(&self) -> Option<OpenAiProtocol> {
        match self.kind {
            ConfiguredProviderKind::OpenAiCompatible => Some(self.openai_protocol),
            ConfiguredProviderKind::Anthropic
            | ConfiguredProviderKind::Gemini
            | ConfiguredProviderKind::ChatGptPlan => None,
        }
    }

    pub(crate) fn tier(&self) -> Option<&'static str> {
        match self.kind {
            ConfiguredProviderKind::OpenAiCompatible | ConfiguredProviderKind::ChatGptPlan => {
                self.openai_service_tier.map(OpenAiServiceTier::as_str)
            }
            ConfiguredProviderKind::Anthropic => self.anthropic_speed.map(AnthropicSpeed::as_str),
            ConfiguredProviderKind::Gemini => None,
        }
    }

    pub(crate) fn tier_label(&self) -> &'static str {
        if provider_tier_spec(self.kind, self.protocol())
            .options
            .is_empty()
        {
            return "N/A";
        }
        self.tier().unwrap_or("Unset")
    }

    pub(crate) fn reasoning_effort_text(&self) -> &str {
        self.field(ProviderFormField::ReasoningEffort)
    }

    #[cfg(test)]
    pub(crate) fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        let value = self.reasoning_effort_text().trim();
        (!value.is_empty())
            .then(|| ReasoningEffort::new(value).ok())
            .flatten()
    }

    pub(crate) fn field(&self, field: ProviderFormField) -> &str {
        match field_input_index(field) {
            Some(index) => self.fields[index].text(),
            None => "",
        }
    }

    pub(crate) fn field_viewport(
        &self,
        field: ProviderFormField,
        width: usize,
    ) -> Option<TextInputViewport> {
        field_input_index(field).map(|index| self.fields[index].viewport(width))
    }

    pub(crate) fn masked_api_key(&self) -> String {
        let len = self.field(ProviderFormField::ApiKey).chars().count();
        if len > 0 {
            "*".repeat(len)
        } else if self.is_editing() {
            "•••••••••••• (saved)".to_owned()
        } else {
            String::new()
        }
    }

    pub(crate) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub(crate) fn set_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }

    pub(crate) fn set_model(&mut self, model: &str) {
        self.fields[MODEL_INPUT].replace_text(model.to_owned());
        self.select_field(ProviderFormField::Save);
    }

    pub(crate) fn trigger_test_connection(&self) -> ProviderOverlayAction {
        let (original_alias, values) = self.discovery_request();
        ProviderOverlayAction::TestConnection {
            original_alias,
            values,
        }
    }

    pub(crate) fn discovery_request(&self) -> (Option<String>, ProviderFormValues) {
        let original_alias = match &self.mode {
            ProviderFormMode::Add => None,
            ProviderFormMode::Edit { original_alias } => Some(original_alias.clone()),
        };
        (original_alias, self.values())
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        let selected = self.selected_field();
        if let Some(index) = field_input_index(selected) {
            let single_line = crate::text::single_line_paste_stripped(text);
            self.fields[index].insert_str(&single_line);
            if selected == ProviderFormField::DisplayName {
                self.refresh_add_alias();
            }
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ProviderOverlayAction {
        self.notice = None;
        match key.code {
            KeyCode::Esc => ProviderOverlayAction::Back,
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.save_action()
            }
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.trigger_test_connection()
            }
            KeyCode::Char('y' | 'Y')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && self.selected_field() == ProviderFormField::ApiKey =>
            {
                self.trigger_copy_api_key()
            }
            KeyCode::Tab | KeyCode::Down => {
                self.selected = (self.selected + 1) % ProviderFormField::ALL.len();
                ProviderOverlayAction::Consumed
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.selected = (self.selected + ProviderFormField::ALL.len() - 1)
                    % ProviderFormField::ALL.len();
                ProviderOverlayAction::Consumed
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.selected_field() == ProviderFormField::Kind =>
            {
                self.toggle_kind();
                ProviderOverlayAction::Consumed
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if self.selected_field() == ProviderFormField::Protocol =>
            {
                self.toggle_protocol();
                ProviderOverlayAction::Consumed
            }
            KeyCode::Left if self.selected_field() == ProviderFormField::ServiceTier => {
                self.cycle_service_tier(-1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Right | KeyCode::Char(' ')
                if self.selected_field() == ProviderFormField::ServiceTier =>
            {
                self.cycle_service_tier(1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Backspace | KeyCode::Delete
                if self.selected_field() == ProviderFormField::ServiceTier =>
            {
                match self.kind {
                    ConfiguredProviderKind::OpenAiCompatible
                    | ConfiguredProviderKind::ChatGptPlan => self.openai_service_tier = None,
                    ConfiguredProviderKind::Anthropic => self.anthropic_speed = None,
                    ConfiguredProviderKind::Gemini => {}
                }
                ProviderOverlayAction::Consumed
            }
            KeyCode::Char(' ')
                if self.selected_field() == ProviderFormField::ReasoningEffort
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.cycle_reasoning();
                ProviderOverlayAction::Consumed
            }
            KeyCode::Enter if self.selected_field() == ProviderFormField::Model => {
                let (original_alias, values) = self.discovery_request();
                ProviderOverlayAction::DiscoverFormModels {
                    original_alias,
                    values,
                }
            }
            KeyCode::Enter if self.selected_field() == ProviderFormField::Save => {
                self.save_action()
            }
            KeyCode::Enter => {
                self.selected = (self.selected + 1).min(ProviderFormField::ALL.len() - 1);
                ProviderOverlayAction::Consumed
            }
            _ => {
                let selected = self.selected_field();
                if let Some(index) = field_input_index(selected) {
                    self.fields[index].handle_key(key);
                    if selected == ProviderFormField::DisplayName {
                        self.refresh_add_alias();
                    }
                }
                ProviderOverlayAction::Consumed
            }
        }
    }

    fn refresh_add_alias(&mut self) {
        if matches!(self.mode, ProviderFormMode::Add) {
            self.alias = derive_add_alias(
                self.fields[DISPLAY_NAME_INPUT].text(),
                self.kind,
                &self.used_aliases,
            );
        }
    }

    fn toggle_kind(&mut self) {
        let old_default = default_base_url(self.kind);
        self.kind = match self.kind {
            ConfiguredProviderKind::OpenAiCompatible => ConfiguredProviderKind::Anthropic,
            ConfiguredProviderKind::Anthropic if cfg!(feature = "gemini") => {
                ConfiguredProviderKind::Gemini
            }
            ConfiguredProviderKind::Anthropic
            | ConfiguredProviderKind::Gemini
            | ConfiguredProviderKind::ChatGptPlan => ConfiguredProviderKind::OpenAiCompatible,
        };
        let current_url = self.fields[BASE_URL_INPUT].text().trim();
        if current_url.is_empty() || current_url == old_default {
            self.fields[BASE_URL_INPUT].replace_text(default_base_url(self.kind).to_owned());
        }
        self.refresh_add_alias();
    }

    fn toggle_protocol(&mut self) {
        if self.kind != ConfiguredProviderKind::OpenAiCompatible {
            return;
        }
        self.openai_protocol = match self.openai_protocol {
            OpenAiProtocol::Responses => OpenAiProtocol::ChatCompletions,
            OpenAiProtocol::ChatCompletions => OpenAiProtocol::Responses,
        };
        if self.openai_protocol == OpenAiProtocol::ChatCompletions
            && self.openai_service_tier == Some(OpenAiServiceTier::Ultrafast)
        {
            self.openai_service_tier = None;
            self.notice = Some("Cleared service tier (ultrafast is Responses-only)".to_owned());
        }
    }

    fn cycle_service_tier(&mut self, delta: isize) {
        let spec = provider_tier_spec(self.kind, self.protocol());
        if spec.options.is_empty() {
            return;
        }
        let next_value = super::cycle_optional_str(spec.options, self.tier(), delta);
        match self.kind {
            ConfiguredProviderKind::OpenAiCompatible | ConfiguredProviderKind::ChatGptPlan => {
                self.openai_service_tier =
                    next_value.and_then(|value| OpenAiServiceTier::new(value).ok());
            }
            ConfiguredProviderKind::Anthropic => {
                self.anthropic_speed = next_value.and_then(|value| AnthropicSpeed::new(value).ok());
            }
            ConfiguredProviderKind::Gemini => {}
        }
    }

    fn cycle_reasoning(&mut self) {
        let current = self.reasoning_effort_text().trim();
        let next = REASONING_EFFORT_PRESETS
            .iter()
            .position(|value| *value == current)
            .map_or(0, |index| (index + 1) % REASONING_EFFORT_PRESETS.len());
        self.fields[REASONING_EFFORT_INPUT].replace_text(REASONING_EFFORT_PRESETS[next].to_owned());
    }

    fn save_action(&self) -> ProviderOverlayAction {
        match &self.mode {
            ProviderFormMode::Add => ProviderOverlayAction::SaveProvider(self.values()),
            ProviderFormMode::Edit { original_alias } => ProviderOverlayAction::UpdateProvider {
                original_alias: original_alias.clone(),
                values: self.values(),
            },
        }
    }

    fn values(&self) -> ProviderFormValues {
        ProviderFormValues {
            display_name: self.field(ProviderFormField::DisplayName).to_owned(),
            alias: self.alias.clone(),
            kind: self.kind,
            protocol: self.protocol(),
            base_url: self.field(ProviderFormField::BaseUrl).to_owned(),
            api_key: self.field(ProviderFormField::ApiKey).to_owned(),
            model: self.field(ProviderFormField::Model).to_owned(),
            reasoning_effort: self.reasoning_effort_text().trim().to_owned(),
            tier: self.tier(),
        }
    }
}

fn kind_alias_slug(kind: ConfiguredProviderKind) -> &'static str {
    match kind {
        ConfiguredProviderKind::OpenAiCompatible | ConfiguredProviderKind::ChatGptPlan => "openai",
        ConfiguredProviderKind::Anthropic => "anthropic",
        ConfiguredProviderKind::Gemini => "gemini",
    }
}

fn derive_add_alias(
    display_name: &str,
    kind: ConfiguredProviderKind,
    used: &BTreeSet<String>,
) -> String {
    let trimmed = display_name.trim();
    if trimmed.chars().any(|c| c.is_ascii_alphanumeric())
        && let Ok(alias) = derive_provider_alias(trimmed, used)
    {
        return alias.as_str().to_owned();
    }
    let slug = kind_alias_slug(kind);
    derive_provider_alias(slug, used)
        .map(|alias| alias.as_str().to_owned())
        .unwrap_or_else(|_| slug.to_owned())
}

fn default_base_url(kind: ConfiguredProviderKind) -> &'static str {
    match kind {
        ConfiguredProviderKind::OpenAiCompatible | ConfiguredProviderKind::ChatGptPlan => {
            DEFAULT_OPENAI_BASE_URL
        }
        ConfiguredProviderKind::Anthropic => DEFAULT_ANTHROPIC_BASE_URL,
        ConfiguredProviderKind::Gemini => DEFAULT_GEMINI_BASE_URL,
    }
}

fn field_input_index(field: ProviderFormField) -> Option<usize> {
    match field {
        ProviderFormField::DisplayName => Some(DISPLAY_NAME_INPUT),
        ProviderFormField::Kind => None,
        ProviderFormField::Protocol => None,
        ProviderFormField::BaseUrl => Some(BASE_URL_INPUT),
        ProviderFormField::ApiKey => Some(API_KEY_INPUT),
        ProviderFormField::Model => Some(MODEL_INPUT),
        ProviderFormField::ReasoningEffort => Some(REASONING_EFFORT_INPUT),
        ProviderFormField::ServiceTier => None,
        ProviderFormField::Save => None,
    }
}
