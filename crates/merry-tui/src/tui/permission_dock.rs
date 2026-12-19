//! Dedicated-slot approval dock state machine (`Docked | FullScreen | MinimizedPeek`).

use super::{input::TextInput, modal_frame::ScrollLimit};
use crate::permission_prompt::{
    PermissionOptionAction, PermissionReviewView, sanitize_tui_user_note,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Visual presentation mode of the dedicated permission approval dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionDockMode {
    /// Elastic bottom dock anchored above the status bar with live scrollable timeline above.
    Docked,
    /// Full-viewport command/details inspection mode (toggled via `f` / `[Full]`).
    FullScreen,
    /// Single-row high-visibility banner replacing Composer while user inspects Timeline or modals.
    MinimizedPeek,
}

/// Result of handling a keyboard event while the approval dock is expanded (`Docked | FullScreen`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermissionDockKeyResult {
    Consumed,
    Submit {
        approval_id: String,
        action: PermissionOptionAction,
        note: Option<String>,
    },
}

/// Active permission review state owned in `TuiState.permission_dock` (never inside `OverlayState.stack`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionDockState {
    view: PermissionReviewView,
    mode: PermissionDockMode,
    selected_option: usize,
    note_input: TextInput,
    note_focused: bool,
    command_scroll: usize,
    command_max_scroll: ScrollLimit,
    submitting_approval_id: Option<String>,
}

impl PermissionDockState {
    pub(crate) fn from_view(view: PermissionReviewView) -> Self {
        let selected_option = view.default_option_index();
        Self {
            view,
            mode: PermissionDockMode::Docked,
            selected_option,
            note_input: TextInput::default(),
            note_focused: false,
            command_scroll: 0,
            command_max_scroll: ScrollLimit::new(0),
            submitting_approval_id: None,
        }
    }

    /// Refreshes the dock with an updated or next FIFO view.
    ///
    /// - Same `approval_id`: silently refreshes `view` (e.g. `queue_previews` / `queue_total`)
    ///   without disturbing `mode`, selection, note, scroll, or in-flight submission lock.
    /// - New `approval_id` (`1/3 -> 2/3`): resets all per-item UI state (`selected_option`,
    ///   `note`, `note_focused`, `command_scroll`, `submitting_approval_id`, `FullScreen -> Docked`),
    ///   keeping `MinimizedPeek` minimized silently if the user had minimized the dock.
    pub(crate) fn update_view(&mut self, next: PermissionReviewView) {
        if self.view.approval_id == next.approval_id {
            let max_idx = next.options.len().saturating_sub(1);
            self.selected_option = self.selected_option.min(max_idx);
            self.view = next;
            return;
        }
        self.selected_option = next.default_option_index();
        self.note_input.clear();
        self.note_focused = false;
        self.command_scroll = 0;
        self.command_max_scroll.set(0);
        self.submitting_approval_id = None;
        self.mode = match self.mode {
            PermissionDockMode::MinimizedPeek => PermissionDockMode::MinimizedPeek,
            PermissionDockMode::Docked | PermissionDockMode::FullScreen => {
                PermissionDockMode::Docked
            }
        };
        self.view = next;
    }

    pub(crate) fn approval_id(&self) -> &str {
        &self.view.approval_id
    }

    pub(crate) fn view(&self) -> &PermissionReviewView {
        &self.view
    }

    pub(crate) const fn mode(&self) -> PermissionDockMode {
        self.mode
    }

    pub(crate) fn expand(&mut self) {
        self.mode = PermissionDockMode::Docked;
    }

    pub(crate) fn minimize(&mut self) {
        self.mode = PermissionDockMode::MinimizedPeek;
        self.note_focused = false;
    }

    pub(crate) fn toggle_fullscreen(&mut self) {
        self.mode = match self.mode {
            PermissionDockMode::FullScreen => PermissionDockMode::Docked,
            PermissionDockMode::Docked | PermissionDockMode::MinimizedPeek => {
                PermissionDockMode::FullScreen
            }
        };
        self.command_scroll = 0;
    }

    pub(crate) const fn selected_option(&self) -> usize {
        self.selected_option
    }

    pub(crate) fn selected_action(&self) -> PermissionOptionAction {
        self.view
            .options
            .get(self.selected_option)
            .map_or(PermissionOptionAction::Deny, |o| o.action)
    }

    pub(crate) fn select_option(&mut self, index: usize) {
        if index < self.view.options.len() {
            self.selected_option = index;
        }
    }

