use super::{
    CommandFailure, CommandView, LiveCommandOutput, StagedUserShell, TimelineItem,
    ToolOutputPreview, TuiState, UserShellRunning,
};
use crate::tui::user_shell::{
    CommandOutputSource, LocalShellCapture, UserShellContextState, UserShellId,
};
use merry::events::ToolOutputStream;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const TURN_SCROLL_ANIMATION_DURATION: Duration = Duration::from_millis(220);
/// Idle duration while a run is active before detached timeline review
/// automatically returns to following the latest output.
pub(crate) const TIMELINE_REVIEW_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Identifies the displayed item and wrapped row, independently of later timeline growth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimelineAnchor {
    pub(crate) item_index: usize,
    pub(crate) row: usize,
}

impl TimelineAnchor {
    pub(crate) fn new(item_index: usize, row: usize) -> Self {
        Self { item_index, row }
    }
}

/// Short ease-out glide used when a newly sent user turn anchors to the top of
/// the timeline, avoiding an abrupt full-screen jump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimelineScrollAnimation {
    from_row: usize,
    to_row: usize,
    started_at: Instant,
    duration: Duration,
}

impl TimelineScrollAnimation {
    pub(crate) fn new(from_row: usize, to_row: usize, started_at: Instant) -> Self {
        Self {
            from_row,
            to_row,
            started_at,
            duration: TURN_SCROLL_ANIMATION_DURATION,
        }
    }

    pub(crate) fn row_at(&self, elapsed: Duration) -> usize {
        if elapsed >= self.duration || self.duration.is_zero() || self.from_row == self.to_row {
            return self.to_row;
        }
        let progress = (elapsed.as_secs_f64() / self.duration.as_secs_f64()).clamp(0.0, 1.0);
        // Ease-out cubic: starts brisk so input feels responsive, then settles softly.
        let eased = 1.0 - (1.0 - progress).powi(3);
        let delta = self.to_row as f64 - self.from_row as f64;
        (self.from_row as f64 + delta * eased).round().max(0.0) as usize
    }

    pub(crate) fn current_row(&self, now: Instant) -> usize {
        self.row_at(now.saturating_duration_since(self.started_at))
    }

    pub(crate) fn is_finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started_at) >= self.duration
    }
}

impl TuiState {
    pub(crate) fn timeline_anchor(&self) -> Option<TimelineAnchor> {
        self.timeline_anchor
    }

    pub(crate) fn timeline_has_updates(&self) -> bool {
        self.timeline_has_updates
    }

    pub(crate) fn is_timeline_detached(&self) -> bool {
        self.timeline_anchor.is_some()
            || self.timeline_scroll_offset > 0
            || self.timeline_review_target.is_some()
    }

    /// Exits detached timeline review when active.
    /// Preserves `timeline_last_scroll` (and turn-scroll animations) when already following.
    pub(crate) fn follow_latest_if_detached(&mut self) {
        if self.is_timeline_detached() {
            self.follow_latest();
        }
    }

    /// Records recent user interaction to extend detached timeline review while a run is active.
    pub(crate) fn note_timeline_review_activity(&mut self) {
        if self.is_timeline_detached() {
            self.timeline_review_last_activity = Some(tokio::time::Instant::now());
        }
    }

    /// Returns to following the latest output once detached timeline review has
    /// remained idle for [`TIMELINE_REVIEW_IDLE_TIMEOUT`] during an active run.
    pub(crate) fn expire_idle_timeline_review(&mut self) -> bool {
        if !self.is_timeline_detached() {
            self.timeline_review_last_activity = None;
            return false;
        }
        if !self.is_active_run() {
            return false;
        }
        let now = tokio::time::Instant::now();
        if self.is_timeline_review_auto_follow_paused() {
            // Keep the deadline fresh while a modal, comment session, or text
            // selection holds focus so closing it never snaps the viewport away
            // immediately.
            self.timeline_review_last_activity = Some(now);
            return false;
        }
        let last_activity = *self.timeline_review_last_activity.get_or_insert(now);
        if now.saturating_duration_since(last_activity) >= TIMELINE_REVIEW_IDLE_TIMEOUT {
            self.follow_latest();
            return true;
        }
        false
    }

