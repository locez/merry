use crate::tui::{
    controller::{ControllerEffect, handle_mouse_input},
    keymap::Keymap,
    projector::TuiProjector,
    render::{render_to_buffer, render_to_text},
    state::TuiState,
    tests::{find_cell_style, find_text_position, pending_call_with_args, source},
    text_interaction::MouseInput,
    theme::TuiTheme,
};
use merry::events::{ErrorInfo, RuntimeEvent, ToolCallId, ToolCallResult, ToolOutput};
use ratatui::{
    layout::{Position, Size},
    style::Color,
};
use serde_json::json;
use std::time::Duration;

fn state() -> TuiState {
    TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

fn reasoning(delta: &str) -> RuntimeEvent {
    RuntimeEvent::ReasoningDelta {
        delta: delta.to_owned(),
        source: source(),
    }
}

fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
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

fn point(buffer: &ratatui::buffer::Buffer, text: &str) -> Position {
    let (column, row) =
        find_text_position(buffer, text).unwrap_or_else(|| panic!("missing {text}"));
    Position::new(column, row)
}

fn click(state: &mut TuiState, size: Size, position: Position) {
    assert_eq!(
        handle_mouse_input(MouseInput::Down(position), size, state),
        ControllerEffect::None
    );
}

#[tokio::test(start_paused = true)]
async fn reasoning_stays_open_with_a_rail_then_collapses_for_the_reply() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    projector.apply(reasoning("first thought\n"), &mut state);
    projector.apply(reasoning("second thought"), &mut state);

    let size = Size::new(40, 24);
    let running = render_to_buffer(&state, size.width, size.height);
    let running_text = buffer_text(&running);
    assert!(running_text.contains("Thinking…"), "{running_text}");
    assert!(running_text.contains("first thought"), "{running_text}");
    assert!(running_text.contains("second thought"), "{running_text}");
    let (_, row) = find_text_position(&running, "Thinking").expect("thinking header");
    assert_eq!(running[(0, row)].symbol(), " ");
    assert!(
        matches!(running[(1, row)].symbol(), "│" | "┃"),
        "expected vertical thinking rail glyph aligned with content edge, got {:?}",
        running[(1, row)].symbol()
    );
    assert!(matches!(
        running[(1, row)].style().fg,
        Some(Color::Rgb(_, _, _))
    ));

    click(&mut state, size, point(&running, "Thinking"));
    assert_eq!(
        handle_mouse_input(
            MouseInput::Up(point(&running, "Thinking")),
            size,
            &mut state
        ),
        ControllerEffect::None
    );
    assert!(
        render_to_text(&state, size.width, size.height).contains("first thought"),
        "clicking a running thinking header must not collapse it"
    );

    tokio::time::advance(Duration::from_millis(1500)).await;
    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "answer".to_owned(),
            source: source(),
        },
        &mut state,
    );
    let collapsed = render_to_buffer(&state, size.width, size.height);
    let collapsed_text = buffer_text(&collapsed);
    assert!(
        collapsed_text.contains("Thought for 1.5s"),
        "{collapsed_text}"
    );
    assert!(
        !collapsed_text.contains("first thought"),
        "{collapsed_text}"
    );
    assert!(collapsed_text.contains("answer"), "{collapsed_text}");
    assert!(collapsed_text.contains('▸'), "{collapsed_text}");

    click(&mut state, size, point(&collapsed, "Thought"));
    let opened = render_to_buffer(&state, size.width, size.height);
    let opened_text = buffer_text(&opened);
    assert!(opened_text.contains("first thought"), "{opened_text}");
    assert!(opened_text.contains("second thought"), "{opened_text}");
    assert!(opened_text.contains("▾ Thought for 1.5s"), "{opened_text}");
    assert!(state.text_selection().is_none());
    let answer_col = point(&opened, "answer").x;
    assert_eq!(point(&opened, "▾").x, answer_col);
    assert_eq!(point(&opened, "│").x, answer_col);
    assert_eq!(point(&opened, "Thought").x, answer_col + 2);
    assert_eq!(point(&opened, "first thought").x, answer_col + 2);

    // Clicking inside the expanded thinking body keeps it open so body text stays selectable.
    let body_pos = point(&opened, "first thought");
    click(&mut state, size, body_pos);
    assert!(state.text_selection().is_some());
    assert_eq!(
        handle_mouse_input(MouseInput::Up(body_pos), size, &mut state),
        ControllerEffect::None
    );
    assert!(
        render_to_text(&state, size.width, size.height).contains("first thought"),
        "clicking thinking body must not collapse it"
    );

    // Clicking the Thought header again collapses the expanded block.
    click(&mut state, size, point(&opened, "Thought"));
    let closed_by_header = render_to_buffer(&state, size.width, size.height);
    let closed_by_header_text = buffer_text(&closed_by_header);
    assert!(
        !closed_by_header_text.contains("first thought"),
        "{closed_by_header_text}"
    );
    assert!(
        closed_by_header_text.contains('▸'),
        "{closed_by_header_text}"
    );
    assert!(state.text_selection().is_none());

    // Leading chevron still toggles open and closed as well.
    click(&mut state, size, point(&closed_by_header, "▸"));
    let reopened = render_to_buffer(&state, size.width, size.height);
    assert!(buffer_text(&reopened).contains("first thought"));
    assert!(buffer_text(&reopened).contains('▾'));

    click(&mut state, size, point(&reopened, "▾"));
    let closed_again = render_to_text(&state, size.width, size.height);
    assert!(!closed_again.contains("first thought"), "{closed_again}");
    assert!(closed_again.contains('▸'), "{closed_again}");
}