    pub(crate) const fn is_note_focused(&self) -> bool {
        self.note_focused
    }

    pub(crate) fn set_note_focused(&mut self, focused: bool) {
        self.note_focused = focused;
    }

    pub(crate) fn note_text(&self) -> &str {
        self.note_input.text()
    }

    pub(crate) fn note_viewport(&self, max_width: usize) -> (String, usize) {
        let vp = self.note_input.viewport_single_line(max_width.max(1));
        (vp.text, vp.cursor_column)
    }

    pub(crate) fn trimmed_note(&self) -> Option<String> {
        sanitize_tui_user_note(self.note_input.text())
    }

    pub(crate) const fn command_scroll(&self) -> usize {
        self.command_scroll
    }

    pub(crate) fn set_command_max_scroll(&self, max_scroll: usize) {
        self.command_max_scroll.set(max_scroll);
    }

    pub(crate) fn scroll_command_up(&mut self, lines: usize) {
        let cap = self.command_max_scroll.get();
        self.command_scroll = self.command_scroll.min(cap).saturating_sub(lines.max(1));
    }

    pub(crate) fn scroll_command_down(&mut self, lines: usize) {
        let cap = self.command_max_scroll.get();
        self.command_scroll = self.command_scroll.saturating_add(lines.max(1)).min(cap);
    }

    /// True iff a submission for the currently displayed `approval_id` is in flight.
    /// Exact ID matching auto-invalidates the lock if the front item is pruned mid-`.await`.
    pub(crate) fn is_submitting(&self) -> bool {
        self.submitting_approval_id.as_deref() == Some(self.view.approval_id.as_str())
    }

    pub(crate) fn clear_submitting(&mut self) {
        self.submitting_approval_id = None;
    }

    pub(crate) fn begin_submit(
        &mut self,
    ) -> Option<(String, PermissionOptionAction, Option<String>)> {
        if self.is_submitting() {
            return None;
        }
        let approval_id = self.approval_id().to_owned();
        self.submitting_approval_id = Some(approval_id.clone());
        Some((approval_id, self.selected_action(), self.trimmed_note()))
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        if self.mode == PermissionDockMode::MinimizedPeek || !self.note_focused {
            return;
        }
        let single_line = crate::text::single_line_paste_collapsed(text);
        self.note_input.insert_str(&single_line);
    }

    fn submit_selected(&mut self) -> PermissionDockKeyResult {
        match self.begin_submit() {
            Some((approval_id, action, note)) => PermissionDockKeyResult::Submit {
                approval_id,
                action,
                note,
            },
            None => PermissionDockKeyResult::Consumed,
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> PermissionDockKeyResult {
        let plain_key = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);

        if self.note_focused {
            return match key.code {
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Esc => {
                    self.note_focused = false;
                    PermissionDockKeyResult::Consumed
                }
                KeyCode::Enter if plain_key => self.submit_selected(),
                KeyCode::Up | KeyCode::Down => PermissionDockKeyResult::Consumed,
                _ => {
                    self.note_input.handle_key(key);
                    PermissionDockKeyResult::Consumed
                }
            };
        }

        let option_count = self.view.options.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if plain_key => {
                self.selected_option = self.selected_option.saturating_sub(1);
                PermissionDockKeyResult::Consumed
            }
            KeyCode::Down | KeyCode::Char('j') if plain_key => {
                if option_count > 0 {
                    self.selected_option = (self.selected_option + 1).min(option_count - 1);
                }
                PermissionDockKeyResult::Consumed
            }
            KeyCode::Char(digit @ '1'..='9') if plain_key => {
                let index = usize::from(digit as u8 - b'1');
                if index < option_count {
                    self.selected_option = index;
                }
                PermissionDockKeyResult::Consumed
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('n' | 'N') if plain_key => {
                self.note_focused = true;
                PermissionDockKeyResult::Consumed
            }
            KeyCode::Char('f' | 'F' | 'v' | 'V') if plain_key => {
                self.toggle_fullscreen();
                PermissionDockKeyResult::Consumed
            }
            KeyCode::PageUp if plain_key => {
                self.scroll_command_up(5);
                PermissionDockKeyResult::Consumed
            }
            KeyCode::PageDown if plain_key => {
                self.scroll_command_down(5);
                PermissionDockKeyResult::Consumed
            }
            KeyCode::Enter if plain_key => self.submit_selected(),
            KeyCode::Esc if plain_key => {
                self.minimize();
                PermissionDockKeyResult::Consumed
            }
            _ => PermissionDockKeyResult::Consumed,
        }
    }
}