    fn is_timeline_review_auto_follow_paused(&self) -> bool {
        self.overlay().is_some() || self.text_selection().is_some() || self.is_commenting()
    }

    /// Records the actual viewport after layout, keeping subsequent updates anchored.
    pub(crate) fn record_timeline_viewport(&mut self, anchor: TimelineAnchor, offset: usize) {
        self.timeline_anchor = Some(anchor);
        self.timeline_scroll_offset = offset;
    }

    pub(crate) fn record_timeline_last_scroll(&mut self, scroll: usize) {
        self.timeline_last_scroll = Some(scroll);
    }

    pub(crate) fn timeline_scroll_animation_row(&self) -> Option<usize> {
        if !self.animations {
            return None;
        }
        let anim = self.timeline_scroll_anim?;
        let now = Instant::now();
        (!anim.is_finished(now)).then(|| anim.current_row(now))
    }

    pub(crate) fn has_active_timeline_scroll_animation(&self) -> bool {
        if !self.animations {
            return false;
        }
        self.pending_turn_scroll_animation
            || self
                .timeline_scroll_anim
                .is_some_and(|anim| !anim.is_finished(Instant::now()))
    }

    /// Advances or starts the turn-anchoring scroll glide while following the tail.
    pub(crate) fn sync_followed_timeline_scroll(&mut self, target_scroll: usize) {
        let now = Instant::now();
        let current_visual = self
            .timeline_scroll_anim
            .filter(|anim| !anim.is_finished(now))
            .map(|anim| anim.current_row(now))
            .or(self.timeline_last_scroll);

        if self.pending_turn_scroll_animation {
            self.pending_turn_scroll_animation = false;
            if self.animations
                && let Some(from_row) = current_visual
                && target_scroll > from_row.saturating_add(1)
            {
                self.timeline_scroll_anim =
                    Some(TimelineScrollAnimation::new(from_row, target_scroll, now));
                self.timeline_last_scroll = Some(from_row);
                return;
            }
        }

        if let Some(anim) = &mut self.timeline_scroll_anim {
            if anim.is_finished(now) || !self.animations {
                self.timeline_scroll_anim = None;
                self.timeline_last_scroll = Some(target_scroll);
            } else {
                // If streaming output grew past the anchored turn during the glide,
                // keep the target synchronized so the glide never undershoots.
                anim.to_row = target_scroll;
                self.timeline_last_scroll = Some(anim.current_row(now));
            }
        } else {
            self.timeline_last_scroll = Some(target_scroll);
        }
    }

    pub(super) fn clear_timeline_scroll_animation(&mut self) {
        self.timeline_scroll_anim = None;
        self.pending_turn_scroll_animation = false;
    }

    pub(super) fn note_timeline_update(&mut self) {
        if self.is_timeline_detached() {
            self.timeline_has_updates = true;
        }
    }

    pub(crate) fn push_timeline_item(&mut self, item: TimelineItem) {
        self.note_timeline_update();
        let version = self.alloc_timeline_version();
        self.timeline.push(item);
        self.timeline_versions.push(version);
    }

    pub(crate) fn append_assistant_delta(&mut self, index: Option<usize>, delta: &str) -> usize {
        self.note_timeline_update();
        if let Some(index) = index
            && let Some(TimelineItem::Assistant { text }) = self.timeline.get_mut(index)
        {
            text.push_str(delta);
            self.bump_timeline_version(index);
            index
        } else {
            let version = self.alloc_timeline_version();
            self.timeline.push(TimelineItem::Assistant {
                text: delta.to_owned(),
            });
            self.timeline_versions.push(version);
            self.timeline.len().saturating_sub(1)
        }
    }

    pub(crate) fn push_user_timeline_item(&mut self, text: String) {
        if self.animations && !self.is_timeline_detached() && self.timeline_last_scroll.is_some() {
            self.pending_turn_scroll_animation = true;
        }
        self.push_timeline_item(TimelineItem::User { text });
    }

