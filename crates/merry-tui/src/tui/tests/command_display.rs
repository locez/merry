use crate::tui::{
    controller::{ControllerEffect, handle_mouse_input},
    keymap::Keymap,
    projector::TuiProjector,
    render::{render_to_buffer, render_to_text},
    state::{TimelineItem, TuiState},
    tests::{find_cell_color, find_text_position, pending_call_with_args, source},
    text_interaction::MouseInput,
    theme::TuiTheme,
};
use merry::events::SessionTranscriptItem;
use merry::events::{
    ErrorInfo, RuntimeEvent, TOOL_CANCELLED_BY_USER_CODE, ToolCallId, ToolCallResult, ToolOutput,
};
use ratatui::layout::{Position, Size};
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

fn start_command(projector: &mut TuiProjector, state: &mut TuiState, id: &str, command: &str) {
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                id,
                "run_process",
                json!({"command": command, "cwd": "."}),
            ),
            source: source(),
        },
        state,
    );
}

fn process_output(
    exit_code: i64,
    stdout: &str,
    stderr: &str,
    stdout_truncated: bool,
    stderr_truncated: bool,
) -> ToolOutput {
    ToolOutput::Json {
        json: json!({
            "kind": "process_action",
            "status": {"kind": "exited", "code": exit_code},
            "stdout": {"text": stdout, "bytes": stdout.len(), "truncated": stdout_truncated},
            "stderr": {"text": stderr, "bytes": stderr.len(), "truncated": stderr_truncated},
        })
        .to_string(),
    }
}

fn process_result(id: &str, exit_code: i64) -> ToolCallResult {
    let call_id = ToolCallId::new(id).unwrap();
    if exit_code == 0 {
        ToolCallResult::succeeded(call_id)
    } else {
        ToolCallResult::failed(
            call_id,
            ErrorInfo::new(
                "process_action_failed",
                &format!("process exited with code {exit_code}"),
            )
            .unwrap(),
        )
    }
}

fn finish_command(
    projector: &mut TuiProjector,
    state: &mut TuiState,
    id: &str,
    exit_code: i64,
    output: ToolOutput,
) {
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: process_result(id, exit_code),
            output: Some(output),
            source: source(),
        },
        state,
    );
}

fn rendered_preview(
    state: &TuiState,
    verb: &str,
    command: &str,
    status: Option<&str>,
) -> Vec<String> {
    let rendered = render_to_text(state, 120, 24);
    let rows = rendered.lines().map(command_row_text).collect::<Vec<_>>();
    let title_index = rows
        .iter()
        .position(|row| {
            row.contains(verb)
                && row.contains(command)
                && status.is_none_or(|expected| row.contains(expected))
        })
        .expect("command title should render");
    rows[title_index + 1..]
        .iter()
        .take_while(|row| !row.trim().is_empty() && !row.trim_start().starts_with("Run "))
        .map(|row| row.trim().to_owned())
        .collect()
}

fn command_row_text(row: &str) -> &str {
    let row = row.trim_end();
    let row = row
        .strip_prefix("  ")
        .or_else(|| row.strip_prefix(' '))
        .unwrap_or(row);
    let row = without_activity_gutter(row);
    row.strip_prefix(' ').unwrap_or(row)
}

#[tokio::test(start_paused = true)]
async fn slow_command_duration_is_visible_and_stops_after_completion() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    start_command(&mut projector, &mut state, "slow", "cargo test");
    assert!(!render_to_text(&state, 120, 24).contains("0.0s"));
    tokio::time::advance(Duration::from_secs(13)).await;
    let running = render_to_text(&state, 120, 24);
    assert!(running.contains("Running"));
    assert!(
        running.lines().any(|line| line.contains("cargo test")
            && line.contains("13.0s")
            && !line.contains("(.)")),
        "{running}"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    finish_command(
        &mut projector,
        &mut state,
        "slow",
        128,
        process_output(128, "failure", "", false, false),
    );
    let finished = render_to_text(&state, 120, 24);
    assert!(
        finished
            .lines()
            .any(|line| line.contains("Run     cargo test")
                && line.contains("-> 128")
                && line.contains("15.0s")
                && !line.contains("(.)")),
        "{finished}"
    );
    let buffer = render_to_buffer(&state, 120, 24);
    let theme = TuiTheme::default();
    assert_eq!(
        find_cell_color(&buffer, "128"),
        theme.color(crate::tui::theme::SemanticColor::Error)
    );
    assert_eq!(
        find_cell_color(&buffer, "Run"),
        theme.color(crate::tui::theme::SemanticColor::ToolKeyword)
    );
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(finished, render_to_text(&state, 120, 24));
}

