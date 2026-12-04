use crate::tui::{
    overlay::{
        MessageDialogKind, MessageDialogOverlay, Overlay, PlanPaletteContext, SettingsOverlay,
    },
    provider_overlay::{
        ModelListItem, ModelPickerOverlay, ProviderFormOverlay, ProviderFormSeed,
        ProviderFormValues, ProviderListItem, ProviderManagerOverlay,
    },
    reasoning_picker::ReasoningPickerOverlay,
    settings_overlay::SettingsCategory,
    state::TuiState,
};
use std::collections::BTreeSet;

/// Owns the visible overlay and its navigation return destinations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct OverlayState {
    overlay: Option<Overlay>,
    dialog_back: Option<Box<Overlay>>,
    provider_overlay_back: Option<ProviderOverlayBack>,
    provider_form_back: Option<ProviderFormBack>,
    provider_workbench_items: Vec<ProviderListItem>,
    reasoning_picker_back: Option<Box<Overlay>>,
    settings_role_picker_back: Option<Box<SettingsOverlay>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProviderFormBack {
    Standalone(ProviderFormOverlay),
    Workbench(ProviderManagerOverlay),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProviderOverlayBack {
    CommandPalette,
    Settings(Box<SettingsOverlay>),
}

impl TuiState {
    pub(crate) fn overlay(&self) -> Option<&Overlay> {
        self.overlays.overlay.as_ref()
    }

    pub(crate) fn overlay_mut(&mut self) -> Option<&mut Overlay> {
        self.overlays.overlay.as_mut()
    }

    pub(crate) fn insert_overlay_paste(&mut self, text: &str) -> bool {
        let Some(overlay) = self.overlays.overlay.as_mut() else {
            return false;
        };
        overlay.insert_paste(text);
        true
    }

    pub(crate) fn open_command_palette(&mut self) {
        self.completion_menu = None;
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        self.overlays.overlay = Some(self.command_palette_overlay());
    }

    pub(crate) fn sync_viewport_size(&mut self, size: ratatui::layout::Size) {
        self.viewport_size = size;
        let compact = crate::tui::settings_render::settings_uses_compact_layout(
            ratatui::layout::Rect::new(0, 0, size.width, size.height),
        );
        if let Some(Overlay::Settings(settings)) = self.overlays.overlay.as_mut() {
            settings.set_compact(compact);
        }
    }

    pub(crate) fn open_settings(&mut self) {
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        let compact = crate::tui::settings_render::settings_uses_compact_layout(
            ratatui::layout::Rect::new(0, 0, self.viewport_size.width, self.viewport_size.height),
        );
        self.overlays.overlay = Some(Overlay::settings_for_viewport(compact));
    }

    pub(crate) fn open_settings_category(&mut self, category: SettingsCategory) {
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        let compact = crate::tui::settings_render::settings_uses_compact_layout(
            ratatui::layout::Rect::new(0, 0, self.viewport_size.width, self.viewport_size.height),
        );
        let mut settings = SettingsOverlay::for_viewport(compact);
        settings.select_category(category);
        self.overlays.overlay = Some(Overlay::Settings(settings));
    }

    pub(crate) fn open_skills_picker(&mut self) -> bool {
        let skills = self.completion_sources.skills().to_vec();
        if skills.is_empty() {
            return false;
        }
        self.completion_menu = None;
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        self.overlays.overlay = Some(Overlay::Skills(
            crate::tui::skills_overlay::SkillsOverlay::new(skills),
        ));
        true
    }

    pub(crate) fn open_session_picker(
        &mut self,
        picker: crate::tui::session_picker::SessionPickerOverlay,
    ) {
        self.completion_menu = None;
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        self.overlays.overlay = Some(Overlay::SessionPicker(picker));
    }

    pub(crate) fn open_command_details(
        &mut self,
        details: crate::tui::command_details::CommandDetails,
    ) {
        self.command_details_generation = self.command_details_generation.saturating_add(1);
        self.completion_menu = None;
        self.overlays = OverlayState::default();
        self.overlays.overlay = Some(Overlay::CommandDetails(details));
    }

    pub(crate) fn open_subagent_inspect(&mut self, agent_id: Option<&str>) {
        let target = agent_id
            .map(str::to_owned)
            .or_else(|| {
                self.subagents()
                    .iter()
                    .rev()
                    .find(|entry| entry.phase.is_active())
                    .or_else(|| self.subagents().last())
                    .map(|entry| entry.agent_id.clone())
            })
            .unwrap_or_default();
        let overlay = crate::tui::subagent_view::SubagentTakeoverOverlay::new(target, self);
        self.completion_menu = None;
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        self.overlays.overlay = Some(Overlay::SubagentInspect(overlay));
    }

    pub(crate) fn select_subagent_inspect(&mut self, agent_id: String) {
        let mut overlay = match self.overlays.overlay.take() {
            Some(Overlay::SubagentInspect(view)) => view,
            other => {
                self.overlays.overlay = other;
                return;
            }
        };
        overlay.select_agent(agent_id, self);
        self.overlays.overlay = Some(Overlay::SubagentInspect(overlay));
    }

    pub(crate) fn step_subagent_inspect(&mut self, delta: isize) {
        let count = self.subagents().len();
        if count == 0 {
            return;
        }
        let current_id = match self.overlays.overlay.as_ref() {
            Some(Overlay::SubagentInspect(view)) => view.selected_agent_id().to_owned(),
            _ => return,
        };
        let current = self
            .subagents()
            .iter()
            .position(|entry| entry.agent_id == current_id)
            .unwrap_or(0);
        let next = if delta < 0 {
            if current == 0 { count - 1 } else { current - 1 }
        } else {
            (current + 1) % count
        };
        let next_id = self.subagents()[next].agent_id.clone();
        self.select_subagent_inspect(next_id);
    }

    pub(crate) fn inspected_subagent_id(&self) -> Option<String> {
        match self.overlays.overlay.as_ref() {
            Some(Overlay::SubagentInspect(view)) => Some(view.selected_agent_id().to_owned()),
            _ => None,
        }
    }

    pub(crate) fn load_subagent_inspect_transcript(
        &mut self,
        agent_id: &str,
        task: &str,
        transcript: &[merry::events::SessionTranscriptItem],
    ) {
        let fallback = self.subagent_by_id(agent_id).cloned();
        if let Some(Overlay::SubagentInspect(view)) = self.overlays.overlay.as_mut() {
            view.load_transcript(agent_id, task, transcript, fallback.as_ref());
        }
    }

    pub(crate) fn apply_subagent_live_event(
        &mut self,
        agent_id: &str,
        event: merry::events::RuntimeEvent,
    ) {
        if let Some(Overlay::SubagentInspect(view)) = self.overlays.overlay.as_mut()
            && view.selected_agent_id() == agent_id
        {
            view.apply_live_event(event);
        }
    }

    pub(crate) fn open_background_task_inspect(&mut self, process_id: String) {
        self.completion_menu = None;
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        self.overlays.overlay = Some(Overlay::BackgroundTaskInspect(
            crate::tui::task_dock::BackgroundTaskOverlay::loading(process_id),
        ));
    }

    pub(crate) fn update_background_task_output(
        &mut self,
        output: merry::process::BackgroundProcessOutput,
    ) {
        if let Some(Overlay::BackgroundTaskInspect(inspector)) = self.overlays.overlay.as_mut()
            && inspector.process_id() == output.summary().id().as_str()
        {
            inspector.set_output(output);
        }
    }

    pub(crate) fn update_background_task_error(&mut self, process_id: &str, message: String) {
        if let Some(Overlay::BackgroundTaskInspect(inspector)) = self.overlays.overlay.as_mut()
            && inspector.process_id() == process_id
        {
            inspector.set_error(message);
        }
    }

    pub(crate) fn inspected_background_process_id(&self) -> Option<String> {
        match self.overlays.overlay.as_ref() {
            Some(Overlay::BackgroundTaskInspect(inspector)) => {
                Some(inspector.process_id().to_owned())
            }
            _ => None,
        }
    }

    pub(crate) fn command_details_generation(&self) -> u64 {
        self.command_details_generation
    }

    pub(crate) fn open_provider_manager(&mut self, items: Vec<ProviderListItem>) {
        self.overlays.provider_form_back = None;
        self.overlays.reasoning_picker_back = None;
        match self.overlays.overlay.take() {
            Some(Overlay::CommandPalette(_)) => {
                self.overlays.provider_overlay_back = Some(ProviderOverlayBack::CommandPalette);
            }
            Some(Overlay::Settings(settings)) => {
                self.overlays.provider_overlay_back =
                    Some(ProviderOverlayBack::Settings(Box::new(settings)));
            }
            Some(
                Overlay::ProviderManager(_)
                | Overlay::ProviderForm(_)
                | Overlay::ModelPicker(_)
                | Overlay::ReasoningPicker(_),
            ) => {}
            Some(
                Overlay::PlanView(_)
                | Overlay::PermissionReview(_)
                | Overlay::Dialog(_)
                | Overlay::CommandDetails(_)
                | Overlay::SubagentInspect(_)
                | Overlay::BackgroundTaskInspect(_)
                | Overlay::Skills(_)
                | Overlay::SessionPicker(_),
            )
            | None => {}
        }
        let current = self.current_provider_alias().map(str::to_owned);
        self.overlays.provider_workbench_items = items.clone();
        self.overlays.overlay = Some(Overlay::ProviderManager(ProviderManagerOverlay::new(
            items,
            current.as_deref(),
        )));
    }

    pub(crate) fn provider_workbench_items(&self) -> &[ProviderListItem] {
        &self.overlays.provider_workbench_items
    }

    pub(crate) fn open_provider_form(&mut self, alias: String, used_aliases: BTreeSet<String>) {
        self.overlays.provider_form_back = None;
        self.overlays.overlay = Some(Overlay::ProviderForm(ProviderFormOverlay::new(
            alias,
            used_aliases,
        )));
    }

    pub(crate) fn open_provider_editor(
        &mut self,
        seed: ProviderFormSeed,
        used_aliases: BTreeSet<String>,
    ) {
        self.overlays.provider_form_back = None;
        self.overlays.overlay = Some(Overlay::ProviderForm(ProviderFormOverlay::edit(
            seed,
            used_aliases,
        )));
    }

    pub(crate) fn open_model_picker(
        &mut self,
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
    ) {
        self.overlays.provider_form_back = None;
        self.overlays.reasoning_picker_back = None;
        self.overlays.settings_role_picker_back = None;
        self.overlays.overlay = Some(Overlay::ModelPicker(ModelPickerOverlay::new(
            alias,
            display_name,
            models,
            true,
        )));
    }

    pub(crate) fn open_targeted_model_picker(
        &mut self,
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
        target: crate::tui::provider_overlay::ModelPickerTarget,
    ) {
        self.overlays.provider_form_back = None;
        self.overlays.reasoning_picker_back = None;
        if let Some(Overlay::Settings(settings)) = self.overlays.overlay.take() {
            self.overlays.settings_role_picker_back = Some(Box::new(settings));
        }
        self.overlays.overlay = Some(Overlay::ModelPicker(ModelPickerOverlay::for_target(
            alias,
            display_name,
            models,
            target,
        )));
    }

    pub(crate) fn restore_settings_after_role_picker(&mut self) -> bool {
        self.overlays.reasoning_picker_back = None;
        if let Some(settings) = self.overlays.settings_role_picker_back.take() {
            self.overlays.overlay = Some(Overlay::Settings(*settings));
            true
        } else {
            false
        }
    }

    pub(crate) fn open_provider_form_model_picker(
        &mut self,
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
    ) -> bool {
        let back = match self.overlays.overlay.take() {
            Some(Overlay::ProviderForm(form)) => ProviderFormBack::Standalone(form),
            Some(Overlay::ProviderManager(manager)) if manager.detail_form().is_some() => {
                ProviderFormBack::Workbench(manager)
            }
            overlay => {
                self.overlays.overlay = overlay;
                return false;
            }
        };
        self.overlays.provider_form_back = Some(back);
        self.overlays.overlay = Some(Overlay::ModelPicker(ModelPickerOverlay::for_provider_form(
            alias,
            display_name,
            models,
        )));
        true
    }

    pub(crate) fn open_reasoning_picker(
        &mut self,
        alias: String,
        model: String,
        target: crate::tui::provider_overlay::ModelPickerTarget,
    ) -> bool {
        self.open_reasoning_picker_with_initial(alias, model, None, target)
    }

    pub(crate) fn open_reasoning_picker_with_initial(
        &mut self,
        alias: String,
        model: String,
        initial: Option<&str>,
        target: crate::tui::provider_overlay::ModelPickerTarget,
    ) -> bool {
        let Some(previous) = self.overlays.overlay.take() else {
            return false;
        };
        self.overlays.reasoning_picker_back = Some(Box::new(previous));
        self.overlays.overlay = Some(Overlay::ReasoningPicker(
            ReasoningPickerOverlay::new(alias, model, target).with_initial_value(initial),
        ));
        true
    }

    pub(crate) fn provider_form_discovery_request(
        &self,
    ) -> Option<(Option<String>, ProviderFormValues)> {
        match self.overlays.provider_form_back.as_ref()? {
            ProviderFormBack::Standalone(form) => Some(form.discovery_request()),
            ProviderFormBack::Workbench(manager) => manager
                .detail_form()
                .map(ProviderFormOverlay::discovery_request),
        }
    }

    pub(crate) fn provider_form_api_key_for_copy(
        &self,
    ) -> Option<(Option<String>, Option<String>)> {
        match self.overlays.overlay.as_ref()? {
            Overlay::ProviderForm(form) => Some(form.api_key_copy_source()),
            Overlay::ProviderManager(manager) => manager
                .detail_form()
                .map(ProviderFormOverlay::api_key_copy_source),
            _ => None,
        }
    }

    pub(crate) fn set_provider_form_notice(&mut self, notice: Option<String>) {
        match self.overlays.overlay.as_mut() {
            Some(Overlay::ProviderForm(form)) => form.set_notice(notice),
            Some(Overlay::ProviderManager(manager)) => {
                if let Some(form) = manager.detail_form_mut() {
                    form.set_notice(notice);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn select_provider_form_model_with_reasoning(
        &mut self,
        model: &str,
        reasoning_effort: &str,
    ) -> bool {
        let Some(back) = self.overlays.provider_form_back.take() else {
            return false;
        };
        match back {
            ProviderFormBack::Standalone(mut form) => {
                form.set_model_and_reasoning(model, reasoning_effort);
                self.overlays.overlay = Some(Overlay::ProviderForm(form));
            }
            ProviderFormBack::Workbench(mut manager) => {
                if let Some(form) = manager.detail_form_mut() {
                    form.set_model_and_reasoning(model, reasoning_effort);
                }
                self.overlays.overlay = Some(Overlay::ProviderManager(manager));
            }
        }
        self.overlays.reasoning_picker_back = None;
        true
    }

    pub(crate) fn restore_settings_after_reasoning_picker(&mut self) -> bool {
        let Some(back) = self.overlays.reasoning_picker_back.take() else {
            return false;
        };
        match *back {
            Overlay::Settings(settings) => {
                self.overlays.overlay = Some(Overlay::Settings(settings));
                true
            }
            overlay => {
                self.overlays.reasoning_picker_back = Some(Box::new(overlay));
                false
            }
        }
    }

    pub(crate) fn update_model_picker(
        &mut self,
        alias: &str,
        result: Result<Vec<ModelListItem>, crate::tui::provider_overlay::ModelDiscoveryFailure>,
    ) {
        match result {
            Ok(models) => {
                if let Some(Overlay::ModelPicker(picker)) = self.overlays.overlay.as_mut()
                    && picker.alias() == alias
                {
                    picker.set_models(models);
                }
            }
            Err(crate::tui::provider_overlay::ModelDiscoveryFailure::Unsupported(notice)) => {
                if let Some(Overlay::ModelPicker(picker)) = self.overlays.overlay.as_mut()
                    && picker.alias() == alias
                {
                    picker.set_notice(notice);
                }
            }
            Err(crate::tui::provider_overlay::ModelDiscoveryFailure::Error(error)) => {
                let matches_picker = if let Some(Overlay::ModelPicker(picker)) =
                    self.overlays.overlay.as_mut()
                    && picker.alias() == alias
                {
                    picker.set_error(error.clone());
                    true
                } else {
                    false
                };
                if matches_picker {
                    self.show_error_dialog("Model discovery failed", error);
                }
            }
        }
    }

    pub(crate) fn mark_model_picker_loading(&mut self, alias: &str) {
        if let Some(Overlay::ModelPicker(picker)) = self.overlays.overlay.as_mut()
            && picker.alias() == alias
        {
            picker.set_loading();
        }
    }

    pub(crate) fn set_provider_overlay_error(&mut self, error: String) {
        self.show_error_dialog("Provider error", error);
    }

    pub(crate) fn show_info_dialog(&mut self, title: &str, message: String) {
        self.show_dialog(MessageDialogKind::Info, title, message);
    }

    pub(crate) fn open_plan_view(&mut self, plan_id: Option<merry::events::PlanId>) {
        let target_id = plan_id.or_else(|| self.plan.preferred_plan_id());
        let Some(plan) = target_id
            .as_ref()
            .and_then(|id| self.plan.plan_by_id(id))
            .cloned()
        else {
            return;
        };
        let overlay = crate::tui::plan_view::PlanViewOverlay::new(&plan, self);
        self.completion_menu = None;
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        self.overlays.overlay = Some(Overlay::PlanView(overlay));
    }

    pub(crate) fn select_plan_view(&mut self, plan_id: merry::events::PlanId) {
        let Some(plan) = self.plan.plan_by_id(&plan_id).cloned() else {
            return;
        };
        let mut overlay = match self.overlays.overlay.take() {
            Some(Overlay::PlanView(view)) => view,
            other => {
                self.overlays.overlay = other;
                return;
            }
        };
        overlay.select_plan(&plan, self);
        self.overlays.overlay = Some(Overlay::PlanView(overlay));
    }

    pub(crate) fn step_plan_view(&mut self, delta: isize) {
        let plans = self.plan.plans();
        let count = plans.len();
        if count <= 1 {
            return;
        }
        let current_id = match self.overlays.overlay.as_ref() {
            Some(Overlay::PlanView(view)) => view.selected_plan_id().clone(),
            _ => return,
        };
        let current = plans
            .iter()
            .position(|doc| doc.summary.id == current_id)
            .unwrap_or(0);
        let next = if delta < 0 {
            if current == 0 { count - 1 } else { current - 1 }
        } else {
            (current + 1) % count
        };
        let next_id = plans[next].summary.id.clone();
        self.select_plan_view(next_id);
    }

    pub(crate) fn refresh_open_plan_view(&mut self, plan: &merry::events::PlanDocument) {
        let mut overlay = match self.overlays.overlay.take() {
            Some(Overlay::PlanView(view)) => view,
            other => {
                self.overlays.overlay = other;
                return;
            }
        };
        overlay.refresh_plan(plan, self);
        self.overlays.overlay = Some(Overlay::PlanView(overlay));
    }

    #[cfg(test)]
    pub(crate) fn open_permission_review(&mut self, approval_id: String, body: String) {
        self.completion_menu = None;
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        self.overlays.overlay = Some(Overlay::permission_review(approval_id, body));
    }

    pub(crate) fn open_permission_review_view(
        &mut self,
        view: crate::permission_prompt::PermissionReviewView,
    ) {
        self.completion_menu = None;
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        self.overlays.overlay = Some(Overlay::permission_review_view(view));
    }

    pub(crate) fn set_permission_review_queue_total(&mut self, total: usize) {
        if let Some(Overlay::PermissionReview(review)) = self.overlays.overlay.as_mut() {
            review.set_queue_total(total);
        }
    }

    pub(crate) fn show_error_dialog(&mut self, title: &str, message: String) {
        self.show_dialog(MessageDialogKind::Error, title, message);
    }

    pub(super) fn show_dialog(&mut self, kind: MessageDialogKind, title: &str, message: String) {
        if !matches!(self.overlays.overlay, Some(Overlay::Dialog(_))) {
            self.overlays.dialog_back = self.overlays.overlay.take().map(Box::new);
        }
        self.overlays.overlay = Some(Overlay::Dialog(MessageDialogOverlay::new(
            kind, title, message,
        )));
    }

    pub(crate) fn close_overlay(&mut self) {
        self.overlays.overlay = None;
        self.overlays.dialog_back = None;
        self.overlays.provider_overlay_back = None;
        self.overlays.provider_form_back = None;
        self.overlays.reasoning_picker_back = None;
        self.overlays.settings_role_picker_back = None;
    }

    pub(crate) fn back_overlay(&mut self) {
        let command_palette = self.command_palette_overlay();
        self.overlays.overlay = match self.overlays.overlay.take() {
            Some(Overlay::Settings(_)) => None,
            Some(Overlay::ProviderManager(_)) => match self.overlays.provider_overlay_back.take() {
                Some(ProviderOverlayBack::Settings(settings)) => Some(Overlay::Settings(*settings)),
                Some(ProviderOverlayBack::CommandPalette) => Some(command_palette),
                None => None,
            },
            Some(Overlay::PermissionReview(_) | Overlay::Dialog(_)) => {
                self.overlays.dialog_back.take().map(|overlay| *overlay)
            }
            Some(Overlay::ModelPicker(_)) => {
                if let Some(settings) = self.overlays.settings_role_picker_back.take() {
                    Some(Overlay::Settings(*settings))
                } else {
                    self.overlays
                        .provider_form_back
                        .take()
                        .map(|back| match back {
                            ProviderFormBack::Standalone(form) => Overlay::ProviderForm(form),
                            ProviderFormBack::Workbench(manager) => {
                                Overlay::ProviderManager(manager)
                            }
                        })
                }
            }
            Some(Overlay::ReasoningPicker(_)) => self
                .overlays
                .reasoning_picker_back
                .take()
                .map(|overlay| *overlay),
            _ => None,
        };
    }

    pub(super) fn command_palette_overlay(&self) -> Overlay {
        Overlay::command_palette_for_plan(PlanPaletteContext::from_plan_state(&self.plan))
    }
}
