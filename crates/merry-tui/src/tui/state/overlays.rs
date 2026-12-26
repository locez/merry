use crate::tui::{
    overlay::{
        MessageDialogKind, MessageDialogOverlay, Overlay, PlanPaletteContext, SettingsOverlay,
    },
    provider_overlay::{
        ModelDiscoveryFailure, ModelListItem, ModelPickerOverlay, ModelPickerTarget,
        ProviderFormOverlay, ProviderFormValues, ProviderListItem, ProviderManagerOverlay,
    },
    reasoning_picker::ReasoningPickerOverlay,
    settings_overlay::SettingsCategory,
    state::TuiState,
};

/// Owns the modal overlay stack (`stack.last()` is the visible front overlay).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct OverlayState {
    stack: Vec<Overlay>,
}

impl TuiState {
    pub(crate) fn overlay(&self) -> Option<&Overlay> {
        self.overlays.stack.last()
    }

    pub(crate) fn overlay_mut(&mut self) -> Option<&mut Overlay> {
        self.overlays.stack.last_mut()
    }

    /// Every open overlay, top of the stack first.
    pub(super) fn overlays_mut(&mut self) -> impl Iterator<Item = &mut Overlay> {
        self.overlays.stack.iter_mut().rev()
    }

    fn open_root_overlay(&mut self, overlay: Overlay) {
        self.completion_menu = None;
        self.revert_settings_choice();
        self.invalidate_bg_inspect_if_present();
        self.overlays.stack.clear();
        self.overlays.stack.push(overlay);
    }

    fn invalidate_bg_inspect_if_present(&mut self) {
        if self
            .overlays
            .stack
            .iter()
            .any(|overlay| matches!(overlay, Overlay::BackgroundTaskInspect(_)))
        {
            self.invalidate_bg_inspect();
        }
    }

    pub(crate) fn invalidate_bg_inspect(&mut self) {
        self.bg_inspect_generation = self.bg_inspect_generation.saturating_add(1);
        self.bg_inspect_in_flight = false;
    }

    fn push_overlay(&mut self, overlay: Overlay) {
        self.completion_menu = None;
        self.overlays.stack.push(overlay);
    }

    pub(crate) fn insert_overlay_paste(&mut self, text: &str) -> bool {
        let Some(overlay) = self.overlays.stack.last_mut() else {
            return false;
        };
        overlay.insert_paste(text);
        true
    }

    pub(crate) fn open_command_palette(&mut self) {
        let palette = self.command_palette_overlay();
        self.open_root_overlay(palette);
    }

    pub(crate) fn open_settings(&mut self) {
        let compact = crate::tui::settings_render::settings_uses_compact_layout(
            ratatui::layout::Rect::new(0, 0, self.viewport_size.width, self.viewport_size.height),
        );
        self.open_root_overlay(Overlay::settings_for_viewport(compact));
    }

    pub(crate) fn open_settings_category(&mut self, category: SettingsCategory) {
        let compact = crate::tui::settings_render::settings_uses_compact_layout(
            ratatui::layout::Rect::new(0, 0, self.viewport_size.width, self.viewport_size.height),
        );
        let mut settings = SettingsOverlay::for_viewport(compact);
        settings.select_category(category);
        self.open_root_overlay(Overlay::Settings(settings));
    }

    pub(crate) fn open_settings_item(&mut self, item: crate::tui::settings_overlay::SettingItem) {
        let compact = crate::tui::settings_render::settings_uses_compact_layout(
            ratatui::layout::Rect::new(0, 0, self.viewport_size.width, self.viewport_size.height),
        );
        let mut settings = SettingsOverlay::for_viewport(compact);
        settings.select_item(item);
        self.open_root_overlay(Overlay::Settings(settings));
    }

    pub(crate) fn open_skills_picker(&mut self) -> bool {
        let skills = self.completion_sources.skills().to_vec();
        if skills.is_empty() {
            return false;
        }
        let mut picker = crate::tui::skills_overlay::SkillsOverlay::new(skills);
        picker.set_compact(matches!(
            self.viewport_profile().width,
            crate::tui::layout::WidthClass::Compact
        ));
        self.open_root_overlay(Overlay::Skills(picker));
        true
    }