#[test]
fn wrapped_command_continuations_align_with_the_command_body() {
    let command = format!("printf '%s' '{}end'", "long-argument-".repeat(10));
    let mut state = state();
    let mut projector = TuiProjector::default();
    start_command(&mut projector, &mut state, "wrapped", &command);
    for finished in [false, true] {
        if finished {
            finish_command(
                &mut projector,
                &mut state,
                "wrapped",
                0,
                process_output(0, "", "", false, false),
            );
        }
        // Both running and finished long commands start collapsed to one line
        // with a fold chevron, and expand to aligned wrapped lines on click.
        let collapsed = render_to_text(&state, 36, 32);
        assert!(collapsed.contains('▸'), "{collapsed}");
        assert!(collapsed.contains('…'), "{collapsed}");
        assert!(!collapsed.contains("end"), "{collapsed}");

        state.toggle_command_expanded(0);
        let rendered = render_to_text(&state, 36, 32);
        let rows = rendered
            .lines()
            .map(without_activity_gutter)
            .collect::<Vec<_>>();
        let start = rows.iter().position(|row| row.contains("printf")).unwrap();
        let byte_column = rows[start].find("printf").unwrap();
        let column = unicode_width::UnicodeWidthStr::width(&rows[start][..byte_column]);
        let continuation_prefix = " ".repeat(column);
        let continuations = rows[start + 1..]
            .iter()
            .take_while(|row| !row.trim().is_empty() && row.starts_with(&continuation_prefix))
            .collect::<Vec<_>>();
        assert!(!continuations.is_empty(), "{rendered}");
        let mut joined = rows[start][byte_column..].to_owned();
        for line in continuations {
            joined.push_str(&line[column..]);
        }
        assert_eq!(
            joined.split_whitespace().collect::<String>(),
            command.split_whitespace().collect::<String>()
        );
        assert!(!joined.contains("..."));
    }
}

#[tokio::test(start_paused = true)]
async fn running_command_animates_and_completion_stops_the_animation() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    start_command(&mut projector, &mut state, "process", "git status");

    let first = render_to_text(&state, 120, 24);
    assert!(first.contains("Running "));
    assert!(
        first.contains("git status") && !first.contains("(.)"),
        "{first}"
    );
    assert!(!first.contains("Run "));
    let static_state = state.clone().with_animations(false);
    let buffer = render_to_buffer(&static_state, 120, 24);
    let theme = TuiTheme::default();
    assert_eq!(
        find_cell_color(&buffer, "Running"),
        theme.color(crate::tui::theme::SemanticColor::Focus)
    );
    assert_eq!(
        find_cell_color(&buffer, "git"),
        theme.color(crate::tui::theme::SemanticColor::Command)
    );

    tokio::time::advance(Duration::from_millis(100)).await;
    let second = render_to_text(&state, 120, 24);
    assert!(second.contains("Running "));
    assert_ne!(first, second);

    finish_command(
        &mut projector,
        &mut state,
        "process",
        0,
        process_output(0, "clean", "", false, false),
    );
    assert_eq!(state.timeline().len(), 1);
    let completed = render_to_text(&state, 120, 24);
    assert!(
        completed.contains("Run     git status") && !completed.contains("(.)"),
        "{completed}"
    );
    assert!(!completed.contains("Running "));
    tokio::time::advance(Duration::from_millis(100)).await;
    assert_eq!(completed, render_to_text(&state, 120, 24));
}

#[test]
fn successful_commands_show_output_by_default_and_stay_compact_when_hidden() {
    let mut shown = state();
    assert!(shown.show_successful_command_output());
    let mut projector = TuiProjector::default();
    start_command(&mut projector, &mut shown, "cmd", "cmd");
    finish_command(
        &mut projector,
        &mut shown,
        "cmd",
        0,
        process_output(0, "visible-stdout", "", false, false),
    );
    let collapsed = render_to_text(&shown, 120, 24);
    assert!(collapsed.contains('▸'), "{collapsed}");
    assert!(
        !collapsed.contains("visible-stdout"),
        "finished output stays folded: {collapsed}"
    );
    shown.toggle_command_expanded(0);
    assert_eq!(
        rendered_preview(&shown, "Run", "cmd", None),
        ["visible-stdout".to_owned()]
    );

    let mut state = state().with_successful_command_output(false);
    let mut projector = TuiProjector::default();
    for id in ["cmd1", "cmd2"] {
        start_command(&mut projector, &mut state, id, id);
        finish_command(
            &mut projector,
            &mut state,
            id,
            0,
            process_output(0, "hidden-stdout", "hidden-stderr", true, true),
        );
        assert!(rendered_preview(&state, "Run", id, None).is_empty());
    }
    let rendered = render_to_text(&state, 120, 24);
    let rows = rendered.lines().map(str::trim_end).collect::<Vec<_>>();
    assert!(
        rows.windows(2)
            .any(|rows| rows == ["    Run     cmd1", "    Run     cmd2"]),
        "{rendered}"
    );
    assert!(!rendered.contains("hidden-stdout"));
    assert!(!rendered.contains("hidden-stderr"));
}