    pub(crate) fn push_local_user_echo(&mut self, text: String) {
        self.pending_local_echoes.push(text.clone());
        self.push_user_timeline_item(text);
    }

    pub(crate) fn confirm_or_push_user_input(&mut self, text: String) {
        if let Some(index) = self
            .pending_local_echoes
            .iter()
            .position(|echo| echo == &text)
        {
            let _ = self.pending_local_echoes.remove(index);
            return;
        }
        self.push_user_timeline_item(text);
    }

    pub(crate) fn replace_timeline_item(&mut self, index: usize, item: TimelineItem) {
        self.note_timeline_update();
        if let Some(slot) = self.timeline.get_mut(index) {
            *slot = item;
            self.bump_timeline_version(index);
        }
    }

    /// Mutates one timeline item in place, bumping its cache version when changed.
    pub(crate) fn mutate_timeline_item(
        &mut self,
        index: usize,
        mutate: impl FnOnce(&mut TimelineItem) -> bool,
    ) {
        if self.timeline.get_mut(index).is_some_and(mutate) {
            self.note_timeline_update();
            self.bump_timeline_version(index);
        }
    }

    /// Removes a timeline item at `index` while keeping anchors and subagent indices aligned.
    pub(crate) fn remove_timeline_item(&mut self, index: usize) -> Option<TimelineItem> {
        if index >= self.timeline.len() {
            return None;
        }
        self.note_timeline_update();
        let removed = self.timeline.remove(index);
        self.timeline_versions.remove(index);
        if let Some(anchor) = &mut self.timeline_anchor {
            if anchor.item_index == index {
                self.timeline_anchor = None;
            } else if anchor.item_index > index {
                anchor.item_index -= 1;
            }
        }
        self.timeline_review_target = self
            .timeline_review_target
            .and_then(|target| target.adjust_after_remove(index));
        for subagent in &mut self.subagents {
            if let Some(sub_index) = subagent.timeline_index {
                if sub_index == index {
                    subagent.timeline_index = None;
                } else if sub_index > index {
                    subagent.timeline_index = Some(sub_index - 1);
                }
            }
        }
        self.stop_feedback.adjust_after_remove(index);
        self.handoff_distill.adjust_after_remove(index);
        if !self.is_timeline_detached() {
            self.timeline_review_last_activity = None;
        }
        Some(removed)
    }

    /// Removes an uncommitted streaming assistant item discarded for a model retry.
    pub(crate) fn discard_streaming_assistant(&mut self, index: usize) {
        if matches!(
            self.timeline.get(index),
            Some(TimelineItem::Assistant { .. })
        ) {
            let _ = self.remove_timeline_item(index);
        }
    }

    /// Appends reasoning text to the open thinking block, or starts one.
    pub(crate) fn append_reasoning_delta(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.note_timeline_update();
        if let Some(index) = self
            .timeline
            .iter()
            .rposition(|item| matches!(item, TimelineItem::Thinking { elapsed: None, .. }))
            && let Some(TimelineItem::Thinking { text, .. }) = self.timeline.get_mut(index)
        {
            text.push_str(delta);
            self.bump_timeline_version(index);
            return;
        }
        let version = self.alloc_timeline_version();
        self.timeline.push(TimelineItem::Thinking {
            text: delta.to_owned(),
            started_at: tokio::time::Instant::now(),
            elapsed: None,
            expanded: false,
        });
        self.timeline_versions.push(version);
    }

    /// Closes every open thinking block so timers and animations stop cleanly.
    pub(crate) fn finish_reasoning(&mut self) {
        let mut closed_any = false;
        for index in 0..self.timeline.len() {
            if let Some(TimelineItem::Thinking {
                started_at,
                elapsed,
                ..
            }) = self.timeline.get_mut(index)
                && elapsed.is_none()
            {
                *elapsed = Some(started_at.elapsed());
                self.bump_timeline_version(index);
                closed_any = true;
            }
        }
        if closed_any {
            self.note_timeline_update();
        }
    }