    pub(crate) fn open_session_picker(
        &mut self,
        picker: crate::tui::session_picker::SessionPickerOverlay,
    ) {
        self.open_root_overlay(Overlay::SessionPicker(picker));
    }

    pub(crate) fn open_command_details(
        &mut self,
        details: crate::tui::command_details::CommandDetails,
    ) {
        self.command_details_generation = self.command_details_generation.saturating_add(1);
        self.open_root_overlay(Overlay::CommandDetails(details));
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
        self.open_root_overlay(Overlay::SubagentInspect(overlay));
    }

    pub(crate) fn select_subagent_inspect(&mut self, agent_id: String) {
        let Some(Overlay::SubagentInspect(mut view)) = self.overlays.stack.pop() else {
            return;
        };
        view.select_agent(agent_id, self);
        self.overlays.stack.push(Overlay::SubagentInspect(view));
    }

    pub(crate) fn drill_into_subagent_inspect(
        &mut self,
        agent_id: &str,
    ) -> crate::tui::subagent_view::SubagentNavOutcome {
        let Ok(id) = merry::events::SubagentId::new(agent_id) else {
            return crate::tui::subagent_view::SubagentNavOutcome::Unchanged;
        };
        let Some(Overlay::SubagentInspect(mut view)) = self.overlays.stack.pop() else {
            return crate::tui::subagent_view::SubagentNavOutcome::Unchanged;
        };
        let outcome = view.push_agent(id, self);
        self.overlays.stack.push(Overlay::SubagentInspect(view));
        outcome
    }

    pub(crate) fn pop_subagent_inspect(&mut self) -> crate::tui::subagent_view::SubagentNavOutcome {
        let Some(Overlay::SubagentInspect(mut view)) = self.overlays.stack.pop() else {
            return crate::tui::subagent_view::SubagentNavOutcome::Unchanged;
        };
        let outcome = view.pop_agent(self);
        match outcome {
            crate::tui::subagent_view::SubagentNavOutcome::Closed => {}
            crate::tui::subagent_view::SubagentNavOutcome::Navigated
            | crate::tui::subagent_view::SubagentNavOutcome::Unchanged => {
                self.overlays.stack.push(Overlay::SubagentInspect(view));
            }
        }
        outcome
    }

    pub(crate) fn pop_subagent_inspect_to_depth(
        &mut self,
        depth: usize,
    ) -> crate::tui::subagent_view::SubagentNavOutcome {
        let Some(Overlay::SubagentInspect(mut view)) = self.overlays.stack.pop() else {
            return crate::tui::subagent_view::SubagentNavOutcome::Unchanged;
        };
        let outcome = view.pop_to_depth(depth, self);
        match outcome {
            crate::tui::subagent_view::SubagentNavOutcome::Closed => {}
            crate::tui::subagent_view::SubagentNavOutcome::Navigated
            | crate::tui::subagent_view::SubagentNavOutcome::Unchanged => {
                self.overlays.stack.push(Overlay::SubagentInspect(view));
            }
        }
        outcome
    }

