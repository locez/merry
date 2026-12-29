//! Composer text input, completion menu, and input history helpers for [`TuiState`].

use super::{TimelineItem, TuiState};
#[cfg(test)]
use crate::tui::input::TextInput;
use crate::tui::{
    completion::{CompletionMenu, CompletionSources},
    input::{DraftImage, TuiSubmission},
    user_shell::UserShellId,
};
use merry::events::SkillMetadata;

impl TuiState {
    #[cfg(test)]
    pub(crate) fn input_mut(&mut self) -> &mut TextInput {
        &mut self.input
    }

    pub(crate) fn set_completion_skills(&mut self, skills: Vec<SkillMetadata>) {
        self.completion_sources = CompletionSources::new(self.workspace_root.clone(), skills);
        self.ensure_welcome_tip();
        self.refresh_completion_menu(false);
    }

    pub(crate) fn warm_completion_paths_in_background(&self, tasks: &mut tokio::task::JoinSet<()>) {
        self.completion_sources.warm_in_background(tasks);
    }

    pub(crate) fn poll_completion_refresh(&self, tasks: &mut tokio::task::JoinSet<()>) {
        self.completion_sources.poll_pending_refresh(tasks);
    }

    #[cfg(test)]
    pub(crate) fn input_text(&self) -> &str {
        self.input.text()
    }

    pub(crate) fn plain_input_text(&self) -> Option<&str> {
        self.input.plain_text()
    }

    pub(crate) fn clear_input(&mut self) {
        self.input.clear();
        self.shell_mode = false;
        self.completion_menu = None;
        self.pending_empty_input_quit = false;
    }

    pub(crate) const fn is_shell_mode(&self) -> bool {
        self.shell_mode
    }

    pub(crate) fn enter_shell_mode(&mut self) {
        self.shell_mode = true;
        self.completion_menu = None;
        self.pending_empty_input_quit = false;
    }

    pub(crate) fn exit_shell_mode(&mut self) -> bool {
        if !std::mem::replace(&mut self.shell_mode, false) {
            return false;
        }
        self.pending_empty_input_quit = false;
        self.refresh_completion_menu(false);
        true
    }

    pub(crate) fn restore_shell_draft(&mut self, command: String) {
        if self.input.text().is_empty() {
            self.input.replace_text(command);
        }
        self.enter_shell_mode();
    }

    pub(crate) fn pending_user_shell_command(&self) -> Option<String> {
        if self.is_editing_pending()
            || self.is_commenting()
            || self.input.contains_image()
            || self.input.contains_shell_output()
        {
            return None;
        }
        let history = self.input.history_text();
        if self.shell_mode {
            Some(history)
        } else {
            history.strip_prefix('!').map(str::to_owned)
        }
    }

    /// Inserts an atomic `[! cmd]` shell output chip at the composer cursor.
    pub(crate) fn insert_shell_quote(&mut self, id: UserShellId) -> bool {
        let Some(capture) = self.find_user_shell_capture(id) else {
            return false;
        };
        self.shell_mode = false;
        self.unfocus_pending_dock();
        self.pending_empty_input_quit = false;
        if self.input.text()[..self.input.cursor_byte_index()]
            .chars()
            .next_back()
            .is_some_and(|ch| !ch.is_whitespace())
        {
            self.input.insert_char(' ');
        }
        self.input
            .insert_shell_output(id, capture.short_label(), capture.render_model_context());
        self.input.insert_char(' ');
        self.refresh_completion_menu(false);
        true
    }

    pub(super) fn sync_shell_mode_from_recalled_input(&mut self) {
        if !self.is_editing_pending()
            && !self.is_commenting()
            && let Some(rest) = self
                .input
                .plain_text()
                .and_then(|t| t.strip_prefix('!'))
                .map(str::to_owned)
        {
            self.input.replace_text(rest);
            self.shell_mode = true;
        } else {
            self.shell_mode = false;
        }
    }

    /// Inserts `$<skill-name> ` at the cursor without expanding `SKILL.md`,
    /// preserving any existing draft text and keeping the completion menu closed.
    pub(crate) fn insert_skill_token(&mut self, name: &str) {
        let cursor = self.input.cursor_byte_index();
        let needs_leading_space = self.input.text()[..cursor]
            .chars()
            .last()
            .is_some_and(|ch| !ch.is_whitespace());
        let token = if needs_leading_space {
            format!(" ${name} ")
        } else {
            format!("${name} ")
        };
        self.input.insert_str(&token);
        self.completion_menu = None;
        self.pending_empty_input_quit = false;
    }

    #[cfg(test)]
    pub(crate) fn has_input_selection(&self) -> bool {
        self.input.has_selection()
    }