#[test]
fn timeline_gutter_insets_commands_outputs_and_assistant_text() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    start_command(&mut projector, &mut state, "process", "printf value");
    finish_command(
        &mut projector,
        &mut state,
        "process",
        128,
        process_output(128, "first\nsecond", "", false, false),
    );
    state.push_timeline_item(TimelineItem::Assistant {
        text: "assistant message".to_owned(),
    });

    state.toggle_command_expanded(0);
    let buffer = render_to_buffer(&state, 60, 20);
    let (command_column, command_row) =
        find_text_position(&buffer, "Run     printf value").expect("command should be visible");
    let (assistant_column, assistant_row) =
        find_text_position(&buffer, "assistant message").expect("assistant should be visible");
    // Width 60 has 1-col timeline left padding (content.x == 1):
    // inline chevron sits at content.x (col 1), verb & outputs sit at content.x + 2 (col 3),
    // and outer padding col 0 stays blank.
    assert_eq!(command_column, 3);
    assert_eq!(assistant_column, 1);
    for output in ["first", "second"] {
        let (column, _) = find_text_position(&buffer, output).expect("output should be visible");
        assert_eq!(column, 3);
    }
    assert_eq!(buffer[(0, command_row)].symbol(), " ");
    assert_eq!(buffer[(1, command_row)].symbol(), "▾");
    for row in command_row + 1..=assistant_row {
        assert_eq!(buffer[(0, row)].symbol(), " ");
    }
}

#[test]
fn timeline_gutter_stays_empty_on_wrapped_command_rows() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    let command = format!("printf {} command-tail", "0123456789".repeat(20));
    start_command(&mut projector, &mut state, "process", &command);
    state.toggle_command_expanded(0);

    let buffer = render_to_buffer(&state, 24, 28);
    let (_, first_row) = find_text_position(&buffer, "Running").expect("command should be visible");
    let (_, last_row) =
        find_text_position(&buffer, "command-tail").expect("command tail should be visible");
    assert!(last_row > first_row);
    // Expanded long running commands show the inline open chevron at content.x (col 1)
    // on row 0 and keep continuation columns empty (no vertical rail).
    assert_eq!(buffer[(0, first_row)].symbol(), " ");
    assert_eq!(buffer[(1, first_row)].symbol(), "▾");
    for row in first_row + 1..=last_row {
        assert_eq!(
            buffer[(1, row)].symbol(),
            " ",
            "wrapped row {row} should keep inline fold column empty for independent commands"
        );
    }
}

#[test]
fn padded_timeline_keeps_wrapped_command_tail_visible_after_scrolling() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    let command = format!("echo {} TAIL_SENTINEL", "abcdefghij".repeat(60));
    start_command(&mut projector, &mut state, "process", &command);
    finish_command(
        &mut projector,
        &mut state,
        "process",
        0,
        process_output(0, "", "", false, false),
    );
    state.toggle_command_expanded(0);

    let bottom = render_to_text(&state, 20, 12);
    assert!(bottom.contains("TAIL_SENTINEL"));
    state.scroll_timeline_up_by(3);
    assert!(!render_to_text(&state, 20, 12).contains("TAIL_SENTINEL"));
    state.scroll_timeline_down_by(3);
    assert_eq!(render_to_text(&state, 20, 12), bottom);
}

