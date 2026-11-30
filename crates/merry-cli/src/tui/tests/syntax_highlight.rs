use super::{
    command_details::{completed_command, find_label, key, open, state as command_details_state},
    find_cell_style,
};
use crate::tui::{
    command_details::{CapturedOutput, apply_output},
    controller::{ControllerEffect, handle_key_event},
    keymap::Keymap,
    render::{prepare_viewport, render_to_buffer, render_to_text},
    state::{TimelineItem, TuiState},
    theme::TuiTheme,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::ToolOutput;
use ratatui::{layout::Size, style::Color};
use serde_json::json;

#[test]
fn syntect_json_and_diff_outputs_render_with_rgb_highlighting() {
    let mut state = command_details_state();
    let diff_cmd = completed_command(&mut state, "diff", "git diff", 0, "");
    let json_cmd = completed_command(&mut state, "json", "cat config.json", 0, "");

    assert_eq!(open(&mut state), json_cmd);
    apply_output(
        &mut state,
        &json_cmd,
        Ok(CapturedOutput::Text(
            "{\n  \"enabled\": true,\n  \"retries\": 3\n}".into(),
        )),
    );
    prepare_viewport(&mut state, Size::new(100, 24));
    let json_buf = render_to_buffer(&state, 100, 24);
    let json_text = render_to_text(&state, 100, 24);
    let bool_pos = find_label(&json_text, "true");
    let bool_fg = json_buf[(bool_pos.x, bool_pos.y)].fg;
    assert!(
        matches!(bool_fg, Color::Rgb(_, _, _)),
        "expected syntect RGB color on JSON boolean, got {bool_fg:?}"
    );

    assert_eq!(
        key(&mut state, KeyCode::Char('a')),
        ControllerEffect::LoadCommandOutput(diff_cmd.clone())
    );
    apply_output(
        &mut state,
        &diff_cmd,
        Ok(CapturedOutput::Text(
            "diff --git a/a.rs b/a.rs\n@@ -1 +1 @@\n-old_line\n+new_line".into(),
        )),
    );
    prepare_viewport(&mut state, Size::new(100, 24));
    let diff_buf = render_to_buffer(&state, 100, 24);
    let diff_text = render_to_text(&state, 100, 24);
    let add_pos = find_label(&diff_text, "+new_line");
    let del_pos = find_label(&diff_text, "-old_line");
    let add_fg = diff_buf[(add_pos.x, add_pos.y)].fg;
    let del_fg = diff_buf[(del_pos.x, del_pos.y)].fg;
    assert!(
        matches!(add_fg, Color::Rgb(_, _, _))
            && matches!(del_fg, Color::Rgb(_, _, _))
            && add_fg != del_fg,
        "expected distinct syntect Diff RGB colors for +/- lines, got add={add_fg:?}, del={del_fg:?}"
    );
}

#[test]
fn syntect_log_and_source_grammars_highlight_stdout_and_stderr_without_special_cases() {
    let mut state = command_details_state();
    let wrapped_src = completed_command(
        &mut state,
        "wrapped",
        "bash -lc 'cat src/lib.rs | head -n 5'",
        0,
        "",
    );
    let log_cmd = completed_command(&mut state, "log", "cargo check", 1, "");

    assert_eq!(open(&mut state), log_cmd);
    apply_output(
        &mut state,
        &log_cmd,
        Ok(CapturedOutput::from_tool_output(ToolOutput::json(
            json!({
                "kind": "process_action",
                "stdout": {"text": "2026-11-19 INFO https://example.com \"ready\" 42"},
                "stderr": {"text": "2026-11-19 ERROR failed at src/lib.rs:42\nplain diagnostic context"},
            })
            .to_string(),
        ))),
    );
    prepare_viewport(&mut state, Size::new(100, 26));
    let buf = render_to_buffer(&state, 100, 26);
    let text = render_to_text(&state, 100, 26);

    let date_pos = find_label(&text, "2026-11-19");
    let str_pos = find_label(&text, "\"ready\"");
    let num_pos = find_label(&text, "42");
    let plain_pos = find_label(&text, "plain diagnostic context");
    let date_fg = buf[(date_pos.x, date_pos.y)].fg;
    let str_fg = buf[(str_pos.x, str_pos.y)].fg;
    let num_fg = buf[(num_pos.x, num_pos.y)].fg;
    let plain_fg = buf[(plain_pos.x, plain_pos.y)].fg;
    assert!(
        matches!(date_fg, Color::Rgb(_, _, _))
            && matches!(str_fg, Color::Rgb(_, _, _))
            && matches!(num_fg, Color::Rgb(_, _, _)),
        "expected syntect log RGB colors on stdout/stderr tokens, got date={date_fg:?}, str={str_fg:?}, num={num_fg:?}"
    );
    assert_ne!(
        str_fg, plain_fg,
        "expected highlighted log tokens to stand out from plain diagnostic context"
    );
    assert_ne!(
        num_fg, plain_fg,
        "expected highlighted numbers to stand out from plain diagnostic context"
    );

    assert_eq!(
        key(&mut state, KeyCode::Char('a')),
        ControllerEffect::LoadCommandOutput(wrapped_src.clone())
    );
    apply_output(
        &mut state,
        &wrapped_src,
        Ok(CapturedOutput::from_tool_output(ToolOutput::json(
            json!({
                "kind": "process_action",
                "stdout": {"text": "pub fn greet() -> &'static str {\n    \"hello\"\n}"},
                "stderr": {"text": ""},
            })
            .to_string(),
        ))),
    );
    prepare_viewport(&mut state, Size::new(100, 24));
    let src_buf = render_to_buffer(&state, 100, 24);
    let src_text = render_to_text(&state, 100, 24);
    let fn_pos = find_label(&src_text, "fn");
    assert!(
        matches!(src_buf[(fn_pos.x, fn_pos.y)].fg, Color::Rgb(_, _, _)),
        "expected syntect RGB color on Rust keyword in shell-wrapped cat output, got {:?}",
        src_buf[(fn_pos.x, fn_pos.y)].fg
    );
}

#[test]
fn code_theme_setting_applies_to_existing_code_blocks_immediately() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.push_timeline_item(TimelineItem::Assistant {
        text: "```python\ndef greet():\n    return 'hello'\n```".to_owned(),
    });
    // Open settings via palette and cycle Code Theme to Catppuccin Mocha.
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    for ch in "settings".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut state,
        );
    }
    handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );

    let buffer = render_to_buffer(&state, 80, 18);
    let keyword = find_cell_style(&buffer, "def").expect("python keyword should render");

    assert_eq!(keyword.fg, Some(Color::Rgb(203, 166, 247)));
}
