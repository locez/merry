use super::{
    CapturedOutput, ControllerEffect, KeyCode, MouseInput, Position, RuntimeEvent, Size,
    ToolCallId, ToolCallResult, ToolOutput, TuiProjector, apply_output, completed_command, draw,
    find_label, handle_mouse_input, handle_mouse_scroll_down, json, key, open,
    pending_call_with_args, source, state,
};

#[test]
fn wheel_outside_a_pane_keeps_the_focused_stream() {
    let mut state = state();
    let command = completed_command(&mut state, "split-wheel", "cargo test", 0, "");
    assert_eq!(open(&mut state), command);
    let stdout_text = (1..=20)
        .map(|n| format!("stdout-line-{n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let stderr_text = (1..=20)
        .map(|n| format!("stderr-line-{n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    apply_output(
        &mut state,
        &command,
        Ok(CapturedOutput::from_tool_output(ToolOutput::json(
            json!({
                "kind": "process_action",
                "stdout": {"text": stdout_text},
                "stderr": {"text": stderr_text},
            })
            .to_string(),
        ))),
    );
    let size = Size::new(100, 26);
    key(&mut state, KeyCode::Char('2'));
    let focused = draw(&mut state, size.width, size.height);
    assert!(focused.contains("▸ stderr"), "{focused}");
    let footer = find_label(&focused, "[Copy cmd]");
    assert_eq!(
        handle_mouse_scroll_down(footer, size, &mut state),
        ControllerEffect::None
    );
    let after_footer = draw(&mut state, size.width, size.height);
    assert!(after_footer.contains("▸ stderr"), "{after_footer}");
    assert!(after_footer.contains("stdout-line-01"), "{after_footer}");
    assert!(!after_footer.contains("stderr-line-01"), "{after_footer}");

    assert_eq!(
        handle_mouse_scroll_down(Position::new(0, 0), size, &mut state),
        ControllerEffect::None
    );
    let outside = draw(&mut state, size.width, size.height);
    assert!(outside.contains("stdout-line-01"), "{outside}");
}

#[test]
fn single_buffer_ignores_the_stderr_focus_key() {
    let mut state = state();
    let command = completed_command(&mut state, "single-key", "echo lines", 0, "");
    assert_eq!(open(&mut state), command);
    let output = (1..=30)
        .map(|n| format!("line-{n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    apply_output(&mut state, &command, Ok(CapturedOutput::Text(output)));
    draw(&mut state, 80, 20);
    key(&mut state, KeyCode::Char('2'));
    key(&mut state, KeyCode::Tab);
    for _ in 0..8 {
        key(&mut state, KeyCode::Down);
    }
    let scrolled = draw(&mut state, 80, 20);
    assert!(!scrolled.contains("line-01"), "{scrolled}");
    assert!(scrolled.contains("line-12"), "{scrolled}");
}

#[test]
fn history_position_follows_commands_that_finish_while_the_viewer_is_open() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "early",
                "run_process",
                json!({"command": "early-cmd", "cwd": "src"}),
            ),
            source: source(),
        },
        &mut state,
    );
    let middle = completed_command(&mut state, "middle", "middle-cmd", 0, "");
    let latest = completed_command(&mut state, "latest", "latest-cmd", 0, "");
    assert_eq!(open(&mut state), latest);
    apply_output(
        &mut state,
        &latest,
        Ok(CapturedOutput::Text("latest output".into())),
    );
    let before = draw(&mut state, 120, 26);
    assert!(before.contains("Command 2/2"), "{before}");
    assert!(before.contains("HISTORY (2/2)"), "{before}");

    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("early").unwrap()),
            output: Some(ToolOutput::Json {
                json: json!({
                    "kind": "process_action",
                    "status": {"kind": "exited", "code": 0},
                    "stdout": {"text": "early output"},
                    "stderr": {"text": ""},
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    let after_early = draw(&mut state, 120, 26);
    assert!(after_early.contains("Command 3/3"), "{after_early}");
    assert!(after_early.contains("HISTORY (3/3)"), "{after_early}");
    assert!(after_early.contains("latest-cmd"), "{after_early}");
    assert!(
        after_early
            .lines()
            .any(|line| line.contains("▌ 3") && line.contains("latest-cmd")),
        "rail marker moved off the open command:\n{after_early}"
    );
    let marker_pos = find_label(&after_early, "▌ 3");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(marker_pos), Size::new(120, 26), &mut state),
        ControllerEffect::None
    );

    apply_output(
        &mut state,
        &middle,
        Ok(CapturedOutput::Text("middle output".into())),
    );
    key(&mut state, KeyCode::Left);
    let on_middle = draw(&mut state, 120, 26);
    assert!(on_middle.contains("Command 2/3"), "{on_middle}");
    let trailing = completed_command(&mut state, "trailing", "trailing-cmd", 0, "");
    let after_trailing = draw(&mut state, 120, 26);
    assert!(after_trailing.contains("Command 2/4"), "{after_trailing}");
    assert!(after_trailing.contains("middle-cmd"), "{after_trailing}");
    assert_eq!(
        key(&mut state, KeyCode::Right),
        ControllerEffect::LoadCommandOutput(latest.clone())
    );
    let _ = trailing;
}
