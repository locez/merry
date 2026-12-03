use super::{ModelPickerTarget, ProviderOverlayAction};
use crate::tui::input::{TextInput, TextInputViewport};
use crossterm::event::{KeyCode, KeyEvent};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelListItem {
    id: String,
    owner: Option<String>,
}

impl ModelListItem {
    pub(crate) fn new(id: &str, owner: Option<&str>) -> Self {
        Self {
            id: id.to_owned(),
            owner: owner.map(str::to_owned),
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelDiscoveryFailure {
    /// Endpoint does not expose a model catalog (e.g. HTTP 404/405): keep the
    /// picker open with an inline guidance notice instead of a blocking dialog.
    Unsupported(String),
    /// Unexpected discovery error: stop loading, record inline status, and show
    /// the error dialog.
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelPickerStatus {
    Loading,
    Ready,
    Notice(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelPickerOverlay {
    alias: String,
    display_name: String,
    models: Vec<ModelListItem>,
    query: TextInput,
    selected: usize,
    status: ModelPickerStatus,
    target: ModelPickerTarget,
}

impl ModelPickerOverlay {
    pub(crate) fn new(
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
        loading: bool,
    ) -> Self {
        Self::with_target(
            alias,
            display_name,
            models,
            loading,
            ModelPickerTarget::ActiveProvider,
        )
    }

    pub(crate) fn for_provider_form(
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
    ) -> Self {
        Self::with_target(
            alias,
            display_name,
            models,
            true,
            ModelPickerTarget::ProviderForm,
        )
    }

    pub(crate) fn for_target(
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
        target: ModelPickerTarget,
    ) -> Self {
        Self::with_target(alias, display_name, models, true, target)
    }

    fn with_target(
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
        loading: bool,
        target: ModelPickerTarget,
    ) -> Self {
        Self {
            alias,
            display_name,
            models,
            query: TextInput::default(),
            selected: 0,
            status: if loading {
                ModelPickerStatus::Loading
            } else {
                ModelPickerStatus::Ready
            },
            target,
        }
    }

    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    pub(crate) fn display_name(&self) -> &str {
        &self.display_name
    }

    pub(crate) fn target(&self) -> &ModelPickerTarget {
        &self.target
    }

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
        let count = self.row_count();
        if count > 0 {
            self.selected = index.min(count - 1);
        }
    }

    pub(crate) fn is_loading(&self) -> bool {
        matches!(self.status, ModelPickerStatus::Loading)
    }

    pub(crate) fn notice(&self) -> Option<&str> {
        match &self.status {
            ModelPickerStatus::Notice(message) => Some(message.as_str()),
            _ => None,
        }
    }

    pub(crate) fn error(&self) -> Option<&str> {
        match &self.status {
            ModelPickerStatus::Error(message) => Some(message.as_str()),
            _ => None,
        }
    }

    pub(crate) fn visible_models(&self) -> Vec<&ModelListItem> {
        let query = self.query.text().trim().to_ascii_lowercase();
        self.models
            .iter()
            .filter(|model| {
                query.is_empty()
                    || model.id.to_ascii_lowercase().contains(&query)
                    || model
                        .owner
                        .as_ref()
                        .is_some_and(|owner| owner.to_ascii_lowercase().contains(&query))
            })
            .collect()
    }

    pub(crate) fn manual_model(&self) -> Option<&str> {
        let query = self.query.text().trim();
        (!query.is_empty()
            && merry::providers::ModelName::new(query).is_ok()
            && !self.models.iter().any(|model| model.id == query))
        .then_some(query)
    }

    pub(crate) fn row_count(&self) -> usize {
        self.visible_models().len() + usize::from(self.manual_model().is_some())
    }

    pub(crate) fn set_models(&mut self, models: Vec<ModelListItem>) {
        self.models = models;
        self.status = ModelPickerStatus::Ready;
        self.selected = self.selected.min(self.row_count().saturating_sub(1));
    }

    pub(crate) fn set_loading(&mut self) {
        self.status = ModelPickerStatus::Loading;
    }

    pub(crate) fn set_notice(&mut self, notice: String) {
        self.status = ModelPickerStatus::Notice(notice);
    }

    pub(crate) fn set_error(&mut self, error: String) {
        self.status = ModelPickerStatus::Error(error);
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ProviderOverlayAction {
        match key.code {
            KeyCode::Esc => ProviderOverlayAction::Back,
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.row_count().saturating_sub(1));
                ProviderOverlayAction::Consumed
            }
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::F(5) => match &self.target {
                ModelPickerTarget::ProviderForm => ProviderOverlayAction::RefreshFormModels,
                ModelPickerTarget::ActiveProvider
                | ModelPickerTarget::QuickSwitch
                | ModelPickerTarget::SettingsActiveModel
                | ModelPickerTarget::RoleBinding(_)
                | ModelPickerTarget::SettingsReasoning(_) => {
                    ProviderOverlayAction::RefreshModels(self.alias.clone())
                }
            },
            KeyCode::Enter => {
                let visible = self.visible_models();
                if let Some(model) = visible.get(self.selected) {
                    ProviderOverlayAction::SelectModel {
                        alias: self.alias.clone(),
                        model: model.id.clone(),
                        target: self.target.clone(),
                    }
                } else if let Some(model) = self.manual_model() {
                    ProviderOverlayAction::SelectModel {
                        alias: self.alias.clone(),
                        model: model.to_owned(),
                        target: self.target.clone(),
                    }
                } else {
                    ProviderOverlayAction::Consumed
                }
            }
            _ => {
                self.query.handle_key(key);
                self.selected = 0;
                ProviderOverlayAction::Consumed
            }
        }
    }
}