    pub(crate) fn selected_input_text(&self) -> Option<String> {
        self.input.selected_text()
    }

    pub(crate) fn clear_input_selection(&mut self) -> bool {
        self.input.clear_selection()
    }

    pub(crate) fn cut_input_selection(&mut self) -> Option<String> {
        let cut = self.input.cut_selection()?;
        self.pending_empty_input_quit = false;
        self.refresh_completion_menu(true);
        Some(cut)
    }

    pub(crate) fn is_composer_mouse_selecting(&self) -> bool {
        self.composer_mouse_selecting
    }

    pub(crate) fn set_composer_mouse_selecting(&mut self, active: bool) {
        self.composer_mouse_selecting = active;
    }

    pub(crate) fn click_input_at(
        &mut self,
        max_width: usize,
        max_rows: usize,
        visual_row: usize,
        visual_column: usize,
        extend_selection: bool,
    ) {
        self.pending_empty_input_quit = false;
        if let Some(search) = self.history_search.as_mut() {
            search.query_input_mut().move_to_viewport_position(
                max_width,
                max_rows,
                visual_row,
                visual_column,
                extend_selection,
            );
            return;
        }
        self.input.move_to_viewport_position(
            max_width,
            max_rows,
            visual_row,
            visual_column,
            extend_selection,
        );
        self.refresh_completion_menu(true);
    }

    pub(crate) fn input_viewport_rows(
        &self,
        max_width: usize,
        max_rows: usize,
    ) -> crate::tui::input::TextInputViewport {
        self.input.viewport_rows(max_width, max_rows)
    }

    pub(crate) fn take_input_for_submit(&mut self) -> Option<TuiSubmission> {
        self.completion_menu = None;
        self.pending_empty_input_quit = false;
        let quoted_ids = self.input.shell_output_ids();
        let prefix_blocks: Vec<String> = self
            .staged_user_shells
            .iter()
            .filter(|c| !quoted_ids.contains(&c.id))
            .map(|c| c.render_model_context())
            .collect();
        let prefix_refs: Vec<&str> = prefix_blocks.iter().map(String::as_str).collect();
        match self.input.take_submission(&prefix_refs) {
            Ok(Some(submission)) => {
                let mut sent_ids: Vec<_> =
                    self.staged_user_shells.drain(..).map(|c| c.id).collect();
                sent_ids.extend(quoted_ids);
                self.shell_mode = false;
                self.mark_user_shells_sent(&sent_ids);
                Some(submission)
            }
            Ok(None) => None,
            Err(error) => {
                self.push_timeline_item(TimelineItem::Diagnostic {
                    title: "user_input".to_owned(),
                    body: error.to_string(),
                });
                None
            }
        }
    }

    pub(crate) fn previous_input_history(&mut self) {
        self.pending_empty_input_quit = false;
        let prefix = if self.shell_mode { "!" } else { "" };
        if self.input_history.previous(&mut self.input, prefix) {
            self.sync_shell_mode_from_recalled_input();
        }
        self.refresh_completion_menu(false);
    }

    pub(crate) fn next_input_history(&mut self) {
        self.pending_empty_input_quit = false;
        if self.input_history.next(&mut self.input) {
            self.sync_shell_mode_from_recalled_input();
        }
        self.refresh_completion_menu(false);
    }

    pub(crate) fn set_input_history(&mut self, entries: Vec<String>) {
        self.input_history.replace_entries(entries);
    }

    pub(crate) fn record_input_history(&mut self, text: &str) {
        self.input_history.record(text);
    }

    #[cfg(test)]
    pub(crate) fn input_history_entries(&self) -> &[String] {
        self.input_history.entries()
    }

    pub(crate) fn handle_input_key(&mut self, key: crossterm::event::KeyEvent) {
        self.pending_empty_input_quit = false;
        self.input.handle_key(key);
        self.refresh_completion_menu(true);
    }

    pub(crate) fn set_composer_columns(&mut self, columns: usize) {
        self.composer_columns = columns;
    }

    /// Moves within the draft. False means the caret is already on the first or last visual row.
    pub(crate) fn move_input_line(&mut self, forward: bool) -> bool {
        let width = if self.composer_columns == 0 {
            10_000
        } else {
            self.composer_columns
        };
        let moved = self
            .input
            .move_vertical(if forward { 1 } else { -1 }, width);
        if moved {
            self.pending_empty_input_quit = false;
            self.refresh_completion_menu(true);
        }
        moved
    }

