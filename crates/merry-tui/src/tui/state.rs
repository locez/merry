use crate::tui::{
    completion::{CompletionMenu, CompletionSources},
    input::{InputHistory, TextInput},
    keymap::Keymap,
    links::HoveredLink,
    output_rate::OutputRate,
    plan_view::PlanUiState,
    preferences::{TuiPreferences, TuiSettingsDefaults},
    text_interaction::TextSelection,
    theme::TuiTheme,
    todo_dock::TodoDockState,
    user_shell::{LocalShellCapture, UserShellId},
};
use clipboard::ClipboardFeedback;
use lifecycle::StopFeedbackState;
use merry::events::{AgentRunState, SessionUsage};
use overlays::OverlayState;
pub(crate) use pending_queue::{
    MAX_PENDING_VISIBLE_ITEMS, PendingDockFocus, PendingDockItemId, PendingEditCommit,
    PendingEditSession,
};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
#[cfg(test)]
pub(crate) use timeline::TIMELINE_REVIEW_IDLE_TIMEOUT;
pub(crate) use timeline::TimelineAnchor;
pub(crate) use views::{
    CommandFailure, CommandView, LiveCommandOutput, MAX_EXPANDED_PATCH_LINES, PatchChangeView,
    PatchLineKind, PatchLineView, PatchOperationView, QueuePreviewState, SubagentCrewNotice,
    SubagentCrewNoticeKind, SubagentCrewView, TimelineItem, ToolBatchChild, ToolBatchChildKind,
    ToolBatchChildStatus, ToolBatchView, ToolOutputPreview, UserShellRunning,
};

mod archive_paging;
mod comments;
pub(crate) use comments::CommentHighlight;
mod history_search;
mod input;
mod lifecycle;
mod overlays;
mod pending_queue;
mod permission_dock;
mod status;
pub(crate) use status::format_retry_countdown;
mod subagents;
pub(crate) use subagents::SubagentUpdate;

mod views;

mod settings;
pub(crate) use settings::tier_display_label;

mod clipboard;
mod text_interaction;
mod timeline;
mod tips;
mod viewport;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TurnOutcome {
    Completed,
    AuthBlocked(String),
    Failed(String),
    Cancelled,
}

/// Model identity the runtime session applied, mirrored into [`TuiState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionModel {
    pub(crate) label: String,
    pub(crate) reasoning_effort_label: Option<String>,
    /// Effective context window the runtime resolved for the model; shown until
    /// usage reports one.
    pub(crate) context_window_tokens: Option<u64>,
}

/// Lock-free, `Sync` cache of the latest rendered status-bar width (`u32::MAX` = unrendered).
#[derive(Debug)]
pub(super) struct LastStatusBarWidth(AtomicU32);

impl LastStatusBarWidth {
    const NONE: u32 = u32::MAX;

    const fn none() -> Self {
        Self(AtomicU32::new(Self::NONE))
    }

    pub(super) fn get(&self) -> Option<u16> {
        u16::try_from(self.0.load(Ordering::Relaxed)).ok()
    }

    pub(super) fn set(&self, width: u16) {
        self.0.store(u32::from(width), Ordering::Relaxed);
    }
}

impl Clone for LastStatusBarWidth {
    fn clone(&self) -> Self {
        Self(AtomicU32::new(self.0.load(Ordering::Relaxed)))
    }
}

impl PartialEq for LastStatusBarWidth {
    fn eq(&self, other: &Self) -> bool {
        self.0.load(Ordering::Relaxed) == other.0.load(Ordering::Relaxed)
    }
}