#[tokio::test(start_paused = true)]
async fn running_thinking_keeps_only_the_latest_lines() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    let body = (1..=6)
        .map(|index| format!("line-{index}"))
        .collect::<Vec<_>>()
        .join("\n");
    projector.apply(reasoning(&body), &mut state);

    let rendered = render_to_text(&state, 40, 24);
    assert!(rendered.contains("Thinking…"), "{rendered}");
    assert!(
        rendered.lines().any(|line| {
            line.trim().trim_start_matches(['│', '┃', '▸', '▾']).trim() == "…"
        }),
        "{rendered}"
    );
    assert!(rendered.contains("line-4"), "{rendered}");
    assert!(rendered.contains("line-6"), "{rendered}");
    assert!(!rendered.contains("line-1"), "{rendered}");
    assert!(!rendered.contains('▸'), "{rendered}");
}

#[tokio::test(start_paused = true)]
async fn a_thinking_only_turn_collapses_when_the_step_ends() {
    let endings = [
        RuntimeEvent::StepCompleted { source: source() },
        RuntimeEvent::RunFailed {
            diagnostic: ErrorInfo::new("run_failed", "runtime failed").unwrap(),
            source: source(),
        },
        RuntimeEvent::RunCancelled {
            diagnostic: ErrorInfo::new("run_cancelled", "runtime cancelled").unwrap(),
            source: source(),
        },
        RuntimeEvent::Closed,
    ];
    for event in endings {
        let mut state = state();
        let mut projector = TuiProjector::default();
        projector.apply(reasoning("only thought"), &mut state);
        projector.apply(event, &mut state);
        let rendered = render_to_text(&state, 40, 24);
        assert!(rendered.contains("Thought for 0.0s"), "{rendered}");
        assert!(!rendered.contains("only thought"), "{rendered}");
    }
}

