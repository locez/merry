use crate::tui::{
    controller::{ControllerEffect, handle_key_event, handle_mouse_input},
    input::{DraftImage, TuiSubmission},
    projector::TuiProjector,
    render::{prepare_viewport, render_to_buffer},
    state::TuiState,
    text_interaction::MouseInput,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{
    PendingToolCall, PendingToolCallBatch, QueuedInputView, QueuedInputsView, RuntimeEvent,
    RuntimeEventSource, SessionId, ToolCallArguments, ToolCallBatchId, ToolCallId, ToolCallResult,
    ToolName, ToolOutput,
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Size},
    style::Color,
};
use serde_json::json;

fn text_submission(text: &str) -> TuiSubmission {
    TuiSubmission {
        text: text.to_owned(),
        history_text: text.to_owned(),
        images: Vec::new(),
    }
}

fn press(state: &mut TuiState, code: KeyCode) -> ControllerEffect {
    handle_key_event(KeyEvent::new(code, KeyModifiers::NONE), state)
}

fn press_mod(state: &mut TuiState, code: KeyCode, modifiers: KeyModifiers) -> ControllerEffect {
    handle_key_event(KeyEvent::new(code, modifiers), state)
}

fn queued_inputs(texts: &[&str], paused: bool) -> QueuedInputsView {
    QueuedInputsView {
        items: texts
            .iter()
            .enumerate()
            .map(|(i, text)| QueuedInputView {
                id: (i + 1) as u64,
                text: (*text).to_owned(),
                position: i,
            })
            .collect(),
        paused,
    }
}

fn focus_dock_at(state: &mut TuiState, index: usize) {
    assert_eq!(
        press_mod(state, KeyCode::Up, KeyModifiers::ALT),
        ControllerEffect::None
    );
    for _ in 0..index {
        assert_eq!(press(state, KeyCode::Down), ControllerEffect::None);
    }
}

fn draft_image(marker: u8) -> DraftImage {
    DraftImage::new([137, 80, 78, 71, 13, 10, 26, 10, marker], 2, 3).expect("valid draft image")
}

fn test_state() -> TuiState {
    TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        crate::tui::keymap::Keymap::default(),
        crate::tui::theme::TuiTheme::default(),
    )
}

fn source() -> RuntimeEventSource {
    RuntimeEventSource::new(SessionId::new("tui-test").unwrap(), 1)
}

fn pending_call(id: &str, tool_name: &str) -> PendingToolCall {
    PendingToolCall::new(
        ToolCallId::new(id).unwrap(),
        ToolName::new(tool_name).unwrap(),
        ToolCallArguments::new(Default::default()),
    )
}

fn pending_call_with_args(
    id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
) -> PendingToolCall {
    PendingToolCall::new(
        ToolCallId::new(id).unwrap(),
        ToolName::new(tool_name).unwrap(),
        ToolCallArguments::try_from(arguments).unwrap(),
    )
}

fn pending_batch(id: &str, calls: Vec<PendingToolCall>) -> PendingToolCallBatch {
    PendingToolCallBatch::new(ToolCallBatchId::new(id).unwrap(), calls).unwrap()
}

fn find_cell_color(buffer: &ratatui::buffer::Buffer, text: &str) -> Option<Color> {
    find_cell_style(buffer, text).and_then(|style| style.fg)
}

pub(in crate::tui) fn rendered_buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
    let area = buffer.area;
    let mut text = String::new();
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            text.push_str(buffer[(x, y)].symbol());
        }
        text.push('\n');
    }
    text
}

pub(in crate::tui) fn find_text_position(
    buffer: &ratatui::buffer::Buffer,
    needle: &str,
) -> Option<(u16, u16)> {
    let area = buffer.area;
    for y in area.y..area.y + area.height {
        let mut row = String::new();
        let mut cell_offsets = Vec::with_capacity(usize::from(area.width));
        for x in area.x..area.x + area.width {
            let start = row.len();
            row.push_str(buffer[(x, y)].symbol());
            cell_offsets.push((start, x));
        }
        if let Some(byte_index) = row.find(needle)
            && let Some(&(_, x)) = cell_offsets
                .iter()
                .rev()
                .find(|&&(start, _)| start <= byte_index)
        {
            return Some((x, y));
        }
    }
    None
}

fn find_cell_style(buffer: &ratatui::buffer::Buffer, text: &str) -> Option<ratatui::style::Style> {
    let (x, y) = find_text_position(buffer, text)?;
    Some(buffer[(x, y)].style())
}

fn draw_buffer(state: &mut TuiState, size: Size) -> Buffer {
    prepare_viewport(state, size);
    render_to_buffer(state, size.width, size.height)
}

fn point_in_buffer(buffer: &Buffer, needle: &str) -> Position {
    let (x, y) = find_text_position(buffer, needle)
        .unwrap_or_else(|| panic!("missing {needle:?} in:\n{}", rendered_buffer_text(buffer)));
    Position::new(x, y)
}

fn click_mouse(state: &mut TuiState, size: Size, pos: Position) -> ControllerEffect {
    let down = handle_mouse_input(MouseInput::Down(pos), size, state);
    if down != ControllerEffect::None {
        return down;
    }
    handle_mouse_input(MouseInput::Up(pos), size, state)
}

fn drag_mouse(
    state: &mut TuiState,
    size: Size,
    start: Position,
    end: Position,
) -> ControllerEffect {
    assert_eq!(
        handle_mouse_input(MouseInput::Down(start), size, state),
        ControllerEffect::None
    );
    assert_eq!(
        handle_mouse_input(MouseInput::Drag(end), size, state),
        ControllerEffect::None
    );
    handle_mouse_input(MouseInput::Up(end), size, state)
}

fn project_finished_command(
    state: &mut TuiState,
    id: &str,
    command: &str,
    cwd: &str,
    stdout: &str,
) {
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                id,
                "run_process",
                json!({"command": command, "cwd": cwd}),
            ),
            source: source(),
        },
        state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new(id).unwrap()),
            output: Some(ToolOutput::Json {
                json: json!({
                    "kind": "process_action",
                    "status": {"kind": "exited", "code": 0},
                    "stdout": {"text": stdout, "bytes": stdout.len(), "truncated": false},
                    "stderr": {"text": "", "bytes": 0, "truncated": false},
                })
                .to_string(),
            }),
            source: source(),
        },
        state,
    );
}

mod click_targets;
mod command_palette;
mod comments;

mod command_details;
mod command_display;

#[cfg(feature = "bash-ast")]
mod command_runtime;
mod copy_interactions;

mod composer;

mod event_projection;

mod input_controls;

mod ambient_risk;
mod layout;
mod link_and_table_rendering;

mod output_preview;
mod output_rate;

mod patch_projection;
mod pending_queue;
mod permission_dock;

mod process_projection;

mod read_output;
mod responsive_regressions;
mod responsive_spine;

mod provider_interactions;

mod settings;
mod settings_choices;
mod settings_permissions;
mod settings_workbench;

mod status_usage;
mod sticky_user;

mod subagent_crew_notice;
mod subagent_fractal;
mod subagent_overhaul;
mod submission;
#[cfg(feature = "syntax-highlight")]
mod syntax_highlight;

mod text_rendering;

mod thinking_display;

mod reading_position;
mod timeline_navigation;

mod tool_batch;
mod tool_projection;
mod user_shell_ui;
mod visual_polish;
mod welcome_banner;