impl Eq for LastStatusBarWidth {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TuiState {
    workspace_root: PathBuf,
    home_dir: Option<PathBuf>,
    model_label: String,
    reasoning_effort_label: Option<String>,
    context_window_tokens: Option<u64>,
    active_model_card: Option<merry::providers::ModelCard>,
    active_card_window_source: Option<merry_app::model_cards::ModelCardWindowSource>,
    configured_keymap: Keymap,
    keymap: Keymap,
    configured_theme: TuiTheme,
    theme: TuiTheme,
    input: TextInput,
    shell_mode: bool,
    running_user_shell: Option<UserShellId>,
    staged_user_shells: Vec<Arc<LocalShellCapture>>,
    viewport_size: ratatui::layout::Size,
    /// Inner composer width from the last layout. Zero means keys use logical lines.
    composer_columns: usize,
    composer_mouse_selecting: bool,
    completion_sources: CompletionSources,
    completion_menu: Option<CompletionMenu>,
    input_history: InputHistory,
    history_search: Option<crate::tui::input::HistorySearch>,
    queue_preview: QueuePreviewState,
    pending_edit: Option<PendingEditSession>,
    pending_dock_focus: PendingDockFocus,
    timeline: Vec<TimelineItem>,
    timeline_versions: Vec<u64>,
    next_timeline_version: u64,
    timeline_cache: crate::tui::render::timeline_cache::TimelineRenderCache,
    show_successful_command_output: bool,
    show_tips: bool,
    tips: crate::tui::tips::TipSessionState,
    last_status_bar_width: LastStatusBarWidth,
    copy_button_position: crate::config::CopyButtonPosition,
    reply_chrome: bool,
    mouse_scroll_lines: usize,
    animations: bool,
    max_reading_width: u16,
    brand_mark: crate::config::BrandMarkMode,
    header_items: Vec<crate::config::HeaderItemKind>,
    session_topic: Option<String>,
    subagent_scope_owner: Option<String>,
    subagents: Vec<crate::tui::subagent_view::SubagentEntry>,
    subagent_descendants: BTreeMap<String, crate::tui::subagent_view::SubagentEntry>,
    task_dock: crate::tui::task_dock::TaskDockState,
    todo_dock: TodoDockState,
    command_details_generation: u64,
    bg_inspect_generation: u64,
    bg_inspect_in_flight: bool,
    timeline_scroll_offset: usize,
    timeline_review_target: Option<TimelineReviewTarget>,
    timeline_anchor: Option<TimelineAnchor>,
    latest_response_above_viewport: bool,
    timeline_has_updates: bool,
    timeline_review_last_activity: Option<tokio::time::Instant>,
    timeline_last_scroll: Option<usize>,
    timeline_scroll_anim: Option<timeline::TimelineScrollAnimation>,
    pending_turn_scroll_animation: bool,
    unloaded_archive_segments: Vec<u32>,
    loading_archive_segment: Option<u32>,
    text_selection: Option<TextSelection>,
    hovered_link: Option<HoveredLink>,
    clipboard_feedback: Option<ClipboardFeedback>,
    pending_local_echoes: Vec<String>,
    pending_local_run_start: bool,
    handoff_distill: lifecycle::HandoffDistillProgress,
    stop_feedback: StopFeedbackState,
    run_state: AgentRunState,
    unseen_turn_outcome: Option<TurnOutcome>,
    active_run_started_at: Option<Instant>,
    last_completed_run_elapsed: Option<Duration>,
    active_model_retry: Option<status::ActiveModelRetryState>,
    pending_empty_input_quit: bool,
    usage: Option<SessionUsage>,
    output_rate: OutputRate,
    overlays: OverlayState,
    permission_dock: Option<crate::tui::permission_dock::PermissionDockState>,
    preferences: TuiPreferences,
    settings_defaults: TuiSettingsDefaults,
    active_permission_grants: merry::permissions::ActivePermissionGrants,
    saved_workspace_permissions: crate::workspace_permissions::WorkspacePermissions,
    workspace_read_only_sandbox: bool,
    plan: PlanUiState,
    comments: comments::CommentSession,
    available_update: Option<String>,
    current_provider_is_managed_chatgpt: bool,
}

/// Explicit timeline jump target owned by detached review mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimelineReviewTarget {
    User(usize),
    Response(usize),
}

impl TimelineReviewTarget {
    pub(super) fn shift_up(self, delta: usize) -> Self {
        match self {
            Self::User(index) => Self::User(index.saturating_add(delta)),
            Self::Response(index) => Self::Response(index.saturating_add(delta)),
        }
    }

    fn adjust_after_remove(self, removed: usize) -> Option<Self> {
        let adjust = |index: usize| {
            if index == removed {
                None
            } else if index > removed {
                Some(index - 1)
            } else {
                Some(index)
            }
        };
        match self {
            Self::User(index) => adjust(index).map(Self::User),
            Self::Response(index) => adjust(index).map(Self::Response),
        }
    }
}