#[test]
fn command_previews_respect_the_output_toggle_and_both_truncation_boundaries() {
    for exit_code in [0, 128] {
        for show_output in [false, true] {
            for (stdout, stderr, stdout_truncated, stderr_truncated, expected) in [
                ("", "", false, false, &[][..]),
                (
                    "one\ntwo\nthree\nfour\nfive\n",
                    "",
                    false,
                    false,
                    &["one", "two", "three", "four", "five"][..],
                ),
                (
                    "one\ntwo\nthree\nfour\nfive\nsix\n",
                    "",
                    false,
                    false,
                    &["one", "two", "three", "four", "five", "..."][..],
                ),
                (
                    "one\ntwo\nthree\nfour\nfive\n",
                    "stderr",
                    false,
                    false,
                    &["one", "two", "three", "four", "five", "..."][..],
                ),
                (
                    "one\ntwo\nthree\n",
                    "four\nfive\nsix\n",
                    false,
                    false,
                    &["one", "two", "three", "four", "five", "..."][..],
                ),
                ("one\ntwo\n", "", true, false, &["one", "two", "..."][..]),
                ("", "stderr\n", false, true, &["stderr", "..."][..]),
                (
                    "one\ntwo\nthree\nfour\nfive\n\n",
                    "\n",
                    false,
                    false,
                    &["one", "two", "three", "four", "five"][..],
                ),
                ("", "", true, false, &["..."][..]),
            ] {
                let mut state = state().with_successful_command_output(show_output);
                let mut projector = TuiProjector::default();
                start_command(&mut projector, &mut state, "process", "cmd");
                finish_command(
                    &mut projector,
                    &mut state,
                    "process",
                    exit_code,
                    process_output(
                        exit_code,
                        stdout,
                        stderr,
                        stdout_truncated,
                        stderr_truncated,
                    ),
                );

                state.toggle_command_expanded(0);
                let status = (exit_code != 0).then_some("-> 128");
                let expected = if exit_code == 0 && !show_output {
                    &[][..]
                } else {
                    expected
                };
                assert_eq!(
                    rendered_preview(&state, "Run", "cmd", status),
                    expected,
                    "exit={exit_code}, show={show_output}, stdout={stdout:?}, stderr={stderr:?}"
                );
            }
        }
    }
}

#[test]
fn long_commands_wrap_without_losing_arguments_or_the_working_directory() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    let command = format!(
        "printf '%s' '{}' && echo command-tail",
        "中文-long-token-".repeat(20)
    );
    let cwd = format!("src/{}directory-tail", "nested/".repeat(20));
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "long-process",
                "run_process",
                json!({"command": command, "cwd": cwd}),
            ),
            source: source(),
        },
        &mut state,
    );

    let expected = format!("{command} in {cwd}")
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>();
    for running in [true, false] {
        if !running {
            finish_command(
                &mut projector,
                &mut state,
                "long-process",
                0,
                process_output(0, "", "", false, false),
            );
        }
        let collapsed = render_to_text(&state, 40, 64);
        assert!(collapsed.contains('▸'), "{collapsed}");
        let collapsed_compact = compact_command_text(&collapsed);
        assert!(
            !collapsed_compact.contains(&expected),
            "long command should collapse until opened while running={running}: {collapsed}"
        );
        state.toggle_command_expanded(0);
        let rendered = render_to_text(&state, 40, 64);
        let compact = compact_command_text(&rendered);
        assert!(
            compact.contains(&expected),
            "complete command should wrap while running={running}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cancelled_commands_stop_animating_without_showing_a_successful_result() {
    let mut state = state();
    let mut projector = TuiProjector::default();
    start_command(&mut projector, &mut state, "process", "sleep 30");
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::failed(
                ToolCallId::new("process").unwrap(),
                ErrorInfo::new(TOOL_CANCELLED_BY_USER_CODE, "cancelled by user").unwrap(),
            ),
            output: None,
            source: source(),
        },
        &mut state,
    );

    let rendered = render_to_text(&state, 120, 24);
    assert!(
        rendered
            .lines()
            .any(|line| line.contains("Run     sleep 30")
                && line.contains("-> cancelled")
                && !line.contains("(.)")),
        "{rendered}"
    );
    assert!(!rendered.contains("Running "));
    tokio::time::advance(Duration::from_millis(100)).await;
    assert_eq!(rendered, render_to_text(&state, 120, 24));
    assert!(matches!(
        crate::tui::controller::handle_key_action(
            crate::tui::keymap::KeyAction::OpenCommandDetails,
            &mut state
        ),
        crate::tui::controller::ControllerEffect::LoadCommandOutput(_)
    ));
}

#[test]
fn terminal_run_events_stop_pending_command_animations() {
    for (event, status) in [
        (
            RuntimeEvent::RunFailed {
                diagnostic: ErrorInfo::new("run_failed", "runtime failure").unwrap(),
                source: source(),
            },
            "failed",
        ),
        (
            RuntimeEvent::RunCancelled {
                diagnostic: ErrorInfo::new("run_cancelled", "runtime cancelled").unwrap(),
                source: source(),
            },
            "cancelled",
        ),
        (RuntimeEvent::Closed, "interrupted"),
    ] {
        let mut state = state();
        let mut projector = TuiProjector::default();
        start_command(&mut projector, &mut state, "pending", "sleep 30");
        projector.apply(event, &mut state);
        let rendered = render_to_text(&state, 120, 24);
        assert!(
            rendered
                .lines()
                .any(|line| line.contains("Run     sleep 30")
                    && line.contains(&format!("-> {status}"))
                    && !line.contains("(.)")),
            "{rendered}"
        );
        assert!(!rendered.contains("Running "));
    }
}