    pub(crate) fn step_subagent_inspect(&mut self, delta: isize) {
        let count = self.subagents().len();
        if count == 0 {
            return;
        }
        let current_id = match self.overlays.stack.last() {
            Some(Overlay::SubagentInspect(view)) => view
                .root_agent_id()
                .unwrap_or(view.selected_agent_id())
                .to_owned(),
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
        match self.overlays.stack.last() {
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
        let fallback = self.subagent_entry_any(agent_id).cloned();
        let descendants = self.retained_descendants_under(agent_id);
        if let Some(Overlay::SubagentInspect(view)) = self.overlays.stack.last_mut() {
            view.load_transcript(agent_id, task, transcript, fallback.as_ref(), &descendants);
        }
    }

    pub(crate) fn apply_subagent_live_event(
        &mut self,
        agent_id: &str,
        event: merry::events::RuntimeEvent,
    ) {
        if let Some(entry) = self.subagent_entry_any_mut(agent_id) {
            entry.output_rate.observe(&event);
        }
        if let Some(Overlay::SubagentInspect(view)) = self.overlays.stack.last_mut()
            && view.selected_agent_id() == agent_id
        {
            view.apply_live_event(event);
        }
    }

    pub(crate) fn open_background_task_inspect(&mut self, process_id: String) {
        self.open_root_overlay(Overlay::BackgroundTaskInspect(
            crate::tui::task_dock::BackgroundTaskOverlay::loading(process_id),
        ));
    }

    #[cfg(test)]
    pub(crate) fn bg_inspect_generation(&self) -> u64 {
        self.bg_inspect_generation
    }

    #[cfg(test)]
    pub(crate) fn bg_inspect_in_flight(&self) -> bool {
        self.bg_inspect_in_flight
    }

    pub(crate) fn begin_background_task_inspect_read(&mut self, explicit: bool) -> Option<u64> {
        self.inspected_background_process_id()?;
        if !explicit && self.bg_inspect_in_flight {
            return None;
        }
        if explicit {
            self.bg_inspect_generation = self.bg_inspect_generation.saturating_add(1);
        }
        self.bg_inspect_in_flight = true;
        Some(self.bg_inspect_generation)
    }

    pub(crate) fn apply_background_task_inspect_completion(
        &mut self,
        process_id: &str,
        generation: u64,
        result: Result<
            merry::process::BackgroundReadResult,
            merry::process::BackgroundProcessLookupError,
        >,
    ) -> bool {
        if generation != self.bg_inspect_generation {
            return false;
        }
        self.bg_inspect_in_flight = false;
        let Some(Overlay::BackgroundTaskInspect(inspector)) = self.overlays.stack.last_mut() else {
            return false;
        };
        if inspector.process_id() != process_id {
            return false;
        }
        match result {
            Ok(output) => inspector.set_output(output),
            Err(error) => inspector.set_error(error.message()),
        }
        true
    }

    pub(crate) fn update_background_task_error(&mut self, process_id: &str, message: String) {
        if let Some(Overlay::BackgroundTaskInspect(inspector)) = self.overlays.stack.last_mut()
            && inspector.process_id() == process_id
        {
            inspector.set_error(message);
        }
    }

    pub(crate) fn inspected_background_process_id(&self) -> Option<String> {
        match self.overlays.stack.last() {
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
        self.open_provider_manager_inner(items, false);
    }

    pub(crate) fn open_provider_manager_adding(&mut self, items: Vec<ProviderListItem>) {
        self.open_provider_manager_inner(items, true);
    }

    pub(crate) fn provider_manager_mut(
        &mut self,
    ) -> Option<&mut crate::tui::provider_overlay::ProviderManagerOverlay> {
        match self.overlays.stack.last_mut() {
            Some(Overlay::ProviderManager(manager)) => Some(manager),
            _ => None,
        }
    }

    fn open_provider_manager_inner(&mut self, items: Vec<ProviderListItem>, adding: bool) {
        let current = self.current_provider_alias().map(str::to_owned);
        let mut manager = if adding {
            ProviderManagerOverlay::new_adding(items, current.as_deref())
        } else {
            ProviderManagerOverlay::new(items, current.as_deref())
        };
        let viewport_area =
            ratatui::layout::Rect::new(0, 0, self.viewport_size.width, self.viewport_size.height);
        manager.set_compact(
            crate::tui::provider_render::provider_workbench_uses_compact_layout(viewport_area),
        );
        while matches!(
            self.overlays.stack.last(),
            Some(
                Overlay::ProviderManager(_)
                    | Overlay::ModelPicker(_)
                    | Overlay::ReasoningPicker(_)
                    | Overlay::Dialog(_)
            )
        ) {
            self.overlays.stack.pop();
        }
        // Keep Settings or CommandPalette underneath when launched from them; otherwise open as root.
        if !matches!(
            self.overlays.stack.last(),
            Some(Overlay::Settings(_) | Overlay::CommandPalette(_))
        ) {
            self.revert_settings_choice();
            self.invalidate_bg_inspect_if_present();
            self.overlays.stack.clear();
        }
        self.push_overlay(Overlay::ProviderManager(Box::new(manager)));
    }

    pub(crate) fn open_model_picker_overlay(&mut self, picker: ModelPickerOverlay) {
        if matches!(picker.target(), ModelPickerTarget::QuickSwitch) {
            self.open_root_overlay(Overlay::ModelPicker(picker));
        } else {
            self.push_overlay(Overlay::ModelPicker(picker));
        }
    }

    #[cfg(test)]
    pub(crate) fn open_model_picker(
        &mut self,
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
    ) {
        self.open_model_picker_overlay(ModelPickerOverlay::new(alias, display_name, models, true));
    }

    pub(crate) fn open_targeted_model_picker(
        &mut self,
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
        target: ModelPickerTarget,
    ) {
        let active_model = self
            .preferences()
            .model_for_provider(&alias)
            .map(str::to_owned);
        let picker = ModelPickerOverlay::for_target(alias.clone(), display_name, models, target)
            .with_active_selection(Some(&alias), active_model.as_deref());
        self.open_model_picker_overlay(picker);
    }

    pub(crate) fn open_provider_form_model_picker(
        &mut self,
        alias: String,
        display_name: String,
        models: Vec<ModelListItem>,
    ) -> bool {
        if !matches!(
            self.overlays.stack.last(),
            Some(Overlay::ProviderManager(manager)) if manager.detail_form().is_some()
        ) {
            return false;
        }
        self.push_overlay(Overlay::ModelPicker(ModelPickerOverlay::for_provider_form(
            alias,
            display_name,
            models,
        )));
        true
    }

    pub(crate) fn open_reasoning_picker_with_initial(
        &mut self,
        alias: String,
        model: String,
        initial: Option<&str>,
        capability: Option<&merry::providers::ReasoningCapability>,
        target: ModelPickerTarget,
    ) -> bool {
        let is_quick = matches!(target, ModelPickerTarget::QuickReasoning);
        let mut picker = ReasoningPickerOverlay::new(alias, model, target);
        if let Some(cap) = capability {
            picker.apply_capability(Some(cap));
        }
        let picker = picker.with_initial_value(initial);
        if is_quick {
            self.open_root_overlay(Overlay::ReasoningPicker(picker));
        } else {
            self.push_overlay(Overlay::ReasoningPicker(picker));
        }
        true
    }

    pub(crate) fn open_reasoning_picker_target(&self, force: bool) -> Option<(String, String)> {
        match self.overlays.stack.last()? {
            Overlay::ReasoningPicker(picker) if force || picker.needs_capability_resolution() => {
                Some((picker.alias().to_owned(), picker.model().to_owned()))
            }
            _ => None,
        }
    }

    pub(crate) fn set_open_reasoning_picker_capability(
        &mut self,
        capability: Option<&merry::providers::ReasoningCapability>,
    ) {
        if let Some(Overlay::ReasoningPicker(picker)) = self.overlays.stack.last_mut() {
            picker.apply_capability(capability);
        }
    }

    pub(crate) fn open_model_picker_mut(&mut self) -> Option<&mut ModelPickerOverlay> {
        match self.overlays.stack.last_mut()? {
            Overlay::ModelPicker(picker) => Some(picker),
            _ => None,
        }
    }

    pub(crate) fn provider_form_discovery_request(
        &self,
    ) -> Option<(Option<String>, ProviderFormValues)> {
        self.overlays.stack.iter().rev().find_map(|overlay| {
            if let Overlay::ProviderManager(manager) = overlay {
                manager
                    .detail_form()
                    .map(ProviderFormOverlay::discovery_request)
            } else {
                None
            }
        })
    }

    pub(crate) fn provider_form_api_key_for_copy(
        &self,
    ) -> Option<(Option<String>, Option<String>)> {
        match self.overlays.stack.last()? {
            Overlay::ProviderManager(manager) => manager
                .detail_form()
                .map(ProviderFormOverlay::api_key_copy_source),
            _ => None,
        }
    }

    pub(crate) fn set_provider_form_notice(&mut self, notice: Option<String>) {
        if let Some(Overlay::ProviderManager(manager)) = self.overlays.stack.last_mut() {
            manager.set_notice(notice);
        }
    }

    pub(crate) fn select_provider_form_model(&mut self, model: &str) -> bool {
        while matches!(
            self.overlays.stack.last(),
            Some(Overlay::ModelPicker(_) | Overlay::ReasoningPicker(_))
        ) {
            self.overlays.stack.pop();
        }
        if let Some(Overlay::ProviderManager(manager)) = self.overlays.stack.last_mut()
            && let Some(form) = manager.detail_form_mut()
        {
            form.set_model(model);
            return true;
        }
        false
    }

    pub(crate) fn restore_settings_after_picker(&mut self) -> bool {
        let Some(settings_idx) = self
            .overlays
            .stack
            .iter()
            .rposition(|overlay| matches!(overlay, Overlay::Settings(_)))
        else {
            return false;
        };
        self.overlays.stack.truncate(settings_idx + 1);
        true
    }

    pub(crate) fn update_model_picker(
        &mut self,
        alias: &str,
        result: Result<Vec<ModelListItem>, ModelDiscoveryFailure>,
    ) {
        let Some(Overlay::ModelPicker(picker)) = self.overlays.stack.last_mut() else {
            return;
        };
        if !picker.is_multi_provider() && picker.alias() != alias {
            return;
        }
        match result {
            Ok(models) => picker.merge_models(alias, models),
            Err(ModelDiscoveryFailure::Unsupported(notice)) => picker.set_notice(notice),
            Err(ModelDiscoveryFailure::Error(error)) => picker.set_error(error),
        }
    }

    pub(crate) fn mark_model_picker_loading(&mut self, alias: &str) {
        if let Some(Overlay::ModelPicker(picker)) = self.overlays.stack.last_mut()
            && (picker.is_multi_provider() || picker.alias() == alias)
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
        self.open_root_overlay(Overlay::PlanView(overlay));
    }

    pub(crate) fn open_handoff_preview(&mut self, outcome: merry::HandoffDistillOutcome) {
        let overlay = crate::tui::handoff_view::HandoffPreviewOverlay::new(outcome, self);
        self.open_root_overlay(Overlay::HandoffPreview(overlay));
    }

    pub(crate) fn select_plan_view(&mut self, plan_id: merry::events::PlanId) {
        let Some(plan) = self.plan.plan_by_id(&plan_id).cloned() else {
            return;
        };
        let Some(Overlay::PlanView(mut view)) = self.overlays.stack.pop() else {
            return;
        };
        view.select_plan(&plan, self);
        self.overlays.stack.push(Overlay::PlanView(view));
    }

    pub(crate) fn step_plan_view(&mut self, delta: isize) {
        let plans = self.plan.plans();
        let count = plans.len();
        if count <= 1 {
            return;
        }
        let current_id = match self.overlays.stack.last() {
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
        let Some(Overlay::PlanView(mut view)) = self.overlays.stack.pop() else {
            return;
        };
        view.refresh_plan(plan, self);
        self.overlays.stack.push(Overlay::PlanView(view));
    }

    pub(crate) fn show_error_dialog(&mut self, title: &str, message: String) {
        self.show_dialog(MessageDialogKind::Error, title, message);
    }

    pub(super) fn show_dialog(&mut self, kind: MessageDialogKind, title: &str, message: String) {
        if matches!(self.overlays.stack.last(), Some(Overlay::Dialog(_))) {
            self.overlays.stack.pop();
        }
        self.overlays
            .stack
            .push(Overlay::Dialog(MessageDialogOverlay::new(
                kind, title, message,
            )));
    }

    pub(crate) fn close_overlay(&mut self) {
        self.revert_settings_choice();
        self.invalidate_bg_inspect_if_present();
        self.overlays.stack.clear();
    }

    pub(crate) fn back_overlay(&mut self) {
        if matches!(self.overlay(), Some(Overlay::Settings(_))) {
            self.revert_settings_choice();
        }
        if matches!(
            self.overlays.stack.pop(),
            Some(Overlay::BackgroundTaskInspect(_))
        ) {
            self.invalidate_bg_inspect();
        }
    }

    pub(super) fn command_palette_overlay(&self) -> Overlay {
        use crate::tui::{
            overlay::{CommandPalette, PaletteAction, PaletteEntry},
            preferences::REASONING_EFFORT_PRESETS,
            reasoning_picker::DEFAULT_REASONING_LABEL,
        };

        let plan = PlanPaletteContext::from_plan_state(&self.plan);
        let mut entries = CommandPalette::default_commands_for_plan(plan);
        // Enrich commands with live keybinding labels from the active keymap.
        for entry in &mut entries {
            if let PaletteAction::Command(cmd) = entry.action
                && let Some(spec) = crate::tui::command::all_commands()
                    .iter()
                    .find(|s| s.command == cmd)
                && let Some(binding) = spec
                    .key_action
                    .and_then(|action| self.keymap.binding_label_for(action))
            {
                if entry.detail.is_empty() {
                    entry.detail = binding;
                } else {
                    entry.detail = format!("{binding}  {}", entry.detail);
                }
            }
        }

        // Sub-item 1: Configured providers (one-Enter instant switch).
        let current_provider = self.current_provider_alias();
        for alias in &self.settings_defaults.provider_aliases {
            let model = self
                .preferences
                .model_for_provider(alias)
                .or_else(|| {
                    self.settings_defaults
                        .providers
                        .get(alias)
                        .and_then(|defaults| defaults.default_model.as_deref())
                })
                .unwrap_or("");
            let is_active = current_provider == Some(alias.as_str());
            let detail = match (is_active, model.is_empty()) {
                (true, false) => format!("active · {model}"),
                (true, true) => "active".to_owned(),
                (false, false) => model.to_owned(),
                (false, true) => "provider".to_owned(),
            };
            entries.push(PaletteEntry {
                group: "Provider".to_owned(),
                label: format!("Switch provider: {alias}"),
                detail,
                search_text: format!("provider switch {alias} {model}"),
                action: PaletteAction::SwitchProvider(alias.clone()),
                is_active,
                show_when_empty: false,
            });
        }

        // Sub-item 2: Thinking / reasoning effort presets (one-Enter live switch).
        if let Some((active_alias, active_model)) = self.current_provider_and_model() {
            let active_effort = self
                .preferences
                .reasoning_effort_for_model(&active_alias, &active_model)
                .map(merry::providers::ReasoningEffort::as_str);
            entries.push(PaletteEntry {
                group: "Thinking".to_owned(),
                label: format!("Thinking: {DEFAULT_REASONING_LABEL}"),
                detail: if active_effort.is_none() {
                    "active".to_owned()
                } else {
                    "reset".to_owned()
                },
                search_text: "thinking reasoning effort default auto inherit reset".to_owned(),
                action: PaletteAction::SetReasoning(None),
                is_active: active_effort.is_none(),
                show_when_empty: false,
            });
            let card_efforts: Option<Vec<&str>> = self
                .active_model_card
                .as_ref()
                .and_then(|card| card.reasoning.as_ref())
                .map(|r| {
                    if !r.supported {
                        Vec::new()
                    } else if !r.supported_efforts.is_empty() {
                        r.supported_efforts
                            .iter()
                            .map(merry::providers::ReasoningEffort::as_str)
                            .collect()
                    } else {
                        REASONING_EFFORT_PRESETS.to_vec()
                    }
                });
            let presets: Vec<&str> =
                card_efforts.unwrap_or_else(|| REASONING_EFFORT_PRESETS.to_vec());
            for preset in presets {
                let is_active = active_effort == Some(preset);
                entries.push(PaletteEntry {
                    group: "Thinking".to_owned(),
                    label: format!("Thinking: {preset}"),
                    detail: if is_active {
                        "active".to_owned()
                    } else {
                        "effort".to_owned()
                    },
                    search_text: format!("thinking reasoning effort {preset}"),
                    action: PaletteAction::SetReasoning(Some(preset.to_owned())),
                    is_active,
                    show_when_empty: false,
                });
            }
        }

        // Sub-item 3: Every Settings item (jumps straight to that exact setting).
        for category in SettingsCategory::ALL {
            for &item in category.items() {
                let raw_value = self.setting_value(item);
                let clean_value = raw_value.trim_end_matches(" ▸").to_owned();
                let label = self.setting_label(item);
                entries.push(PaletteEntry {
                    group: format!("Settings · {}", category.label()),
                    label: label.to_owned(),
                    detail: clean_value.clone(),
                    search_text: format!(
                        "settings {} {} {} {}",
                        category.label(),
                        label,
                        item.description(),
                        clean_value
                    ),
                    action: PaletteAction::OpenSetting(item),
                    is_active: false,
                    show_when_empty: false,
                });
            }
        }

        // Sub-item 4: Loaded skills (inserts `$skill-name` straight into composer).
        for skill in self.completion_sources.skills() {
            entries.push(PaletteEntry {
                group: "Skill".to_owned(),
                label: format!("${}", skill.name()),
                detail: skill.description().to_owned(),
                search_text: format!("skill {} {}", skill.name(), skill.description()),
                action: PaletteAction::InsertSkill(skill.name().to_owned()),
                is_active: false,
                show_when_empty: false,
            });
        }

        Overlay::command_palette(entries)
    }
}
