//! Viewport sizing, reading-width configuration, and timeline scroll/jump helpers for [`TuiState`].

use super::{TimelineItem, TimelineReviewTarget, TuiState};
use crate::tui::{layout::ViewportProfile, overlay::Overlay};

impl TuiState {
    pub(crate) fn viewport_size(&self) -> ratatui::layout::Size {
        self.viewport_size
    }

    pub(crate) fn viewport_profile(&self) -> ViewportProfile {
        ViewportProfile::for_area(
            ratatui::layout::Rect::new(0, 0, self.viewport_size.width, self.viewport_size.height),
            self.max_reading_width,
        )
    }

    pub(crate) fn effective_viewport_profile(
        &self,
        fallback: ratatui::layout::Rect,
    ) -> ViewportProfile {
        if self.viewport_size.width == 0 || self.viewport_size.height == 0 {
            ViewportProfile::for_area(fallback, self.max_reading_width)
        } else {
            self.viewport_profile()
        }
    }

    pub(crate) fn sync_viewport_size(&mut self, size: ratatui::layout::Size) {
        self.viewport_size = size;
        let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
        let settings_compact = crate::tui::settings_render::settings_uses_compact_layout(area);
        let provider_compact =
            crate::tui::provider_render::provider_workbench_uses_compact_layout(area);
        let width_compact = matches!(
            self.viewport_profile().width,
            crate::tui::layout::WidthClass::Compact
        );
        let has_multiple_commands = self
            .overlays_mut()
            .any(|overlay| matches!(overlay, Overlay::CommandDetails(_)))
            && self
                .timeline
                .iter()
                .filter(|item| {
                    matches!(
                        item,
                        TimelineItem::Command {
                            view: crate::tui::state::CommandView::Finished { .. }
                        }
                    )
                })
                .nth(1)
                .is_some();
        for overlay in self.overlays_mut() {
            match overlay {
                Overlay::Settings(settings) => settings.set_compact(settings_compact),
                Overlay::Skills(picker) => picker.set_compact(width_compact),
                Overlay::ProviderManager(manager) => manager.set_compact(provider_compact),
                Overlay::CommandDetails(details) => {
                    details.set_compact(width_compact, has_multiple_commands)
                }
                _ => {}
            }
        }
    }

    pub(crate) fn with_max_reading_width(mut self, width: u16) -> Self {
        self.max_reading_width = width;
        self
    }

    pub(crate) fn max_reading_width(&self) -> u16 {
        self.max_reading_width
    }

    pub(crate) fn timeline_scroll_offset(&self) -> usize {
        self.timeline_scroll_offset
    }

    pub(crate) fn timeline_review_target(&self) -> Option<TimelineReviewTarget> {
        self.timeline_review_target
    }

    #[cfg(test)]
    pub(crate) fn timeline_review_user_index(&self) -> Option<usize> {
        match self.timeline_review_target {
            Some(TimelineReviewTarget::User(index)) => Some(index),
            _ => None,
        }
    }

    /// Whether the opening row of the latest assistant response currently sits
    /// above the visible timeline body.
    pub(crate) fn can_jump_to_latest_response_start(&self) -> bool {
        self.latest_response_above_viewport
    }

    pub(crate) fn set_latest_response_above_viewport(&mut self, above: bool) {
        self.latest_response_above_viewport = above;
    }

    pub(crate) fn follow_latest(&mut self) {
        self.timeline_scroll_offset = 0;
        self.timeline_review_target = None;
        self.timeline_anchor = None;
        self.timeline_has_updates = false;
        self.timeline_review_last_activity = None;
        self.timeline_last_scroll = None;
        self.clear_timeline_scroll_animation();
        self.pending_empty_input_quit = false;
    }

    #[cfg(test)]
    pub(crate) fn scroll_timeline_up(&mut self) {
        self.scroll_timeline_up_by(1);
    }

    pub(crate) fn scroll_timeline_up_by(&mut self, lines: usize) {
        self.pending_empty_input_quit = false;
        self.timeline_review_target = None;
        self.timeline_anchor = None;
        self.clear_timeline_scroll_animation();
        self.timeline_scroll_offset = self.timeline_scroll_offset.saturating_add(lines);
        self.note_timeline_review_activity();
    }

    pub(crate) fn scroll_timeline_down_by(&mut self, lines: usize) {
        self.pending_empty_input_quit = false;
        self.timeline_review_target = None;
        self.timeline_anchor = None;
        self.clear_timeline_scroll_animation();
        self.timeline_scroll_offset = self.timeline_scroll_offset.saturating_sub(lines);
        if self.timeline_scroll_offset == 0 {
            self.follow_latest();
        } else {
            self.note_timeline_review_activity();
        }
    }

    pub(crate) fn jump_to_previous_user_input(&mut self) {
        let before = match self.timeline_review_target {
            Some(TimelineReviewTarget::User(index)) => index,
            _ => self.timeline.len(),
        };
        if let Some(index) = self.timeline[..before]
            .iter()
            .rposition(|item| matches!(item, TimelineItem::User { .. }))
        {
            self.pending_empty_input_quit = false;
            self.timeline_review_target = Some(TimelineReviewTarget::User(index));
            self.timeline_anchor = None;
            self.clear_timeline_scroll_animation();
            self.note_timeline_review_activity();
        }
    }

    /// Jumps the timeline viewport directly to the opening anchor of the latest
    /// non-empty assistant response.
    pub(crate) fn jump_to_latest_response(&mut self) {
        if let Some(index) = self.latest_assistant_response_index() {
            self.pending_empty_input_quit = false;
            self.timeline_review_target = Some(TimelineReviewTarget::Response(index));
            self.timeline_anchor = None;
            self.clear_timeline_scroll_animation();
            self.note_timeline_review_activity();
        }
    }
}