impl TuiState {
    pub(crate) fn new(
        workspace_root: PathBuf,
        model_label: String,
        keymap: Keymap,
        theme: TuiTheme,
    ) -> Self {
        let mut state = Self {
            workspace_root: workspace_root.clone(),
            home_dir: merry::paths::user_home_dir(),
            model_label,
            reasoning_effort_label: None,
            context_window_tokens: None,
            active_model_card: None,
            active_card_window_source: None,
            configured_keymap: keymap.clone(),
            keymap,
            configured_theme: theme.clone(),
            theme,
            input: TextInput::default(),
            shell_mode: false,
            running_user_shell: None,
            staged_user_shells: Vec::new(),
            viewport_size: ratatui::layout::Size::new(100, 30),
            composer_columns: 0,
            composer_mouse_selecting: false,
            completion_sources: CompletionSources::new(workspace_root.clone(), Vec::new()),
            completion_menu: None,
            input_history: InputHistory::default(),
            history_search: None,
            queue_preview: QueuePreviewState::default(),
            pending_edit: None,
            pending_dock_focus: PendingDockFocus::default(),
            timeline: Vec::new(),
            timeline_versions: Vec::new(),
            next_timeline_version: 1,
            timeline_cache: crate::tui::render::timeline_cache::TimelineRenderCache::default(),
            show_successful_command_output: true,
            show_tips: true,
            tips: crate::tui::tips::TipSessionState::from_entropy(),
            last_status_bar_width: LastStatusBarWidth::none(),
            copy_button_position: crate::config::CopyButtonPosition::default(),
            reply_chrome: true,
            mouse_scroll_lines: crate::config::DEFAULT_MOUSE_SCROLL_LINES,
            animations: true,
            max_reading_width: crate::config::DEFAULT_MAX_READING_WIDTH,
            brand_mark: crate::config::BrandMarkMode::Emoji,
            header_items: crate::config::HeaderItemKind::DEFAULT_ITEMS.to_vec(),
            session_topic: None,
            subagent_scope_owner: None,
            subagents: Vec::new(),
            subagent_descendants: BTreeMap::new(),
            task_dock: crate::tui::task_dock::TaskDockState::default(),
            todo_dock: TodoDockState::default(),
            command_details_generation: 0,
            bg_inspect_generation: 0,
            bg_inspect_in_flight: false,
            timeline_scroll_offset: 0,
            timeline_review_target: None,
            timeline_anchor: None,
            latest_response_above_viewport: false,
            timeline_has_updates: false,
            timeline_review_last_activity: None,
            timeline_last_scroll: None,
            timeline_scroll_anim: None,
            pending_turn_scroll_animation: false,
            unloaded_archive_segments: Vec::new(),
            loading_archive_segment: None,
            text_selection: None,
            hovered_link: None,
            clipboard_feedback: None,
            pending_local_echoes: Vec::new(),
            pending_local_run_start: false,
            handoff_distill: lifecycle::HandoffDistillProgress::default(),
            stop_feedback: StopFeedbackState::Idle,
            run_state: AgentRunState::WaitingForInput,
            unseen_turn_outcome: None,
            active_run_started_at: None,
            last_completed_run_elapsed: None,
            active_model_retry: None,
            pending_empty_input_quit: false,
            usage: None,
            output_rate: OutputRate::default(),
            overlays: OverlayState::default(),
            permission_dock: None,
            preferences: TuiPreferences::default(),
            settings_defaults: TuiSettingsDefaults::default(),
            active_permission_grants: merry::permissions::ActivePermissionGrants::default(),
            saved_workspace_permissions:
                crate::workspace_permissions::WorkspacePermissions::default(),
            workspace_read_only_sandbox: false,
            plan: PlanUiState::default(),
            comments: comments::CommentSession::default(),
            available_update: None,
            current_provider_is_managed_chatgpt: false,
        };
        state.ensure_welcome_tip();
        state
    }

    pub(crate) fn with_subagent_scope_owner(mut self, owner: Option<String>) -> Self {
        self.subagent_scope_owner = owner;
        self
    }