    /// Moves vertically while starting or extending a composer selection.
    pub(crate) fn select_input_line(&mut self, forward: bool) {
        let width = if self.composer_columns == 0 {
            10_000
        } else {
            self.composer_columns
        };
        let _ = self
            .input
            .move_vertical_with_selection(if forward { 1 } else { -1 }, width, true);
        self.pending_empty_input_quit = false;
        self.refresh_completion_menu(true);
    }

    #[cfg(test)]
    pub(crate) fn insert_input_str(&mut self, text: &str) {
        self.pending_empty_input_quit = false;
        self.input.insert_str(text);
        self.refresh_completion_menu(true);
    }

    pub(crate) fn insert_input_paste(&mut self, text: &str) {
        self.pending_empty_input_quit = false;
        let replaces_all = self.input.text().is_empty()
            || self.input.selection_range() == Some(0..self.input.text().len());
        if !self.shell_mode && !self.is_editing_pending() && !self.is_commenting() && replaces_all {
            let normalized = crate::text::normalize_line_endings(text);
            if let Some(rest) = normalized.strip_prefix('!') {
                self.shell_mode = true;
                self.input.insert_paste(rest);
                self.refresh_completion_menu(false);
                return;
            }
        }
        self.input.insert_paste(text);
        self.refresh_completion_menu(false);
    }

    pub(crate) const fn input_draft_generation(&self) -> u64 {
        self.input.draft_generation()
    }

    pub(crate) fn input_image_count(&self) -> usize {
        self.input.image_count()
    }

    pub(crate) fn insert_input_image(
        &mut self,
        image: DraftImage,
    ) -> Result<(), merry::coding::RuntimeError> {
        self.pending_empty_input_quit = false;
        self.shell_mode = false;
        self.input.insert_image(image)?;
        self.refresh_completion_menu(false);
        Ok(())
    }

    pub(crate) fn insert_input_newline(&mut self) {
        self.pending_empty_input_quit = false;
        self.input.insert_newline();
        self.close_completion_menu();
    }

    pub(crate) fn completion_menu(&self) -> Option<&CompletionMenu> {
        self.completion_menu.as_ref()
    }

    pub(crate) fn close_completion_menu(&mut self) {
        self.completion_menu = None;
    }

    pub(crate) fn select_next_completion(&mut self) -> bool {
        let Some(menu) = self.completion_menu.as_mut() else {
            return false;
        };
        menu.select_next();
        true
    }

    pub(crate) fn select_previous_completion(&mut self) -> bool {
        let Some(menu) = self.completion_menu.as_mut() else {
            return false;
        };
        menu.select_previous();
        true
    }

    pub(crate) fn select_completion(&mut self, index: usize) -> bool {
        self.completion_menu
            .as_mut()
            .is_some_and(|menu| menu.select_index(index))
    }

    pub(crate) fn accept_completion(&mut self) -> bool {
        let Some(menu) = self.completion_menu.take() else {
            return false;
        };
        let Some(replacement) = menu.replacement_text() else {
            return false;
        };
        self.pending_empty_input_quit = false;
        self.input
            .replace_range(menu.replacement_range(), &replacement);
        if menu.is_shell_path() {
            if replacement.ends_with('/') {
                let atoms = self.input.atom_ranges();
                self.completion_menu = self.completion_sources.menu_for_shell_input(
                    self.input.text(),
                    self.input.cursor_byte_index(),
                    &atoms,
                    None,
                    true,
                );
            }
        } else if !menu.is_slash() {
            self.refresh_completion_menu(false);
        }
        true
    }

    pub(crate) fn trigger_shell_path_completion(&mut self) -> bool {
        if !self.shell_mode {
            return false;
        }
        let atoms = self.input.atom_ranges();
        let Some(menu) = self.completion_sources.menu_for_shell_input(
            self.input.text(),
            self.input.cursor_byte_index(),
            &atoms,
            self.completion_menu.as_ref(),
            true,
        ) else {
            return false;
        };
        let single = menu.items().len() == 1;
        self.completion_menu = Some(menu);
        if single {
            self.accept_completion();
        }
        true
    }

    pub(super) fn refresh_completion_menu(&mut self, allow_shell_popup: bool) {
        if self.shell_mode {
            if !allow_shell_popup {
                self.completion_menu = None;
                return;
            }
            let atoms = self.input.atom_ranges();
            self.completion_menu = self.completion_sources.menu_for_shell_input(
                self.input.text(),
                self.input.cursor_byte_index(),
                &atoms,
                self.completion_menu.as_ref(),
                false,
            );
            return;
        }
        let menu = self.completion_sources.menu_for_input(
            self.input.text(),
            self.input.cursor_byte_index(),
            self.completion_menu.as_ref(),
        );
        self.completion_menu =
            menu.filter(|menu| !menu.is_slash() || self.input.plain_text().is_some());
    }
}