#[test]
fn successful_command_output_uses_a_terminal_panel_by_default() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "process",
                "run_process",
                json!({"command": "printf value", "cwd": "."}),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("process").unwrap()),
            output: Some(ToolOutput::Json {
                json: json!({
                    "kind": "process_action",
                    "status": {"kind": "exited", "code": 0},
                    "stdout": {"text": "panel-line", "bytes": 10, "truncated": false},
                    "stderr": {"text": "", "bytes": 0, "truncated": false},
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );

    state.toggle_command_expanded(0);
    let buffer = render_to_buffer(&state, 80, 24);
    let rendered = buffer_text(&buffer);
    assert!(rendered.contains("panel-line"), "{rendered}");
    let style = find_cell_style(&buffer, "panel-line").expect("output cell");
    let theme = TuiTheme::default();
    assert_eq!(
        style.fg,
        theme.color(crate::tui::theme::SemanticColor::TextSecondary)
    );
    assert_eq!(
        style.bg,
        theme.color(crate::tui::theme::SemanticColor::Background)
    );
}

#[tokio::test(start_paused = true)]
async fn running_command_stays_collapsed_until_clicked_to_reveal_live_output() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    let call = pending_call_with_args("live-cmd", "run_process", json!({ "command": "watch" }));
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call,
            source: source(),
        },
        &mut state,
    );

    let size = Size::new(80, 20);
    let initial = render_to_buffer(&state, size.width, size.height);
    let initial_text = buffer_text(&initial);
    assert!(initial_text.contains("Running watch"), "{initial_text}");
    assert!(
        !initial_text.contains('▸'),
        "no chevron before live output arrives:\n{initial_text}"
    );

    projector.apply(
        RuntimeEvent::ToolCallOutputDelta {
            call_id: ToolCallId::new("live-cmd").unwrap(),
            stream: merry::events::ToolOutputStream::Stdout,
            delta: "worker-1 tick 1\nworker-1 tick 2\n".to_owned(),
            source: source(),
        },
        &mut state,
    );

    let collapsed = render_to_buffer(&state, size.width, size.height);
    let collapsed_text = buffer_text(&collapsed);
    assert!(
        collapsed_text.contains('▸'),
        "chevron should appear once live output arrives:\n{collapsed_text}"
    );
    assert!(
        !collapsed_text.contains("worker-1 tick 1"),
        "live output must stay collapsed by default:\n{collapsed_text}"
    );

    click(&mut state, size, point(&collapsed, "watch"));
    let expanded = render_to_buffer(&state, size.width, size.height);
    let expanded_text = buffer_text(&expanded);
    assert!(expanded_text.contains('▾'), "{expanded_text}");
    assert!(expanded_text.contains("worker-1 tick 1"), "{expanded_text}");
    assert!(expanded_text.contains("worker-1 tick 2"), "{expanded_text}");

    // Streaming more lines rolls forward to always show the newest tail with
    // a leading `…` at the top (matching live Thinking), never a trailing `...`.
    let more: String = (3..=12)
        .map(|tick| format!("worker-1 tick {tick}\n"))
        .collect();
    projector.apply(
        RuntimeEvent::ToolCallOutputDelta {
            call_id: ToolCallId::new("live-cmd").unwrap(),
            stream: merry::events::ToolOutputStream::Stdout,
            delta: more,
            source: source(),
        },
        &mut state,
    );
    let rolling = render_to_buffer(&state, size.width, size.height);
    let rolling_text = buffer_text(&rolling);
    assert!(
        !rolling_text.contains("worker-1 tick 1\n") && !rolling_text.contains("worker-1 tick 2"),
        "older lines should scroll off the top:\n{rolling_text}"
    );
    assert!(rolling_text.contains("worker-1 tick 12"), "{rolling_text}");
    assert!(!rolling_text.contains("  ..."), "{rolling_text}");
    let ellipsis_row = find_text_position(&rolling, "…").expect("leading ellipsis");
    let newest_row = find_text_position(&rolling, "worker-1 tick 12").expect("newest line");
    assert!(
        ellipsis_row.1 < newest_row.1,
        "leading `…` must sit above the newest live output:\n{rolling_text}"
    );

    click(&mut state, size, point(&rolling, "▾"));
    let refolded = render_to_text(&state, size.width, size.height);
    assert!(!refolded.contains("worker-1 tick 12"), "{refolded}");
    assert!(refolded.contains('▸'), "{refolded}");
}