    pub(crate) fn available_update(&self) -> Option<&str> {
        self.available_update.as_deref()
    }

    pub(crate) fn set_active_model_card(
        &mut self,
        resolved: Option<merry_app::model_cards::ResolvedModelCard>,
    ) {
        match resolved {
            Some(resolved) => {
                self.active_model_card = Some(resolved.card);
                self.active_card_window_source = resolved.window_source;
            }
            None => {
                self.active_model_card = None;
                self.active_card_window_source = None;
            }
        }
    }

    pub(crate) fn active_model_card(&self) -> Option<&merry::providers::ModelCard> {
        self.active_model_card.as_ref()
    }

    pub(crate) fn current_provider_and_model(&self) -> Option<(String, String)> {
        let provider = self.current_provider_alias()?.to_owned();
        let model = self
            .preferences
            .model_for_provider(&provider)
            .or_else(|| {
                self.settings_defaults
                    .default_model_for_provider(Some(&provider))
            })
            .filter(|m| !m.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let label = self.model_label.trim();
                (!label.is_empty()).then(|| label.to_owned())
            })?;
        Some((provider, model))
    }

    pub(crate) fn set_available_update(&mut self, version: Option<String>) {
        self.available_update = version;
    }

    pub(crate) fn active_permission_grants(&self) -> &merry::permissions::ActivePermissionGrants {
        &self.active_permission_grants
    }

    pub(crate) fn saved_workspace_permissions(
        &self,
    ) -> &crate::workspace_permissions::WorkspacePermissions {
        &self.saved_workspace_permissions
    }

    pub(crate) fn sync_active_permission_grants(
        &mut self,
        grants: merry::permissions::ActivePermissionGrants,
    ) {
        self.active_permission_grants = grants;
        self.clamp_permissions_settings_selection();
    }

    pub(crate) fn sync_saved_workspace_permissions(
        &mut self,
        saved: crate::workspace_permissions::WorkspacePermissions,
    ) {
        self.saved_workspace_permissions = saved;
        self.clamp_permissions_settings_selection();
    }

    pub(crate) const fn is_workspace_read_only_sandbox(&self) -> bool {
        self.workspace_read_only_sandbox
    }

    pub(crate) fn set_workspace_read_only_sandbox(&mut self, read_only: bool) {
        self.workspace_read_only_sandbox = read_only;
        self.clamp_permissions_settings_selection();
    }

    pub(crate) fn managed_permission_items(
        &self,
    ) -> Vec<crate::tui::settings_permissions::PermissionManagedItem> {
        crate::tui::settings_permissions::managed_permission_items(self)
    }

    pub(crate) fn managed_permission_item_count(&self) -> usize {
        self.managed_permission_items().len()
    }

    pub(crate) fn elevated_permission_badge_label(&self) -> Option<String> {
        crate::tui::settings_permissions::elevated_permission_badge_label(
            &self.active_permission_grants,
        )
    }

    fn clamp_permissions_settings_selection(&mut self) {
        let extra = self.managed_permission_item_count();
        if let Some(crate::tui::overlay::Overlay::Settings(settings)) = self.overlay_mut() {
            settings.clamp_selection(extra);
        }
    }

    /// Sets the display-only success-output policy without changing runtime artifacts.
    pub(crate) fn with_successful_command_output(mut self, show_output: bool) -> Self {
        self.show_successful_command_output = show_output;
        self
    }

    /// Sets the corner placement for clickable copy controls on replies and code blocks.
    pub(crate) fn with_copy_button_position(
        mut self,
        position: crate::config::CopyButtonPosition,
    ) -> Self {
        self.copy_button_position = position;
        self
    }

    pub(crate) fn copy_button_position(&self) -> crate::config::CopyButtonPosition {
        self.copy_button_position
    }

    /// Construction-time toggle for assistant reply chrome (`🎀 Merry` header and
    /// reply copy hotspot). Must be configured before pushing timeline items so
    /// cached width profiles stay exact.
    pub(crate) fn with_reply_chrome(mut self, enabled: bool) -> Self {
        self.reply_chrome = enabled;
        self
    }

    pub(crate) const fn reply_chrome_enabled(&self) -> bool {
        self.reply_chrome
    }

    pub(crate) fn task_dock(&self) -> &crate::tui::task_dock::TaskDockState {
        &self.task_dock
    }

    pub(crate) fn todo_dock(&self) -> &TodoDockState {
        &self.todo_dock
    }

    pub(crate) fn todo_dock_mut(&mut self) -> &mut TodoDockState {
        &mut self.todo_dock
    }

    pub(crate) fn task_dock_mut(&mut self) -> &mut crate::tui::task_dock::TaskDockState {
        &mut self.task_dock
    }

    pub(crate) fn sync_background_processes(
        &mut self,
        processes: Vec<merry::process::BackgroundProcessSummary>,
    ) -> bool {
        self.task_dock.set_background_processes(processes)
    }

    pub(crate) fn has_running_background_processes(&self) -> bool {
        self.task_dock.has_running_background_processes()
    }

    /// Sets how many lines each coalesced mouse-wheel notch moves a scrollable pane.
    pub(crate) fn with_mouse_scroll_lines(mut self, lines: usize) -> Self {
        self.mouse_scroll_lines = lines.max(1);
        self
    }

    pub(crate) fn mouse_scroll_lines(&self) -> usize {
        self.mouse_scroll_lines
    }

    pub(crate) fn with_animations(mut self, animations: bool) -> Self {
        self.animations = animations;
        self
    }

    pub(crate) fn animations_enabled(&self) -> bool {
        self.animations
    }

    pub(crate) fn with_brand_mark(mut self, mode: crate::config::BrandMarkMode) -> Self {
        self.brand_mark = mode;
        self
    }

    pub(crate) fn brand_mark(&self) -> crate::config::BrandMarkMode {
        self.brand_mark
    }

    pub(crate) fn primary_brand_badge(&self) -> &'static str {
        crate::tui::glyphs::primary_badge(self.brand_mark)
    }

    pub(crate) fn primary_brand_glyph(&self) -> &'static str {
        crate::tui::glyphs::primary_glyph(self.brand_mark)
    }

    pub(crate) fn with_header_items(mut self, items: Vec<crate::config::HeaderItemKind>) -> Self {
        self.header_items = items;
        self
    }

    pub(crate) fn header_items(&self) -> &[crate::config::HeaderItemKind] {
        &self.header_items
    }

    pub(crate) fn with_session_topic(mut self, topic: Option<String>) -> Self {
        self.session_topic = topic;
        self
    }

    pub(crate) fn set_session_topic(&mut self, topic: Option<String>) {
        self.session_topic = topic;
    }

    pub(crate) fn session_topic(&self) -> Option<&str> {
        self.session_topic.as_deref()
    }

    pub(crate) fn usage(&self) -> Option<&SessionUsage> {
        self.usage.as_ref()
    }

    pub(crate) fn context_window_tokens(&self) -> Option<u64> {
        self.context_window_tokens
    }

    pub(crate) fn output_rate(&self) -> &OutputRate {
        &self.output_rate
    }

    pub(crate) fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }

    pub(crate) fn home_dir(&self) -> Option<&std::path::Path> {
        self.home_dir.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn with_home_dir(mut self, home_dir: Option<PathBuf>) -> Self {
        self.home_dir = home_dir;
        self
    }

    pub(crate) fn model_display_label(&self) -> String {
        self.model_status_label()
    }

    pub(crate) fn timeline_item_version(&self, index: usize) -> u64 {
        self.timeline_versions.get(index).copied().unwrap_or(0)
    }

    pub(crate) fn timeline_cache(
        &self,
    ) -> &crate::tui::render::timeline_cache::TimelineRenderCache {
        &self.timeline_cache
    }

    #[cfg(test)]
    pub(crate) fn layout_cache_misses(&self) -> u64 {
        self.timeline_cache.misses()
    }

    #[cfg(test)]
    pub(crate) fn materialized_layout_count(&self) -> usize {
        self.timeline_cache.materialized_count()
    }

    #[cfg(test)]
    pub(crate) fn cached_width_profile_count(&self) -> usize {
        self.timeline_cache.width_profile_count()
    }

    fn alloc_timeline_version(&mut self) -> u64 {
        let version = self.next_timeline_version;
        self.next_timeline_version = self.next_timeline_version.saturating_add(1);
        version
    }

    fn bump_timeline_version(&mut self, index: usize) {
        let version = self.alloc_timeline_version();
        if let Some(slot) = self.timeline_versions.get_mut(index) {
            *slot = version;
        }
    }

    /// Whether successful process commands and file reads show their bounded output preview.
    pub(crate) fn show_successful_command_output(&self) -> bool {
        self.show_successful_command_output
    }

    pub(crate) fn plan(&self) -> &PlanUiState {
        &self.plan
    }

    pub(crate) fn plan_mut(&mut self) -> &mut PlanUiState {
        &mut self.plan
    }

    pub(crate) fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    pub(crate) fn theme(&self) -> &TuiTheme {
        &self.theme
    }

    pub(super) fn sync_active_ui_preferences(&mut self) {
        let base = match self.preferences.theme_preset {
            Some(preset) => TuiTheme::from_preset(preset),
            None => self.configured_theme.clone(),
        };
        let transparent = self
            .preferences
            .transparent_background
            .unwrap_or(self.settings_defaults.transparent_background);
        self.theme = base.with_transparent_background(transparent);
        self.keymap = self
            .configured_keymap
            .with_overrides(&self.preferences.keymap);
        self.animations = self
            .preferences
            .animations
            .unwrap_or(self.settings_defaults.animations);
        self.brand_mark = self
            .preferences
            .brand_mark
            .unwrap_or(self.settings_defaults.brand_mark);
        self.max_reading_width = self
            .preferences
            .max_reading_width
            .unwrap_or(self.settings_defaults.max_reading_width);
        self.header_items = self
            .preferences
            .header_items
            .clone()
            .unwrap_or_else(|| self.settings_defaults.header_items.clone());
        self.mouse_scroll_lines = self
            .preferences
            .mouse_scroll_lines
            .unwrap_or(self.settings_defaults.mouse_scroll_lines)
            .max(1);
        self.show_successful_command_output = self
            .preferences
            .show_successful_command_output
            .unwrap_or(self.settings_defaults.show_successful_command_output);
        self.show_tips = self
            .preferences
            .show_tips
            .unwrap_or(self.settings_defaults.show_tips);
        if self.show_tips {
            self.ensure_welcome_tip();
        } else {
            self.tips.clear_active();
        }
        self.copy_button_position = self
            .preferences
            .copy_button_position
            .unwrap_or(self.settings_defaults.copy_button_position);
    }

    pub(crate) fn replace_settings_defaults(&mut self, defaults: TuiSettingsDefaults) {
        self.settings_defaults = defaults;
        self.sync_active_ui_preferences();
    }

    pub(crate) fn current_provider_alias(&self) -> Option<&str> {
        self.preferences
            .provider
            .as_deref()
            .or(self.settings_defaults.provider.as_deref())
    }

    pub(crate) fn replace_preferences(&mut self, preferences: TuiPreferences) {
        self.preferences = preferences;
        self.sync_active_ui_preferences();
    }

    pub(crate) fn timeline(&self) -> &[TimelineItem] {
        &self.timeline
    }

    /// Returns the timeline index of the latest non-empty assistant response.
    pub(crate) fn latest_assistant_response_index(&self) -> Option<usize> {
        self.timeline.iter().rposition(|item| match item {
            TimelineItem::Assistant { text } => !text.trim().is_empty(),
            _ => false,
        })
    }

    /// Returns the raw text of the latest non-empty assistant response in the timeline.
    pub(crate) fn latest_assistant_response(&self) -> Option<&str> {
        let index = self.latest_assistant_response_index()?;
        match self.timeline.get(index) {
            Some(TimelineItem::Assistant { text }) => Some(text.as_str()),
            _ => None,
        }
    }

    pub(crate) fn into_timeline(self) -> Vec<TimelineItem> {
        self.timeline
    }

    pub(crate) fn first_user_input_topic(&self) -> Option<String> {
        self.timeline.iter().find_map(|item| {
            let TimelineItem::User { text, .. } = item else {
                return None;
            };
            let topic = super::session_list::compact_session_text(text);
            (!topic.is_empty()).then_some(topic)
        })
    }
}