    /// Opens or closes a finished thinking block.
    pub(crate) fn toggle_thinking_expanded(&mut self, index: usize) {
        if let Some(TimelineItem::Thinking {
            expanded, elapsed, ..
        }) = self.timeline.get_mut(index)
            && elapsed.is_some()
        {
            *expanded = !*expanded;
            self.bump_timeline_version(index);
        }
    }

    /// Opens or closes a command/tool/batch/crew fold.
    pub(crate) fn toggle_command_expanded(&mut self, index: usize) {
        match self.timeline.get_mut(index) {
            Some(TimelineItem::Command {
                view: CommandView::Finished { expanded, .. } | CommandView::Running { expanded, .. },
            })
            | Some(TimelineItem::ToolRunning { expanded, .. })
            | Some(TimelineItem::Read { expanded, .. })
            | Some(TimelineItem::Expanded { expanded, .. })
            | Some(TimelineItem::Patch { expanded, .. }) => {
                *expanded = !*expanded;
                self.bump_timeline_version(index);
            }
            Some(TimelineItem::ToolBatch(batch)) if !batch.has_running() => {
                batch.collapsed = !batch.collapsed;
                batch.auto_collapse_disabled = true;
                self.bump_timeline_version(index);
            }
            Some(TimelineItem::SubagentCrew(crew)) => {
                crew.collapsed = !crew.collapsed;
                self.bump_timeline_version(index);
            }
            _ => {}
        }
    }

    /// Appends live stdout/stderr to a running command (standalone or inside a `ToolBatch`).
    pub(crate) fn append_running_command_output(
        &mut self,
        index: usize,
        child_index: Option<usize>,
        delta: &str,
    ) {
        if delta.is_empty() {
            return;
        }
        let target = match (self.timeline.get_mut(index), child_index) {
            (Some(TimelineItem::ToolBatch(batch)), Some(ci)) => {
                batch.children.get_mut(ci).map(|c| &mut c.item)
            }
            (slot, None) => slot,
            _ => None,
        };
        if let Some(TimelineItem::Command {
            view: CommandView::Running { live_preview, .. },
        }) = target
        {
            live_preview.append(delta);
            self.bump_timeline_version(index);
        }
    }

    /// Returns `(timeline_index, child_index)` for every finished command,
    /// including `run_process` calls nested inside `TimelineItem::ToolBatch`.
    pub(crate) fn finished_command_locations(&self) -> Vec<(usize, Option<usize>)> {
        let is_done = |item: &TimelineItem| {
            matches!(
                item,
                TimelineItem::Command {
                    view: CommandView::Finished { .. }
                }
            )
        };
        let mut out = Vec::new();
        for (index, item) in self.timeline.iter().enumerate() {
            if is_done(item) {
                out.push((index, None));
            } else if let TimelineItem::ToolBatch(batch) = item {
                out.extend(
                    batch
                        .children
                        .iter()
                        .enumerate()
                        .filter_map(|(ci, c)| is_done(&c.item).then_some((index, Some(ci)))),
                );
            }
        }
        out
    }

    /// Resolves a `CommandView` from a `(timeline_index, child_index)` location.
    pub(crate) fn command_view_at(
        &self,
        (index, child): (usize, Option<usize>),
    ) -> Option<&CommandView> {
        let item = match (self.timeline.get(index), child) {
            (Some(TimelineItem::ToolBatch(b)), Some(ci)) => b.children.get(ci).map(|c| &c.item),
            (slot, None) => slot,
            _ => None,
        };
        match item {
            Some(TimelineItem::Command { view }) => Some(view),
            _ => None,
        }
    }

    pub(crate) fn is_running_user_shell(&self) -> bool {
        self.running_user_shell.is_some()
    }

    fn user_shell_timeline_index(&self, id: UserShellId) -> Option<usize> {
        self.timeline
            .iter()
            .rposition(|item| item.user_shell_id() == Some(id))
    }