#[test]
fn resumed_commands_use_the_same_completion_and_output_policy() {
    for exit_code in [0, 128] {
        let mut state = state();
        let mut projector = TuiProjector::default();
        projector.apply_transcript_item(
            SessionTranscriptItem::ToolCall {
                call: pending_call_with_args(
                    "saved",
                    "run_process",
                    json!({"command": "cmd", "cwd": "."}),
                ),
            },
            &mut state,
        );
        projector.apply_transcript_item(
            SessionTranscriptItem::ToolResult {
                call_id: ToolCallId::new("saved").unwrap(),
                result: process_result("saved", exit_code),
                output: Some(process_output(exit_code, "output", "", false, false)),
            },
            &mut state,
        );

        state.toggle_command_expanded(0);
        if exit_code == 0 {
            assert_eq!(rendered_preview(&state, "Run", "cmd", None), ["output"]);
        } else {
            assert_eq!(
                rendered_preview(&state, "Run", "cmd", Some("-> 128")),
                ["output"]
            );
        }
        assert!(!render_to_text(&state, 120, 24).contains("Running "));
    }
}

#[test]
fn finished_long_commands_collapse_until_clicked_open() {
    let mut state = state().with_successful_command_output(true);
    let mut projector = TuiProjector::default();
    let command = format!("printf {} TAIL_TOKEN", "0123456789".repeat(12));
    start_command(&mut projector, &mut state, "process", &command);

    let size = Size::new(36, 32);
    let running = render_to_buffer(&state, size.width, size.height);
    let running_text = buffer_text(&running);
    assert!(running_text.contains('▸'), "{running_text}");
    assert!(running_text.contains('…'), "{running_text}");
    assert!(!running_text.contains("TAIL_TOKEN"), "{running_text}");

    click(&mut state, size, point(&running, "Running"));
    let running_open = render_to_buffer(&state, size.width, size.height);
    let running_open_text = buffer_text(&running_open);
    assert!(
        running_open_text.contains("TAIL_TOKEN"),
        "{running_open_text}"
    );
    assert!(running_open_text.contains('▾'), "{running_open_text}");

    finish_command(
        &mut projector,
        &mut state,
        "process",
        0,
        process_output(0, "VISIBLE_OUTPUT", "", false, false),
    );
    let collapsed = render_to_buffer(&state, size.width, size.height);
    let collapsed_text = buffer_text(&collapsed);
    assert!(collapsed_text.contains('▸'), "{collapsed_text}");
    assert!(collapsed_text.contains('…'), "{collapsed_text}");
    assert!(!collapsed_text.contains("TAIL_TOKEN"), "{collapsed_text}");
    assert!(
        !collapsed_text.contains("VISIBLE_OUTPUT"),
        "{collapsed_text}"
    );

    click(&mut state, size, point(&collapsed, "Run"));
    let opened = render_to_buffer(&state, size.width, size.height);
    let opened_text = buffer_text(&opened);
    assert!(opened_text.contains("TAIL_TOKEN"), "{opened_text}");
    assert!(opened_text.contains("VISIBLE_OUTPUT"), "{opened_text}");
    assert!(opened_text.contains('▾'), "{opened_text}");
    assert!(state.text_selection().is_none());

    click(&mut state, size, point(&opened, "▾"));
    let closed_again = render_to_text(&state, size.width, size.height);
    assert!(!closed_again.contains("TAIL_TOKEN"), "{closed_again}");
    assert!(!closed_again.contains("VISIBLE_OUTPUT"), "{closed_again}");
    assert!(closed_again.contains('▸'), "{closed_again}");

    let closed_buffer = render_to_buffer(&state, size.width, size.height);
    click(&mut state, size, point(&closed_buffer, "▸"));
    assert!(render_to_text(&state, size.width, size.height).contains("TAIL_TOKEN"));
}

fn without_activity_gutter(row: &str) -> &str {
    let mut chars = row.chars();
    if matches!(chars.next(), Some('┃' | '▸' | '▾')) {
        chars.as_str()
    } else {
        row
    }
}

fn compact_command_text(rendered: &str) -> String {
    rendered
        .chars()
        .filter(|character| !character.is_whitespace() && !matches!(character, '┃' | '▸' | '▾'))
        .collect()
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
    assert_eq!(
        handle_mouse_input(MouseInput::Up(position), size, state),
        ControllerEffect::None
    );
}
