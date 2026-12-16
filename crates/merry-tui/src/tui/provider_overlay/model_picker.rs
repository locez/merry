use super::{ModelPickerTarget, ProviderOverlayAction};
use crate::tui::{
    fuzzy::fuzzy_match,
    input::{TextInput, TextInputViewport},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::providers::ModelCard;

const PAGE_STEP: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelListItem {
    id: String,
    owner: Option<String>,
    provider_alias: Option<String>,
    provider_display: Option<String>,
    card: Option<ModelCard>,
}

impl ModelListItem {
    pub(crate) fn new(id: &str, owner: Option<&str>) -> Self {
        Self {
            id: id.to_owned(),
            owner: owner.map(str::to_owned),
            provider_alias: None,
            provider_display: None,
            card: None,
        }
    }

    pub(crate) fn with_provider(mut self, alias: &str, display_name: &str) -> Self {
        self.provider_alias = Some(alias.to_owned());
        self.provider_display = Some(display_name.to_owned());
        self
    }

    pub(crate) fn with_card(mut self, card: Option<ModelCard>) -> Self {
        self.card = card.filter(|c| !c.is_empty());
        self
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    pub(crate) fn provider_alias(&self) -> Option<&str> {
        self.provider_alias.as_deref()
    }

    pub(crate) fn provider_display(&self) -> Option<&str> {
        self.provider_display.as_deref()
    }

    pub(crate) fn card(&self) -> Option<&ModelCard> {
        self.card.as_ref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VisibleModelRow<'a> {
    pub(crate) item: &'a ModelListItem,
    pub(crate) id_positions: Vec<usize>,
    pub(crate) is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelDiscoveryFailure {
    /// Endpoint does not expose a model catalog (e.g. HTTP 404/405): keep the
    /// picker open with an inline guidance notice instead of a blocking dialog.
    Unsupported(String),
    /// Unexpected discovery error: stop loading and record an inline error
    /// banner inside the picker so keyboard typing is never interrupted.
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
    providers: Vec<(String, String)>,
    provider_filter: Option<usize>,
    active_provider: Option<String>,
    active_model: Option<String>,
    models: Vec<ModelListItem>,
    query: TextInput,
    selected: usize,
    scroll_offset: usize,
    status: ModelPickerStatus,
    target: ModelPickerTarget,
}

impl ModelPickerOverlay {
    #[cfg(test)]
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

    pub(crate) fn with_target(
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
        loading: bool,
        target: ModelPickerTarget,
    ) -> Self {
        Self {
            alias,
            display_name,
            providers: Vec::new(),
            provider_filter: None,
            active_provider: None,
            active_model: None,
            models,
            query: TextInput::default(),
            selected: 0,
            scroll_offset: 0,
            status: if loading {
                ModelPickerStatus::Loading
            } else {
                ModelPickerStatus::Ready
            },
            target,
        }
    }

    pub(crate) fn with_providers(mut self, providers: Vec<(String, String)>) -> Self {
        self.providers = providers;
        self
    }

    pub(crate) fn with_active_selection(
        mut self,
        provider_alias: Option<&str>,
        model_id: Option<&str>,
    ) -> Self {
        self.active_provider = provider_alias.map(str::to_owned);
        self.active_model = model_id.map(str::to_owned);
        self.preselect_active();
        self
    }

    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    pub(crate) fn active_filter_alias(&self) -> &str {
        self.provider_filter
            .and_then(|idx| self.providers.get(idx))
            .map(|(alias, _)| alias.as_str())
            .unwrap_or(self.alias.as_str())
    }

    pub(crate) fn display_name(&self) -> &str {
        &self.display_name
    }

    pub(crate) fn providers(&self) -> &[(String, String)] {
        &self.providers
    }

    pub(crate) fn provider_filter(&self) -> Option<usize> {
        self.provider_filter
    }

    pub(crate) fn set_provider_filter(&mut self, filter: Option<usize>) {
        self.provider_filter = filter.filter(|&idx| idx < self.providers.len());
        self.selected = 0;
        self.scroll_offset = 0;
        if self.query.text().trim().is_empty() {
            self.preselect_active();
        }
    }

    pub(crate) fn is_multi_provider(&self) -> bool {
        self.providers.len() > 1
    }

    pub(crate) fn target(&self) -> &ModelPickerTarget {
        &self.target
    }

    pub(crate) fn models_mut(&mut self) -> (&str, &mut [ModelListItem]) {
        (&self.alias, &mut self.models)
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
        let max_offset = self.row_count().saturating_sub(height);
        offset.min(max_offset)
    }

    pub(crate) fn select(&mut self, index: usize) {
        let count = self.row_count();
        if count > 0 {
            self.selected = index.min(count - 1);
            self.sync_scroll_hint(14);
        }
    }

    pub(crate) fn clear_query(&mut self) {
        if !self.query.text().is_empty() {
            self.query.clear();
            self.selected = 0;
            self.scroll_offset = 0;
            self.preselect_active();
        }
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        let single_line = crate::text::single_line_paste_collapsed(text);
        self.query.insert_str(&single_line);
        self.selected = 0;
        self.scroll_offset = 0;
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

    pub(crate) fn total_models(&self) -> usize {
        self.models.len()
    }

    pub(crate) fn visible_rows(&self) -> Vec<VisibleModelRow<'_>> {
        let query = self.query.text().trim();
        let filter_alias = self
            .provider_filter
            .and_then(|idx| self.providers.get(idx))
            .map(|(alias, _)| alias.as_str());

        let filtered = self.models.iter().filter(|model| {
            let item_alias = model.provider_alias().unwrap_or(self.alias.as_str());
            filter_alias.is_none_or(|wanted| item_alias == wanted)
        });

        if query.is_empty() {
            return filtered
                .map(|item| VisibleModelRow {
                    is_active: self.item_is_active(item),
                    item,
                    id_positions: Vec::new(),
                })
                .collect();
        }

        let mut scored: Vec<(i32, usize, VisibleModelRow<'_>)> = filtered
            .enumerate()
            .filter_map(|(order, item)| {
                let id_match = fuzzy_match(item.id(), query);
                let owner_score = item
                    .owner()
                    .and_then(|owner| fuzzy_match(owner, query))
                    .map(|m| m.score - 20);
                let provider_alias = item.provider_alias().unwrap_or(self.alias.as_str());
                let provider_display = item
                    .provider_display()
                    .unwrap_or(self.display_name.as_str());
                let combined_label = format!("{provider_display} {provider_alias} {}", item.id());
                let combined_score = fuzzy_match(&combined_label, query).map(|m| m.score - 10);

                let (best_score, id_positions) = match id_match {
                    Some(m) => {
                        let score = m
                            .score
                            .max(owner_score.unwrap_or(i32::MIN))
                            .max(combined_score.unwrap_or(i32::MIN));
                        (score + 16, m.positions)
                    }
                    None => {
                        let fallback = owner_score.into_iter().chain(combined_score).max()?;
                        (fallback, Vec::new())
                    }
                };
                let active_boost = if self.item_is_active(item) { 8 } else { 0 };
                Some((
                    best_score + active_boost,
                    order,
                    VisibleModelRow {
                        is_active: self.item_is_active(item),
                        item,
                        id_positions,
                    },
                ))
            })
            .collect();

        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, _, row)| row).collect()
    }

    pub(crate) fn visible_models(&self) -> Vec<&ModelListItem> {
        self.visible_rows()
            .into_iter()
            .map(|row| row.item)
            .collect()
    }

    pub(crate) fn manual_model(&self) -> Option<&str> {
        let query = self.query.text().trim();
        let target_alias = self.active_filter_alias();
        (!query.is_empty()
            && merry::providers::ModelName::new(query).is_ok()
            && !self.models.iter().any(|model| {
                model.id == query
                    && model.provider_alias().unwrap_or(self.alias.as_str()) == target_alias
            }))
        .then_some(query)
    }

    pub(crate) fn row_count(&self) -> usize {
        self.visible_rows().len() + usize::from(self.manual_model().is_some())
    }

    /// Merges freshly discovered models for `alias` without clobbering other
    /// providers or jumping the user's current selection mid-navigation.
    pub(crate) fn merge_models(&mut self, alias: &str, incoming: Vec<ModelListItem>) {
        let prev_selection = self.selected_identity();
        let display_name = self
            .providers
            .iter()
            .find(|(a, _)| a == alias)
            .map(|(_, d)| d.clone())
            .unwrap_or_else(|| self.display_name.clone());

        let tagged_incoming: Vec<ModelListItem> = incoming
            .into_iter()
            .map(|item| {
                if self.is_multi_provider() && item.provider_alias().is_none() {
                    item.with_provider(alias, &display_name)
                } else {
                    item
                }
            })
            .collect();

        // Keep seeded active/current model for `alias` if absent from `/models`.
        let mut preserved_active = Vec::new();
        if self.active_provider.as_deref() == Some(alias)
            && let Some(active_model) = self.active_model.as_deref()
            && !tagged_incoming.iter().any(|m| m.id() == active_model)
        {
            let mut item = ModelListItem::new(active_model, None);
            if self.is_multi_provider() {
                item = item.with_provider(alias, &display_name);
            }
            preserved_active.push(item);
        }

        if self.is_multi_provider() {
            let mut next = Vec::with_capacity(self.models.len() + tagged_incoming.len());
            let mut inserted = false;
            for existing in self.models.drain(..) {
                let item_alias = existing.provider_alias().unwrap_or(self.alias.as_str());
                if item_alias == alias {
                    if !inserted {
                        next.append(&mut preserved_active);
                        next.extend(tagged_incoming.iter().cloned());
                        inserted = true;
                    }
                } else {
                    next.push(existing);
                }
            }
            if !inserted {
                next.extend(preserved_active);
                next.extend(tagged_incoming);
            }
            self.models = next;
        } else {
            let mut next = preserved_active;
            next.extend(tagged_incoming);
            self.models = next;
        }

        self.status = ModelPickerStatus::Ready;
        self.restore_selection(prev_selection);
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
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                if !self.query.text().is_empty() {
                    self.clear_query();
                    ProviderOverlayAction::Consumed
                } else {
                    ProviderOverlayAction::Back
                }
            }
            KeyCode::Down => {
                self.move_selection(1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Up => {
                self.move_selection(-1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Char('n') if ctrl => {
                self.move_selection(1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::Char('p') if ctrl => {
                self.move_selection(-1);
                ProviderOverlayAction::Consumed
            }
            KeyCode::PageDown => {
                self.move_selection(PAGE_STEP as isize);
                ProviderOverlayAction::Consumed
            }
            KeyCode::PageUp => {
                self.move_selection(-(PAGE_STEP as isize));
                ProviderOverlayAction::Consumed
            }
            KeyCode::Tab if self.is_multi_provider() => {
                let next = match self.provider_filter {
                    None => Some(0),
                    Some(idx) if idx + 1 < self.providers.len() => Some(idx + 1),
                    Some(_) => None,
                };
                self.set_provider_filter(next);
                ProviderOverlayAction::Consumed
            }
            KeyCode::BackTab if self.is_multi_provider() => {
                let prev = match self.provider_filter {
                    None => Some(self.providers.len() - 1),
                    Some(0) => None,
                    Some(idx) => Some(idx - 1),
                };
                self.set_provider_filter(prev);
                ProviderOverlayAction::Consumed
            }
            KeyCode::F(5) | KeyCode::Char('r') if key.code == KeyCode::F(5) || ctrl => {
                match &self.target {
                    ModelPickerTarget::ProviderForm => ProviderOverlayAction::RefreshFormModels,
                    ModelPickerTarget::ActiveProvider
                    | ModelPickerTarget::QuickSwitch
                    | ModelPickerTarget::QuickReasoning
                    | ModelPickerTarget::SettingsActiveModel
                    | ModelPickerTarget::RoleBinding(_)
                    | ModelPickerTarget::SettingsReasoning(_) => {
                        ProviderOverlayAction::RefreshModels(self.active_filter_alias().to_owned())
                    }
                }
            }
            KeyCode::Enter => {
                let visible = self.visible_rows();
                if let Some(row) = visible.get(self.selected) {
                    let alias = row
                        .item
                        .provider_alias()
                        .unwrap_or(self.alias.as_str())
                        .to_owned();
                    ProviderOverlayAction::SelectModel {
                        alias,
                        model: row.item.id.clone(),
                        target: self.target.clone(),
                    }
                } else if let Some(model) = self.manual_model() {
                    ProviderOverlayAction::SelectModel {
                        alias: self.active_filter_alias().to_owned(),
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
                self.scroll_offset = 0;
                ProviderOverlayAction::Consumed
            }
        }
    }

    fn item_is_active(&self, item: &ModelListItem) -> bool {
        let Some(active_model) = self.active_model.as_deref() else {
            return false;
        };
        if item.id() != active_model {
            return false;
        }
        match self.active_provider.as_deref() {
            Some(active_provider) => {
                item.provider_alias().unwrap_or(self.alias.as_str()) == active_provider
            }
            None => true,
        }
    }

    fn preselect_active(&mut self) {
        if let Some(idx) = self.visible_rows().iter().position(|row| row.is_active) {
            self.selected = idx;
            self.sync_scroll_hint(14);
        }
    }

    fn selected_identity(&self) -> Option<(String, String)> {
        let visible = self.visible_rows();
        visible.get(self.selected).map(|row| {
            (
                row.item
                    .provider_alias()
                    .unwrap_or(self.alias.as_str())
                    .to_owned(),
                row.item.id().to_owned(),
            )
        })
    }

    fn restore_selection(&mut self, previous: Option<(String, String)>) {
        if let Some((prev_alias, prev_id)) = previous {
            let visible = self.visible_rows();
            if let Some(idx) = visible.iter().position(|row| {
                row.item.id() == prev_id
                    && row.item.provider_alias().unwrap_or(self.alias.as_str()) == prev_alias
            }) {
                self.selected = idx;
                self.sync_scroll_hint(14);
                return;
            }
        }
        let max_idx = self.row_count().saturating_sub(1);
        self.selected = self.selected.min(max_idx);
        self.sync_scroll_hint(14);
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.row_count();
        if count == 0 {
            self.selected = 0;
            self.scroll_offset = 0;
            return;
        }
        let next = if delta < 0 {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected
                .saturating_add(delta as usize)
                .min(count.saturating_sub(1))
        };
        self.selected = next;
        self.sync_scroll_hint(14);
    }

    fn sync_scroll_hint(&mut self, viewport_height: usize) {
        self.scroll_offset = self.scroll_offset(viewport_height);
    }
}