    /// Starts tracking a foreground user `!` shell command on the timeline (expanded by default).
    pub(crate) fn start_user_shell(&mut self, id: UserShellId, command: &str) {
        self.running_user_shell = Some(id);
        self.push_timeline_item(TimelineItem::Command {
            view: CommandView::Running {
                detail: command.to_owned(),
                started_at: tokio::time::Instant::now(),
                live_preview: LiveCommandOutput::default(),
                expanded: true,
                user_shell: Some(UserShellRunning::new(id)),
            },
        });
    }

    /// Appends live output to the running `!` card located by opaque [`UserShellId`].
    pub(crate) fn append_user_shell_output(
        &mut self,
        id: UserShellId,
        stream: ToolOutputStream,
        delta: &str,
    ) -> bool {
        let Some(index) = (!delta.is_empty())
            .then(|| self.user_shell_timeline_index(id))
            .flatten()
        else {
            return false;
        };
        if let Some(TimelineItem::Command {
            view:
                CommandView::Running {
                    live_preview,
                    user_shell: Some(live),
                    ..
                },
        }) = self.timeline.get_mut(index)
        {
            live.append(stream, delta);
            live_preview.append(delta);
            self.note_timeline_update();
            self.bump_timeline_version(index);
            return true;
        }
        false
    }

    /// Finalizes a running `!` command, preserving partial live output on cancel and staging in Dock.
    pub(crate) fn finish_user_shell(
        &mut self,
        id: UserShellId,
        result: Result<LocalShellCapture, String>,
    ) {
        if self.running_user_shell == Some(id) {
            self.running_user_shell = None;
        }
        let running_index = self.user_shell_timeline_index(id);
        let Ok(mut capture) = result else {
            if let Some(index) = running_index {
                let _ = self.remove_timeline_item(index);
            }
            self.push_timeline_item(TimelineItem::Diagnostic {
                title: "Shell".to_owned(),
                body: result.unwrap_err(),
            });
            return;
        };
        let mut was_expanded = true;
        if let Some(index) = running_index
            && let Some(TimelineItem::Command {
                view:
                    CommandView::Running {
                        expanded,
                        user_shell: Some(live),
                        ..
                    },
            }) = self.timeline.get(index)
        {
            was_expanded = *expanded;
            live.apply_to_cancelled(&mut capture);
        }
        let should_stage =
            !capture.cancelled || !capture.stdout.is_empty() || !capture.stderr.is_empty();
        let context_state = if should_stage {
            UserShellContextState::Staged
        } else {
            UserShellContextState::Local
        };
        let capture = Arc::new(capture);
        if should_stage {
            self.stage_user_shell(StagedUserShell::from_capture(&capture));
        }
        let finished = TimelineItem::Command {
            view: CommandView::Finished {
                detail: capture.command.clone(),
                exit_code: capture.exit_code.map(i64::from),
                failure: capture.cancelled.then_some(CommandFailure::Cancelled),
                preview: ToolOutputPreview::new(
                    capture.stdout.lines().chain(capture.stderr.lines()),
                    capture.stdout_truncated || capture.stderr_truncated,
                ),
                command: capture.command.clone(),
                cwd: capture.cwd.clone(),
                source: CommandOutputSource::LocalCaptured(Arc::clone(&capture)),
                elapsed: Some(Duration::from_millis(capture.elapsed_ms)),
                expanded: was_expanded,
                user_shell_state: Some(context_state),
            },
        };
        match running_index {
            Some(index) => self.replace_timeline_item(index, finished),
            None => self.push_timeline_item(finished),
        }
    }

    pub(crate) fn find_user_shell_capture(
        &self,
        id: UserShellId,
    ) -> Option<Arc<LocalShellCapture>> {
        let index = self.user_shell_timeline_index(id)?;
        match self.timeline.get(index) {
            Some(TimelineItem::Command { view }) => view.local_capture().cloned(),
            _ => None,
        }
    }