#[tokio::test(start_paused = true)]
async fn clicking_timeline_keeps_fold_chevrons_and_thinking_rail_without_flicker() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    projector.apply(reasoning("first thought\nsecond thought"), &mut state);
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "cmd-1",
                "run_process",
                json!({"command": "echo ok", "cwd": "."}),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("cmd-1").unwrap()),
            output: Some(ToolOutput::Json {
                json: json!({
                    "kind": "process_action",
                    "status": {"kind": "exited", "code": 0},
                    "stdout": {"text": "ok\n", "bytes": 3, "truncated": false},
                    "stderr": {"text": "", "bytes": 0, "truncated": false},
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "answer".to_owned(),
            source: source(),
        },
        &mut state,
    );

    let size = Size::new(60, 24);
    let collapsed = render_to_buffer(&state, size.width, size.height);
    click(&mut state, size, point(&collapsed, "Thought"));
    let before = render_to_buffer(&state, size.width, size.height);
    let before_text = buffer_text(&before);
    assert!(before_text.contains('▾'), "{before_text}");
    assert!(before_text.contains('│'), "{before_text}");
    assert!(before_text.contains('▸'), "{before_text}");

    // Clicking empty space below the reply starts a zero-width selection until MouseUp;
    // the rendered buffer must stay cell-for-cell identical (no chevron/rail flicker).
    let answer_pos = point(&before, "answer");
    let empty_pos = Position::new(answer_pos.x, answer_pos.y + 3);
    click(&mut state, size, empty_pos);
    assert!(state.text_selection().is_some());
    let during_down = render_to_buffer(&state, size.width, size.height);
    assert_eq!(during_down, before);
    assert_eq!(
        handle_mouse_input(MouseInput::Up(empty_pos), size, &mut state),
        ControllerEffect::None
    );

    // Drag-selecting across multiple thought body lines keeps the rail and chevron intact
    // and strips the 2-column rail/indent prefix from wrapped/continuation rows.
    let body_start = point(&before, "first thought");
    let second_line = point(&before, "second thought");
    let body_end = Position::new(second_line.x + 5, second_line.y);
    click(&mut state, size, body_start);
    assert_eq!(
        handle_mouse_input(MouseInput::Drag(body_end), size, &mut state),
        ControllerEffect::None
    );
    let during_drag = render_to_buffer(&state, size.width, size.height);
    let during_drag_text = buffer_text(&during_drag);
    assert!(during_drag_text.contains('▾'), "{during_drag_text}");
    assert!(during_drag_text.contains('│'), "{during_drag_text}");
    assert!(during_drag_text.contains('▸'), "{during_drag_text}");
    assert_eq!(
        handle_mouse_input(MouseInput::Up(body_end), size, &mut state),
        ControllerEffect::CopyText("first thought\nsecond".to_owned())
    );
}

#[tokio::test(start_paused = true)]
async fn streaming_updates_during_active_selection_keep_frozen_chrome_without_phantom_folds() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    projector.apply(reasoning("first thought\nsecond thought"), &mut state);

    let size = Size::new(60, 24);
    let before = render_to_buffer(&state, size.width, size.height);
    let (_, header_row) = find_text_position(&before, "Thinking").expect("thinking header");
    let rail_col = point(&before, "first thought").x - 2;
    assert!(matches!(before[(rail_col, header_row)].symbol(), "│" | "┃"));
    assert!(!buffer_text(&before).contains('▸'));

    // Start an active drag selection while Thinking is still running.
    let start = point(&before, "first thought");
    let end = Position::new(start.x + 4, start.y);
    click(&mut state, size, start);
    assert_eq!(
        handle_mouse_input(MouseInput::Drag(end), size, &mut state),
        ControllerEffect::None
    );

    // While the mouse button is still held, finish Thinking, append a foldable command
    // at index N (which must not hit the item_visual_starts sentinel), and append a reply.
    tokio::time::advance(Duration::from_millis(1200)).await;
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "cmd-stream",
                "run_process",
                json!({"command": "echo ok", "cwd": "."}),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("cmd-stream").unwrap()),
            output: Some(ToolOutput::Json {
                json: json!({
                    "kind": "process_action",
                    "status": {"kind": "exited", "code": 0},
                    "stdout": {"text": "ok\n", "bytes": 3, "truncated": false},
                    "stderr": {"text": "", "bytes": 0, "truncated": false},
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "final answer".to_owned(),
            source: source(),
        },
        &mut state,
    );

    // Frozen selection view must keep the running thinking rail and paint zero chevrons
    // (no `▸` overwritten onto `Thinking…`, no phantom `▸` on blank rows below).
    let during_stream = render_to_buffer(&state, size.width, size.height);
    let during_stream_text = buffer_text(&during_stream);
    assert!(
        during_stream_text.contains("Thinking…"),
        "{during_stream_text}"
    );
    assert!(
        matches!(during_stream[(rail_col, header_row)].symbol(), "│" | "┃"),
        "running thinking rail must stay intact during active selection:\n{during_stream_text}"
    );
    assert!(
        !during_stream_text.contains('▸') && !during_stream_text.contains('▾'),
        "live mutations/appends must not leak chevrons into frozen selection:\n{during_stream_text}"
    );

    // Releasing copies the frozen text and subsequent rendering catches up to live state.
    assert_eq!(
        handle_mouse_input(MouseInput::Up(end), size, &mut state),
        ControllerEffect::CopyText("first".to_owned())
    );
    let after = render_to_text(&state, size.width, size.height);
    assert!(after.contains("Thought for 1.2s"), "{after}");
    assert!(after.contains("final answer"), "{after}");
    assert!(after.contains('▸'), "{after}");

    // Discarding an earlier streaming assistant item during active selection must not shift
    // an expanded thinking block's chevron/rail onto the wrong row.
    let mut retry_state = self::state();
    let mut retry_projector = TuiProjector::default();
    retry_projector.apply(
        RuntimeEvent::AssistantMessageDelta {
            delta: "draft reply".to_owned(),
            source: source(),
        },
        &mut retry_state,
    );
    retry_projector.apply(reasoning("retry thought"), &mut retry_state);
    retry_projector.apply(
        RuntimeEvent::StepCompleted { source: source() },
        &mut retry_state,
    );
    let collapsed = render_to_buffer(&retry_state, size.width, size.height);
    click(&mut retry_state, size, point(&collapsed, "Thought"));
    let expanded = render_to_buffer(&retry_state, size.width, size.height);
    let empty_pos = Position::new(
        point(&expanded, "draft reply").x,
        point(&expanded, "retry thought").y + 2,
    );
    click(&mut retry_state, size, empty_pos);
    retry_state.discard_streaming_assistant(0);
    let after_discard = render_to_buffer(&retry_state, size.width, size.height);
    assert_eq!(after_discard, expanded);
}
