use crate::tui::{
    controller::ControllerEffect,
    overlay::{Overlay, OverlayKeyResult},
    process_output::CapturedStream,
    state::{CommandView, TuiState},
    user_shell::{CommandOutputSource, LocalShellCapture, UserShellContextState, UserShellId},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::ToolCallId;

pub(crate) use crate::tui::process_output::CapturedOutput;
pub(crate) use layout::{details_pointer, handle_mouse_scroll, prepare_viewport};
pub(crate) use render::render_details;

pub(crate) mod ansi;
mod highlight;
mod layout;
mod render;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandNavigation {
    Latest,
    Previous,
    Next,
    Index(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamPane {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DetailsOutput {
    Loading,
    Ready(CapturedOutput),
    Failed(String),
}

/// Where the open command sits in the live finished-command list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HistoryPlace {
    /// 0-based index. Absent when this command is no longer finished.
    index: Option<usize>,
    total: usize,
}

pub(super) type CommandLocation = (usize, Option<usize>);

impl HistoryPlace {
    pub(super) fn from_indices(indices: &[CommandLocation], location: CommandLocation) -> Self {
        Self {
            index: indices.iter().position(|entry| *entry == location),
            total: indices.len(),
        }
    }

    pub(super) fn resolve(state: &TuiState, location: CommandLocation) -> Self {
        Self::from_indices(&finished_command_indices(state), location)
    }

    pub(super) fn show_navigation(self) -> bool {
        self.total > 1
    }

    pub(super) fn has_previous(self) -> bool {
        self.index.is_some_and(|index| index > 0)
    }

    pub(super) fn has_next(self) -> bool {
        self.index.is_some_and(|index| index + 1 < self.total)
    }

    /// Centers the history rail. A missing command does not claim the last row.
    pub(super) fn rail_index(self) -> Option<usize> {
        self.index
    }

    pub(super) fn label(self) -> String {
        match self.index {
            Some(index) => format!("{}/{}", index + 1, self.total),
            None => format!("?/{}", self.total),
        }
    }
}

/// An on-demand view of one completed command, backed by its runtime tool output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandDetails {
    timeline_index: CommandLocation,
    view: CommandView,
    output: DetailsOutput,
    stdout_scroll: usize,
    stderr_scroll: usize,
    active_pane: StreamPane,
    feedback: Option<String>,
    layout: Option<layout::DetailsLayout>,
    compact: bool,
    has_multiple: bool,
    compact_list_open: bool,
}

impl CommandDetails {
    fn new(timeline_index: CommandLocation, view: CommandView) -> Self {
        Self {
            timeline_index,
            view,
            output: DetailsOutput::Loading,
            stdout_scroll: 0,
            stderr_scroll: 0,
            active_pane: StreamPane::Stdout,
            feedback: None,
            layout: None,
            compact: false,
            has_multiple: false,
            compact_list_open: false,
        }
    }

    pub(crate) fn set_compact(&mut self, compact: bool, has_multiple: bool) {
        self.compact = compact;
        self.has_multiple = has_multiple;
        if !compact || !has_multiple {
            self.compact_list_open = false;
        }
    }

    pub(crate) fn open_compact_list(&mut self) {
        if self.compact && self.has_multiple {
            self.compact_list_open = true;
        }
    }

    pub(crate) const fn is_compact_list_open(&self) -> bool {
        self.compact && self.has_multiple && self.compact_list_open
    }

    pub(crate) fn call_id(&self) -> Option<&ToolCallId> {
        match &self.view {
            CommandView::Finished {
                source: CommandOutputSource::RuntimeToolCall(call_id),
                ..
            } => Some(call_id),
            _ => None,
        }
    }

    pub(crate) fn set_user_shell_state(&mut self, next: UserShellContextState) {
        if self.view.set_user_shell_state(next) {
            self.layout = None;
        }
    }

    pub(crate) fn set_feedback(&mut self, feedback: String) {
        self.feedback = Some(feedback);
    }

    pub(crate) fn focus_pane(&mut self, pane: StreamPane) {
        self.active_pane = pane;
    }

    fn has_split_streams(&self) -> bool {
        matches!(
            &self.output,
            DetailsOutput::Ready(CapturedOutput::Process { stdout, stderr })
                if stream_has_body(stdout) && stream_has_body(stderr)
        )
    }

    fn toggle_pane(&mut self) {
        if self.has_split_streams() {
            self.active_pane = match self.active_pane {
                StreamPane::Stdout => StreamPane::Stderr,
                StreamPane::Stderr => StreamPane::Stdout,
            };
        }
    }

    fn active_scroll_mut(&mut self) -> &mut usize {
        match shown_pane(&self.output, self.active_pane) {
            StreamPane::Stdout => &mut self.stdout_scroll,
            StreamPane::Stderr => &mut self.stderr_scroll,
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> OverlayKeyResult {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return OverlayKeyResult::Consumed;
        }
        if self.is_compact_list_open() {
            return match key.code {
                KeyCode::Esc => OverlayKeyResult::Close,
                KeyCode::Up | KeyCode::Char('k' | 'K') => OverlayKeyResult::PreviousCommand,
                KeyCode::Down | KeyCode::Char('j' | 'J') => OverlayKeyResult::NextCommand,
                KeyCode::Enter | KeyCode::Right => {
                    self.compact_list_open = false;
                    OverlayKeyResult::Consumed
                }
                _ => OverlayKeyResult::Consumed,
            };
        }
        match key.code {
            KeyCode::Esc => {
                if self.compact && self.has_multiple {
                    self.compact_list_open = true;
                    OverlayKeyResult::Consumed
                } else {
                    OverlayKeyResult::Close
                }
            }
            KeyCode::Left | KeyCode::Char('[') => OverlayKeyResult::PreviousCommand,
            KeyCode::Right | KeyCode::Char(']') => OverlayKeyResult::NextCommand,
            KeyCode::Tab | KeyCode::BackTab => {
                if self.has_split_streams() {
                    self.toggle_pane();
                    OverlayKeyResult::Consumed
                } else if key.code == KeyCode::BackTab {
                    OverlayKeyResult::PreviousCommand
                } else {
                    OverlayKeyResult::NextCommand
                }
            }
            KeyCode::Char('1') => {
                if pane_shown(&self.output, StreamPane::Stdout) {
                    self.focus_pane(StreamPane::Stdout);
                }
                OverlayKeyResult::Consumed
            }
            KeyCode::Char('2') => {
                if pane_shown(&self.output, StreamPane::Stderr) {
                    self.focus_pane(StreamPane::Stderr);
                }
                OverlayKeyResult::Consumed
            }
            KeyCode::Char('c' | 'C') => {
                if let CommandView::Finished { command, .. } = &self.view {
                    OverlayKeyResult::CopyText(command.clone())
                } else {
                    OverlayKeyResult::Consumed
                }
            }
            KeyCode::Char('y' | 'Y') => match &self.output {
                DetailsOutput::Ready(output) => OverlayKeyResult::CopyText(output.copy_text()),
                _ => {
                    self.set_feedback("Output is not available yet".into());
                    OverlayKeyResult::Consumed
                }
            },
            KeyCode::Char('x' | 'X') => {
                if self.view.user_shell_state() == Some(UserShellContextState::Staged)
                    && let Some(id) = self.view.user_shell_id()
                {
                    OverlayKeyResult::UnstageUserShell(id)
                } else {
                    OverlayKeyResult::Consumed
                }
            }
            KeyCode::Char('a' | 'A') => {
                if self.view.user_shell_state() != Some(UserShellContextState::Staged)
                    && let Some(id) = self.view.user_shell_id()
                {
                    OverlayKeyResult::QuoteUserShell(id)
                } else {
                    OverlayKeyResult::Consumed
                }
            }
            KeyCode::Up | KeyCode::Char('k' | 'K') => {
                let scroll = self.active_scroll_mut();
                *scroll = scroll.saturating_sub(1);
                OverlayKeyResult::Consumed
            }
            KeyCode::Down | KeyCode::Char('j' | 'J') => {
                let scroll = self.active_scroll_mut();
                *scroll = scroll.saturating_add(1);
                OverlayKeyResult::Consumed
            }
            KeyCode::PageUp | KeyCode::Backspace => {
                let scroll = self.active_scroll_mut();
                *scroll = scroll.saturating_sub(10);
                OverlayKeyResult::Consumed
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                let scroll = self.active_scroll_mut();
                *scroll = scroll.saturating_add(10);
                OverlayKeyResult::Consumed
            }
            KeyCode::Home | KeyCode::Char('g') => {
                *self.active_scroll_mut() = 0;
                OverlayKeyResult::Consumed
            }
            KeyCode::End | KeyCode::Char('G') => {
                *self.active_scroll_mut() = usize::MAX;
                OverlayKeyResult::Consumed
            }
            _ => OverlayKeyResult::Consumed,
        }
    }
}

pub(super) fn stream_has_body(stream: &crate::tui::process_output::CapturedStream) -> bool {
    !stream.text.is_empty() || stream.truncated || stream.utf8 == Some(false)
}

/// Pane that keyboard scrolling and the title percent actually move.
///
/// A single captured buffer, a loading state, and an error are stdout.
/// A process with only one stream ignores a focus key for the empty side.
pub(super) fn shown_pane(output: &DetailsOutput, requested: StreamPane) -> StreamPane {
    match output {
        DetailsOutput::Ready(CapturedOutput::Process { stdout, stderr }) => {
            let stdout_body = stream_has_body(stdout);
            let stderr_body = stream_has_body(stderr);
            if stdout_body && stderr_body {
                requested
            } else if stderr_body {
                StreamPane::Stderr
            } else {
                StreamPane::Stdout
            }
        }
        _ => StreamPane::Stdout,
    }
}

fn pane_shown(output: &DetailsOutput, pane: StreamPane) -> bool {
    match output {
        DetailsOutput::Ready(CapturedOutput::Process { stdout, stderr }) => match pane {
            StreamPane::Stdout => stream_has_body(stdout),
            StreamPane::Stderr => stream_has_body(stderr),
        },
        _ => pane == StreamPane::Stdout,
    }
}

pub(super) fn finished_command_indices(state: &TuiState) -> Vec<CommandLocation> {
    state.finished_command_locations()
}

/// Selects a completed command without changing the draft, runtime, or timeline viewport.
pub(crate) fn inspect_command(
    state: &mut TuiState,
    direction: CommandNavigation,
) -> ControllerEffect {
    let indices = finished_command_indices(state);
    if indices.is_empty() {
        state.show_info_dialog(
            "Command output",
            "No completed commands yet. Running commands will be available after completion."
                .into(),
        );
        return ControllerEffect::None;
    }
    let (current, preserve_compact_list) = match state.overlay() {
        Some(Overlay::CommandDetails(details)) => (
            indices
                .iter()
                .position(|index| *index == details.timeline_index),
            details.is_compact_list_open()
                && matches!(
                    direction,
                    CommandNavigation::Previous | CommandNavigation::Next
                ),
        ),
        _ => (None, false),
    };
    let position = match (current, direction) {
        (_, CommandNavigation::Index(target)) => target.min(indices.len() - 1),
        (Some(position), CommandNavigation::Next) => {
            position.saturating_add(1).min(indices.len() - 1)
        }
        (Some(position), CommandNavigation::Previous) => position.saturating_sub(1),
        _ => indices.len() - 1,
    };
    if current == Some(position) {
        if matches!(direction, CommandNavigation::Index(_))
            && let Some(Overlay::CommandDetails(details)) = state.overlay_mut()
        {
            details.compact_list_open = false;
        }
        return ControllerEffect::None;
    }
    let location = indices[position];
    open_command_at_location(state, location, indices.len(), preserve_compact_list)
}

/// Opens `CommandDetails` directly on a completed user `!` shell command by [`UserShellId`].
pub(crate) fn inspect_user_shell(state: &mut TuiState, id: UserShellId) -> ControllerEffect {
    let indices = finished_command_indices(state);
    let Some(location) = indices.iter().copied().rfind(|&loc| {
        state
            .command_view_at(loc)
            .and_then(CommandView::user_shell_id)
            == Some(id)
    }) else {
        return ControllerEffect::None;
    };
    open_command_at_location(state, location, indices.len(), false)
}

fn open_command_at_location(
    state: &mut TuiState,
    location: CommandLocation,
    total_commands: usize,
    preserve_compact_list: bool,
) -> ControllerEffect {
    let Some(view) = state.command_view_at(location).cloned() else {
        return ControllerEffect::None;
    };
    let source = match &view {
        CommandView::Finished { source, .. } => source.clone(),
        CommandView::Running { .. } => return ControllerEffect::None,
    };
    let mut details = CommandDetails::new(location, view);
    details.set_compact(
        matches!(
            state.viewport_profile().width,
            crate::tui::layout::WidthClass::Compact
        ),
        total_commands > 1,
    );
    details.compact_list_open = preserve_compact_list;
    match source {
        CommandOutputSource::RuntimeToolCall(call_id) => {
            state.open_command_details(details);
            ControllerEffect::LoadCommandOutput(call_id)
        }
        CommandOutputSource::LocalCaptured(capture) => {
            let output = captured_output_from_local_shell(&capture);
            if let CapturedOutput::Process { stdout, stderr } = &output
                && !stream_has_body(stdout)
                && stream_has_body(stderr)
            {
                details.active_pane = StreamPane::Stderr;
            }
            details.output = DetailsOutput::Ready(output);
            state.open_command_details(details);
            ControllerEffect::None
        }
    }
}

fn captured_output_from_local_shell(capture: &LocalShellCapture) -> CapturedOutput {
    let mut stdout_text = capture.stdout.clone();
    if let Some(path) = &capture.log_path {
        if !stdout_text.is_empty() && !stdout_text.ends_with('\n') {
            stdout_text.push('\n');
        }
        stdout_text.push_str(&format!("[full log: {}]", path.display()));
    }
    CapturedOutput::Process {
        stdout: CapturedStream {
            text: stdout_text,
            truncated: capture.stdout_truncated,
            utf8: Some(true),
        },
        stderr: CapturedStream {
            text: capture.stderr.clone(),
            truncated: capture.stderr_truncated,
            utf8: Some(true),
        },
    }
}

/// Ignores stale loads after closing the viewer or selecting a different command.
pub(crate) fn apply_output(
    state: &mut TuiState,
    call_id: &ToolCallId,
    result: Result<CapturedOutput, String>,
) {
    if let Some(Overlay::CommandDetails(details)) = state.overlay_mut()
        && details.call_id() == Some(call_id)
    {
        details.layout = None;
        details.feedback = None;
        details.stdout_scroll = 0;
        details.stderr_scroll = 0;
        details.active_pane = match &result {
            Ok(CapturedOutput::Process { stdout, stderr })
                if !stream_has_body(stdout) && stream_has_body(stderr) =>
            {
                StreamPane::Stderr
            }
            _ => StreamPane::Stdout,
        };
        details.output = match result {
            Ok(output) => DetailsOutput::Ready(output),
            Err(error) => DetailsOutput::Failed(error),
        };
    }
}

/// Reads only the selected tool call output, with a bounded wait and no execution side effects.
pub(crate) async fn load_output(
    session: &merry::coding::CodingSessionHandle,
    call_id: &ToolCallId,
) -> Result<CapturedOutput, String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.read_tool_output(call_id),
    )
    .await
    .map_err(|_| "Reading the command output timed out".to_owned())?
    .map_err(|error| error.to_string())?
    .ok_or_else(|| format!("Tool output for call '{call_id}' is not available."))?;
    Ok(CapturedOutput::from_tool_output(output))
}