    pub(crate) fn set_user_shell_card_state(
        &mut self,
        id: UserShellId,
        next: UserShellContextState,
    ) -> bool {
        let Some(index) = self.user_shell_timeline_index(id) else {
            return false;
        };
        if let Some(TimelineItem::Command { view }) = self.timeline.get_mut(index)
            && view.set_user_shell_state(next)
        {
            self.bump_timeline_version(index);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_scroll_animation_glides_monotonically_with_ease_out() {
        let anim = TimelineScrollAnimation::new(10, 40, Instant::now());
        let r0 = anim.row_at(Duration::ZERO);
        let r1 = anim.row_at(Duration::from_millis(55));
        let r2 = anim.row_at(Duration::from_millis(110));
        let r3 = anim.row_at(Duration::from_millis(165));
        let r4 = anim.row_at(TURN_SCROLL_ANIMATION_DURATION);

        assert_eq!(r0, 10);
        assert!(r0 < r1 && r1 < r2 && r2 < r3 && r3 <= r4);
        assert_eq!(r4, 40);
        // Ease-out covers more than half the distance in the first half of the duration.
        assert!(r2 > 25, "expected ease-out midpoint > 25, got {r2}");
    }

    fn detached_state() -> TuiState {
        let mut state = TuiState::new(
            "/repo".into(),
            "gpt-test".into(),
            crate::tui::keymap::Keymap::default(),
            crate::tui::theme::TuiTheme::default(),
        );
        state.push_timeline_item(crate::tui::state::TimelineItem::User {
            text: "question".into(),
        });
        state.push_timeline_item(crate::tui::state::TimelineItem::Assistant {
            text: "answer".into(),
        });
        state.scroll_timeline_up_by(10);
        state
    }

    #[tokio::test(start_paused = true)]
    async fn idle_review_auto_follows_after_timeout_only_while_run_is_active() {
        let mut state = detached_state();

        // Idle sessions remain detached indefinitely.
        tokio::time::advance(Duration::from_secs(600)).await;
        assert!(!state.expire_idle_timeline_review());
        assert!(state.is_timeline_detached());

        // Starting an active run grants a fresh timeout window from run start.
        state.set_run_state(merry::events::AgentRunState::RunningModel);
        tokio::time::advance(TIMELINE_REVIEW_IDLE_TIMEOUT - Duration::from_millis(1)).await;
        assert!(!state.expire_idle_timeline_review());
        assert!(state.is_timeline_detached());

        // User activity extends the timeout window.
        state.note_timeline_review_activity();
        tokio::time::advance(TIMELINE_REVIEW_IDLE_TIMEOUT - Duration::from_millis(1)).await;
        assert!(!state.expire_idle_timeline_review());
        assert!(state.is_timeline_detached());

        // Reaching the timeout without activity exits detached review and follows latest.
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(state.expire_idle_timeline_review());
        assert!(!state.is_timeline_detached());
        assert_eq!(state.timeline_scroll_offset(), 0);
        assert_eq!(state.timeline_review_user_index(), None);
        assert_eq!(state.timeline_anchor(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_review_auto_follow_pauses_during_overlays_and_comment_mode() {
        let mut state = detached_state();
        state.set_run_state(merry::events::AgentRunState::RunningTool);

        // Opening an overlay pauses auto-follow and refreshes the deadline.
        state.open_command_palette();
        tokio::time::advance(TIMELINE_REVIEW_IDLE_TIMEOUT + Duration::from_secs(15)).await;
        assert!(!state.expire_idle_timeline_review());
        assert!(state.is_timeline_detached());

        // Closing the overlay grants a fresh window before expiring.
        state.close_overlay();
        tokio::time::advance(TIMELINE_REVIEW_IDLE_TIMEOUT - Duration::from_millis(1)).await;
        assert!(!state.expire_idle_timeline_review());
        assert!(state.is_timeline_detached());

        // Entering comment mode also pauses auto-follow until exited.
        state.toggle_comment_mode();
        tokio::time::advance(TIMELINE_REVIEW_IDLE_TIMEOUT + Duration::from_secs(10)).await;
        assert!(!state.expire_idle_timeline_review());
        assert!(state.is_timeline_detached());

        state.toggle_comment_mode();
        tokio::time::advance(TIMELINE_REVIEW_IDLE_TIMEOUT).await;
        assert!(state.expire_idle_timeline_review());
        assert!(!state.is_timeline_detached());
    }
}
