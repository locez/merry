use super::{
    click_mouse, drag_mouse, draw_buffer, find_cell_style, point_in_buffer,
    project_finished_command, rendered_buffer_text, test_state,
};
use crate::tui::{
    command_details::CommandDetails,
    config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
    controller::{
        ControllerCompletion, ControllerEffect, InputHistoryController,
        apply_controller_completion, handle_key_event, handle_mouse_input, handle_paste_event,
        user_shell::dispatch_run_user_shell,
    },
    input_history_store::InputHistoryStore,
    overlay::Overlay,
    preferences::TuiPreferences,
    projector::TuiProjector,
    render::{cockpit_rects, composer_text_rect, render_to_text},
    runtime::start_tui_runtime_session_with_config,
    session_list::TuiSessionStore,
    session_picker::SessionPickerSelection,
    state::{TimelineItem, TuiState},
    text_interaction::MouseInput,
    theme::SemanticColor,
    user_shell::{
        LocalShellCapture, UserShellContextState, UserShellId, next_user_shell_id, run_user_shell,
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{
    AgentRunState, QueuedInputView, QueuedInputsView, ToolCallId, ToolOutputStream,
};
use merry::process::ProcessOutputSink;
use ratatui::{
    layout::{Position, Size},
    style::{Color, Modifier},
};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn plain(code: KeyCode) -> KeyEvent {
    key(code, KeyModifiers::NONE)
}

fn type_text(state: &mut TuiState, text: &str) {
    for ch in text.chars() {
        let _ = handle_key_event(plain(KeyCode::Char(ch)), state);
    }
}

fn make_capture(
    id: UserShellId,
    command: &str,
    exit_code: Option<i32>,
    cancelled: bool,
    stdout: &str,
    stderr: &str,
) -> LocalShellCapture {
    LocalShellCapture {
        id,
        command: command.to_owned(),
        cwd: ".".to_owned(),
        exit_code,
        cancelled,
        elapsed_ms: 140,
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
        stdout_truncated: false,
        stderr_truncated: false,
        log_path: None,
    }
}

fn finish_shell(
    state: &mut TuiState,
    command: &str,
    exit_code: Option<i32>,
    cancelled: bool,
    stdout: &str,
    stderr: &str,
) -> UserShellId {
    let id = next_user_shell_id();
    state.start_user_shell(id, command);
    state.finish_user_shell(
        id,
        Ok(make_capture(
            id, command, exit_code, cancelled, stdout, stderr,
        )),
    );
    id
}

fn card_state(state: &TuiState, id: UserShellId) -> Option<UserShellContextState> {
    state.timeline().iter().rev().find_map(|item| match item {
        TimelineItem::Command { view } if view.user_shell_id() == Some(id) => {
            view.user_shell_state()
        }
        _ => None,
    })
}

fn queued_inputs(texts: &[&str], paused: bool) -> QueuedInputsView {
    QueuedInputsView {
        items: texts
            .iter()
            .enumerate()
            .map(|(index, text)| QueuedInputView {
                id: (index + 1) as u64,
                text: (*text).to_owned(),
                position: index,
            })
            .collect(),
        paused,
    }
}

#[test]
fn shell_mode_enter_prompt_flip_backspace_esc_and_submit() {
    let mut state = test_state();
    let size = Size::new(90, 24);

    // Typing `!` at col 0 of empty composer enters Shell mode without inserting `!` into text.
    assert_eq!(
        handle_key_event(key(KeyCode::Char('!'), KeyModifiers::SHIFT), &mut state),
        ControllerEffect::None
    );
    assert!(state.is_shell_mode());
    assert_eq!(state.input_text(), "");
    assert_eq!(state.composer_title(80), " Shell · Enter runs · Esc exits ");

    let empty_buf = draw_buffer(&mut state, size);
    let empty_text = rendered_buffer_text(&empty_buf);
    assert!(empty_text.contains("Run a shell command…"), "{empty_text}");
    let rects = cockpit_rects(size, &state);
    let text_rect = composer_text_rect(rects.input);
    let prompt_cell = &empty_buf[(text_rect.x - 2, text_rect.y)];
    assert_eq!(prompt_cell.symbol(), "!");
    assert_eq!(
        prompt_cell.style().fg,
        state.theme().color(SemanticColor::Warning)
    );
    assert!(prompt_cell.style().add_modifier.contains(Modifier::BOLD));

    // Backspace on empty shell input exits back to normal `❯` mode.
    assert_eq!(
        handle_key_event(plain(KeyCode::Backspace), &mut state),
        ControllerEffect::None
    );
    assert!(!state.is_shell_mode());
    let normal_buf = draw_buffer(&mut state, size);
    assert_eq!(normal_buf[(text_rect.x - 2, text_rect.y)].symbol(), "❯");

    // Enter on empty/whitespace shell input exits without spawning.
    assert_eq!(
        handle_key_event(plain(KeyCode::Char('!')), &mut state),
        ControllerEffect::None
    );
    type_text(&mut state, "   ");
    assert_eq!(
        handle_key_event(plain(KeyCode::Enter), &mut state),
        ControllerEffect::None
    );
    assert!(!state.is_shell_mode());
    assert_eq!(state.input_text(), "");

    // Esc in Shell mode exits preserving typed text.
    let _ = handle_key_event(plain(KeyCode::Char('!')), &mut state);
    type_text(&mut state, "git status");
    assert_eq!(state.input_text(), "git status");
    assert_eq!(
        handle_key_event(plain(KeyCode::Esc), &mut state),
        ControllerEffect::None
    );
    assert!(!state.is_shell_mode());
    assert_eq!(state.input_text(), "git status");

    // Non-empty Enter in Shell mode runs immediately and resets to empty normal `❯`.
    state.clear_input();
    let _ = handle_key_event(plain(KeyCode::Char('!')), &mut state);
    type_text(&mut state, "cargo check");
    assert_eq!(
        handle_key_event(plain(KeyCode::Enter), &mut state),
        ControllerEffect::RunUserShell("cargo check".to_owned())
    );
    assert!(!state.is_shell_mode());
    assert_eq!(state.input_text(), "");
}

#[test]
fn leading_space_escapes_bang_and_large_paste_executes_expanded_command() {
    let mut state = test_state();

    // Leading space escapes `!` -> normal chat message.
    type_text(&mut state, " !foo");
    assert!(!state.is_shell_mode());
    assert_eq!(state.input_text(), " !foo");
    let submit = handle_key_event(plain(KeyCode::Enter), &mut state);
    match submit {
        ControllerEffect::Submit(sub) => assert_eq!(sub.text, " !foo"),
        other => panic!("expected Submit for space-escaped !foo, got {other:?}"),
    }

    // Pasting `" !bar"` also stays normal chat message.
    assert_eq!(
        handle_paste_event(" !bar", &mut state),
        ControllerEffect::None
    );
    assert!(!state.is_shell_mode());
    state.clear_input();

    // Pasting a LargePaste (>= 256 chars) starting with `!` activates Shell mode and expands on Enter.
    let body = format!("echo {}", "a".repeat(280));
    let pasted = format!("!{body}");
    assert_eq!(
        handle_paste_event(&pasted, &mut state),
        ControllerEffect::None
    );
    assert!(state.is_shell_mode());
    assert!(
        state.input_text().starts_with("[pasted "),
        "expected LargePaste placeholder, got {:?}",
        state.input_text()
    );
    assert_eq!(
        handle_key_event(plain(KeyCode::Enter), &mut state),
        ControllerEffect::RunUserShell(body)
    );
    assert!(!state.is_shell_mode());
}

#[test]
fn history_recall_up_down_and_ctrl_r_absorb_leading_bang_into_shell_mode() {
    let mut state = test_state();
    state.record_input_history("explain this");
    state.record_input_history("!cargo test -p merry-tui");

    // Up recalls `"!cargo test -p merry-tui"`, absorbs `!`, and activates Shell mode.
    assert_eq!(
        handle_key_event(plain(KeyCode::Up), &mut state),
        ControllerEffect::None
    );
    assert!(state.is_shell_mode());
    assert_eq!(state.input_text(), "cargo test -p merry-tui");

    // Older Up recalls normal chat message and exits Shell mode.
    assert_eq!(
        handle_key_event(plain(KeyCode::Up), &mut state),
        ControllerEffect::None
    );
    assert!(!state.is_shell_mode());
    assert_eq!(state.input_text(), "explain this");

    // Down returns to `"!cargo test -p merry-tui"` in Shell mode, next Down restores empty draft.
    let _ = handle_key_event(plain(KeyCode::Down), &mut state);
    assert!(state.is_shell_mode());
    assert_eq!(state.input_text(), "cargo test -p merry-tui");
    let _ = handle_key_event(plain(KeyCode::Down), &mut state);
    assert!(!state.is_shell_mode());
    assert_eq!(state.input_text(), "");

    // Ctrl+R accepting `"!cargo test -p merry-tui"` also absorbs `!` and enters Shell mode.
    let _ = handle_key_event(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut state);
    type_text(&mut state, "cargo test");
    let _ = handle_key_event(plain(KeyCode::Enter), &mut state);
    assert!(state.is_shell_mode());
    assert_eq!(state.input_text(), "cargo test -p merry-tui");
}

#[tokio::test]
async fn history_store_keeps_bang_command_and_omits_shell_output_stdout() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = InputHistoryStore::for_workspace(temp.path(), temp.path());
    let mut state = test_state();
    let mut warned = false;

    crate::tui::controller::persist_submitted_input_history(
        &store,
        &mut state,
        "!git status -sb",
        &mut warned,
    )
    .await;

    let id = finish_shell(
        &mut state,
        "git status -sb",
        Some(0),
        false,
        "M src/lib.rs\nHUGE-STDOUT-PAYLOAD\n",
        "",
    );
    assert!(state.unstage_user_shell(id));
    assert!(state.insert_shell_quote(id));
    type_text(&mut state, "please inspect");

    let submission = match handle_key_event(plain(KeyCode::Enter), &mut state) {
        ControllerEffect::Submit(sub) => sub,
        other => panic!("expected Submit, got {other:?}"),
    };
    assert!(submission.text.contains("HUGE-STDOUT-PAYLOAD"));
    assert!(!submission.history_text.contains("HUGE-STDOUT-PAYLOAD"));
    assert!(submission.history_text.contains("please inspect"));

    crate::tui::controller::persist_submitted_input_history(
        &store,
        &mut state,
        &submission.history_text,
        &mut warned,
    )
    .await;

    let loaded = store.load().await;
    assert_eq!(loaded[0], "!git status -sb");
    assert!(
        loaded
            .iter()
            .all(|entry| !entry.contains("HUGE-STDOUT-PAYLOAD"))
    );
}

#[test]
fn active_run_concurrency_preserves_thinking_phase_archive_indices_and_interrupt_precedence() {
    let mut state = test_state();
    state.set_run_state(AgentRunState::RunningModel);
    state.append_reasoning_delta("first thought ");
    assert_eq!(state.active_phase_label(), "Thinking…");

    // Starting `!` during active Thinking keeps `active_phase_label` and prevents Thinking split.
    let shell_id = next_user_shell_id();
    state.start_user_shell(shell_id, "cargo check");
    assert_eq!(state.active_phase_label(), "Thinking…");

    // Prepending archived items shifts timeline indices, yet opaque UserShellId still updates.
    state.set_unloaded_archive_segments(vec![1]);
    let shift = state.prepend_archived_segment_items(
        1,
        vec![TimelineItem::User {
            text: "older archived turn".to_owned(),
        }],
    );
    assert_eq!(shift, 1);
    assert!(state.append_user_shell_output(
        shell_id,
        ToolOutputStream::Stdout,
        "Checking merry-tui\n",
    ));

    // Reasoning deltas keep appending to the single open Thinking block (not fragmented).
    state.append_reasoning_delta("second thought");
    let thinking_blocks: Vec<&str> = state
        .timeline()
        .iter()
        .filter_map(|item| match item {
            TimelineItem::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking_blocks, vec!["first thought second thought"]);

    // Dual-running status bar shows both Agent and `!` interrupt hints.
    state.set_run_state(AgentRunState::RunningTool);
    let rendered = render_to_text(&state, 110, 20);
    assert!(
        rendered.contains("Working… · ! running (Ctrl+C stop shell · Esc stop agent)"),
        "{rendered}"
    );

    // While running `!`, a second `!` shows notice without losing draft.
    let _ = handle_key_event(plain(KeyCode::Char('!')), &mut state);
    type_text(&mut state, "git diff");
    assert_eq!(
        handle_key_event(plain(KeyCode::Enter), &mut state),
        ControllerEffect::None
    );
    assert_eq!(state.input_text(), "git diff");
    assert!(
        state
            .clipboard_feedback()
            .is_some_and(|fb| fb.message.contains("already running"))
    );

    // Ctrl+C with text selection copies; without selection stops `!` and NEVER arms quit.
    state.input_mut().select_all();
    assert_eq!(
        handle_key_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut state),
        ControllerEffect::CopyText("git diff".to_owned())
    );
    state.clear_input_selection();
    assert_eq!(
        handle_key_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut state),
        ControllerEffect::CancelUserShell
    );
    assert!(!state.is_quit_armed());

    // Esc while both Agent and `!` are active keeps stopping Agent.
    assert_eq!(
        handle_key_event(plain(KeyCode::Esc), &mut state),
        ControllerEffect::Interrupt
    );

    // Ctrl+C still stops `!` even while PermissionDock is open (Docked and MinimizedPeek).
    state.open_permission_review("req-1".to_owned(), "write file".to_owned());
    assert_eq!(
        handle_key_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut state),
        ControllerEffect::CancelUserShell
    );
    assert!(!state.is_quit_armed());
    let _ = handle_key_event(plain(KeyCode::Esc), &mut state); // minimize to peek
    assert_eq!(
        handle_key_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut state),
        ControllerEffect::CancelUserShell
    );
    state.dismiss_permission_review();

    // When Agent is idle and only `!` is running, Esc stops `!`.
    state.set_run_state(AgentRunState::WaitingForInput);
    assert_eq!(
        handle_key_event(plain(KeyCode::Esc), &mut state),
        ControllerEffect::CancelUserShell
    );

    // Removing an earlier timeline item keeps stop_feedback and handoff_distill indices aligned.
    state.set_run_state(AgentRunState::RunningTool);
    state.begin_stop_feedback();
    let _gen = state.begin_handoff_distillation();
    assert!(state.remove_timeline_item(0).is_some());
    assert!(state.complete_stop_feedback());
    assert!(state.finish_handoff_distillation(_gen, "done".to_owned()));
}

#[cfg(not(windows))]
#[tokio::test]
async fn cancellation_preserves_partial_live_output_in_timeline_and_details() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let cancel = CancellationToken::new();
    let (chunk_tx, mut chunk_rx) = mpsc::channel(8);
    let id = next_user_shell_id();
    let sink = ProcessOutputSink::new(
        ToolCallId::new("user-shell-partial-test").expect("valid id"),
        chunk_tx,
    );
    let config = crate::tui::config::TuiProcessConfig::local(crate::coding::SandboxMode::Workspace);
    let ws = workspace.path().to_path_buf();
    let run_cancel = cancel.clone();

    let mut state = test_state();
    state.start_user_shell(id, "printf 'partial-out\\n'; sleep 60");

    let task = tokio::spawn(async move {
        run_user_shell(
            id,
            "printf 'partial-out\\n'; sleep 60",
            &ws,
            &config,
            Some(sink),
            run_cancel,
        )
        .await
    });

    let chunk = tokio::time::timeout(Duration::from_secs(5), chunk_rx.recv())
        .await
        .expect("timed out waiting for partial output")
        .expect("channel closed before partial output");
    let mut projector = TuiProjector::default();
    let mut handoff_cancel = None;
    assert!(apply_controller_completion(
        ControllerCompletion::UserShellOutput {
            id,
            stream: chunk.stream,
            delta: chunk.delta,
        },
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));

    cancel.cancel();
    let capture = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancelled task timed out")
        .expect("join")
        .expect("cancelled capture");
    assert!(capture.cancelled);

    assert!(apply_controller_completion(
        ControllerCompletion::UserShellFinished {
            id,
            result: Ok(capture),
        },
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));

    // Partial output is preserved in both timeline capture and Alt+T CommandDetails, and staged.
    let saved = state
        .find_user_shell_capture(id)
        .expect("cancelled capture saved");
    assert!(saved.cancelled);
    assert!(saved.stdout.contains("partial-out"), "{:?}", saved.stdout);
    assert_eq!(card_state(&state, id), Some(UserShellContextState::Staged));
    assert_eq!(state.staged_user_shells().len(), 1);

    let effect = crate::tui::command_details::inspect_user_shell(&mut state, id);
    assert_eq!(effect, ControllerEffect::None);
    let rendered = render_to_text(&state, 100, 24);
    assert!(rendered.contains("partial-out"), "{rendered}");
}

#[test]
fn readable_card_ignores_hide_setting_preserves_ansi_indent_stderr_strip_prefix_and_hits() {
    let mut state = test_state().with_successful_command_output(false);

    // AI command hides output when show_successful_command_output == false.
    project_finished_command(&mut state, "ai-1", "echo ai-hidden", ".", "AI-SECRET-LINE");

    // User `!` command defaults expanded and ignores show_successful_command_output == false.
    let stdout = "  indented line\n\n\x1b[32mgreen-ok\x1b[0m\n";
    let stderr = "stderr failure line\n";
    let id = finish_shell(&mut state, "cargo test", Some(101), false, stdout, stderr);

    let size = Size::new(96, 26);
    let buf = draw_buffer(&mut state, size);
    let text = rendered_buffer_text(&buf);
    assert!(!text.contains("AI-SECRET-LINE"), "{text}");
    assert!(text.contains("▾ ! cargo test"), "{text}");
    assert!(text.contains("exit 101"), "{text}");
    assert!(text.contains("[● 待 发 送  ×]"), "{text}");
    assert!(text.contains("▎   indented line"), "{text}");
    assert!(text.contains("▎ green-ok"), "{text}");
    assert!(text.contains("── stderr ─"), "{text}");
    assert!(text.contains("▎ stderr failure line"), "{text}");
    assert_eq!(
        find_cell_style(&buf, "green-ok").and_then(|s| s.fg),
        Some(Color::Green)
    );
    assert_eq!(
        find_cell_style(&buf, "stderr failure line").and_then(|s| s.fg),
        state.theme().color(SemanticColor::Error)
    );

    // Drag-copy across rail lines strips the `  ▎ ` prefix cleanly.
    let start = point_in_buffer(&buf, "indented line");
    let end = point_in_buffer(&buf, "green-ok");
    let copied = drag_mouse(&mut state, size, start, Position::new(end.x + 8, end.y));
    match copied {
        ControllerEffect::CopyText(value) => {
            assert!(
                !value.contains('▎'),
                "rail prefix must be stripped: {value:?}"
            );
            assert!(value.contains("indented line"), "{value:?}");
            assert!(value.contains("green-ok"), "{value:?}");
        }
        other => panic!("expected CopyText from drag selection, got {other:?}"),
    }

    // Clicking `×` inside `[● 待发送 ×]` unstages without starting drag selection and flips to `[local · + 引用]`.
    let chip_pos = point_in_buffer(&buf, "×]");
    assert_eq!(
        click_mouse(&mut state, size, chip_pos),
        ControllerEffect::None
    );
    assert!(state.text_selection().is_none());
    assert!(state.staged_user_shells().is_empty());
    assert_eq!(card_state(&state, id), Some(UserShellContextState::Local));

    let local_buf = draw_buffer(&mut state, size);
    let local_text = rendered_buffer_text(&local_buf);
    assert!(local_text.contains("[local · + 引 用 ]"), "{local_text}");

    // Clicking `[local · + 引用]` inserts highlighted `[! cargo test]` chip into Composer.
    let quote_pos = point_in_buffer(&local_buf, "[local · +");
    assert_eq!(
        click_mouse(&mut state, size, quote_pos),
        ControllerEffect::None
    );
    assert!(state.input_text().contains("[! cargo test]"));
    let quoted_buf = draw_buffer(&mut state, size);
    let chip_style = find_cell_style(&quoted_buf, "[! cargo test]").expect("chip rendered");
    assert_eq!(chip_style.fg, state.theme().color(SemanticColor::Status));
    assert!(chip_style.add_modifier.contains(Modifier::BOLD));

    // Long finished output shows 22 inline lines + `[Alt+T 查看全文]` footer; clicking it opens CommandDetails locally.
    let long_stdout = (1..=30)
        .map(|i| format!("line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let long_id = finish_shell(&mut state, "seq 30", Some(0), false, &long_stdout, "");
    let long_buf = draw_buffer(&mut state, Size::new(100, 34));
    let long_text = rendered_buffer_text(&long_buf);
    assert!(long_text.contains("line-22"), "{long_text}");
    assert!(!long_text.contains("line-23"), "{long_text}");
    assert!(long_text.contains("+8 more lines"), "{long_text}");
    assert!(long_text.contains("查 看 全 文 ]"), "{long_text}");

    let inspect_pos = point_in_buffer(&long_buf, "查 看 全 文 ]");
    let inspect_effect = click_mouse(&mut state, Size::new(100, 34), inspect_pos);
    assert_eq!(inspect_effect, ControllerEffect::None);
    assert!(matches!(
        state.overlay(),
        Some(Overlay::CommandDetails(CommandDetails { .. }))
    ));
    let details_buf = draw_buffer(&mut state, Size::new(110, 28));
    let details_text = rendered_buffer_text(&details_buf);
    assert!(details_text.contains("! Command"), "{details_text}");
    assert!(details_text.contains("! seq 30"), "{details_text}");
    assert!(details_text.contains("[× 移 出 待 发 ]"), "{details_text}");

    // Pressing `x` inside CommandDetails unstages the shell and flips chip to `[+ 引用]`.
    assert_eq!(
        handle_key_event(plain(KeyCode::Char('x')), &mut state),
        ControllerEffect::None
    );
    assert_eq!(
        card_state(&state, long_id),
        Some(UserShellContextState::Local)
    );
    let after_x = render_to_text(&state, 110, 28);
    assert!(after_x.contains("[+ 引 用 ]"), "{after_x}");

    // Pressing `a` inside CommandDetails quotes into Composer and closes the modal.
    assert_eq!(
        handle_key_event(plain(KeyCode::Char('a')), &mut state),
        ControllerEffect::None
    );
    assert!(state.overlay().is_none());
    assert!(state.input_text().contains("[! seq 30]"));
}

#[test]
fn unified_dock_navigation_clear_shell_and_submit_dedup_into_user_message() {
    let mut state = test_state();
    state.update_queue_preview(queued_inputs(&["follow-up message"], false));
    let s1 = finish_shell(&mut state, "git status", Some(0), false, "M a.rs\n", "");
    let s2 = finish_shell(&mut state, "cargo check", Some(0), false, "ok\nline2\n", "");

    let size = Size::new(100, 28);
    let buf = draw_buffer(&mut state, size);
    let text = rendered_buffer_text(&buf);
    assert!(
        text.contains("Pending · 1 message · 2 shell outputs"),
        "{text}"
    );
    assert!(text.contains("[Clear shell]"), "{text}");
    assert!(text.contains("! git status (exit 0 · 1 line)"), "{text}");
    assert!(text.contains("! cargo check (exit 0 · 2 lines)"), "{text}");
    assert!(text.contains("[view]"), "{text}");
    assert!(text.contains("1. follow-up message"), "{text}");

    // Alt+Up navigates across staged shells and queued messages; `v` inspects locally; `x` unstages.
    assert_eq!(
        handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut state),
        ControllerEffect::None
    );
    assert!(state.is_pending_dock_focused());
    assert_eq!(
        handle_key_event(plain(KeyCode::Char('v')), &mut state),
        ControllerEffect::None
    );
    assert!(matches!(state.overlay(), Some(Overlay::CommandDetails(_))));
    state.close_overlay();

    // Focus dock, move to 2nd shell (`cargo check`), press `x` -> unstages to Local.
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut state);
    let _ = handle_key_event(plain(KeyCode::Down), &mut state);
    assert_eq!(
        handle_key_event(plain(KeyCode::Char('x')), &mut state),
        ControllerEffect::None
    );
    assert_eq!(state.staged_user_shells().len(), 1);
    assert_eq!(card_state(&state, s2), Some(UserShellContextState::Local));
    assert_eq!(card_state(&state, s1), Some(UserShellContextState::Staged));

    // Clicking `[Clear shell]` unstages remaining staged shells.
    let _ = handle_key_event(plain(KeyCode::Esc), &mut state);
    let clear_buf = draw_buffer(&mut state, size);
    let clear_pos = point_in_buffer(&clear_buf, "[Clear shell]");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(clear_pos), size, &mut state),
        ControllerEffect::None
    );
    assert!(!state.has_staged_user_shells());
    assert_eq!(card_state(&state, s1), Some(UserShellContextState::Local));

    // Re-stage s1 and ALSO insert inline quote for s1 + prose -> submit deduplicates by UserShellId!
    let s3 = finish_shell(&mut state, "echo dup", Some(0), false, "UNIQUE-BODY\n", "");
    assert!(state.insert_shell_quote(s3));
    type_text(&mut state, "check this");
    let sub = match handle_key_event(plain(KeyCode::Enter), &mut state) {
        ControllerEffect::Submit(sub) => sub,
        other => panic!("expected Submit, got {other:?}"),
    };
    assert_eq!(
        sub.text.matches("UNIQUE-BODY").count(),
        1,
        "staged + inline ShellOutput for same UserShellId must deduplicate: {}",
        sub.text
    );
    assert!(sub.text.contains("check this"));
    assert!(!sub.history_text.contains("UNIQUE-BODY"));
    assert!(sub.history_text.contains("check this"));
    assert!(!state.has_staged_user_shells());
    assert_eq!(card_state(&state, s3), Some(UserShellContextState::Sent));

    // Empty prose + staged shell still submits cleanly without polluting history_text.
    let s4 = finish_shell(&mut state, "echo solo", Some(0), false, "SOLO-OUT\n", "");
    assert_eq!(state.input_text(), "");
    let solo = match handle_key_event(plain(KeyCode::Enter), &mut state) {
        ControllerEffect::Submit(sub) => sub,
        other => panic!("expected Submit for empty prose + staged shell, got {other:?}"),
    };
    assert!(solo.text.contains("SOLO-OUT"));
    assert!(solo.history_text.trim().is_empty());
    assert!(!state.has_staged_user_shells());
    assert_eq!(card_state(&state, s4), Some(UserShellContextState::Sent));

    // Verify `CommandDetails` opens LocalCaptured directly without loading state.
    assert_eq!(
        crate::tui::command_details::inspect_user_shell(&mut state, s4),
        ControllerEffect::None
    );
    assert!(matches!(
        state.overlay(),
        Some(Overlay::CommandDetails(CommandDetails { .. }))
    ));
    let details_rendered = render_to_text(&state, 100, 24);
    assert!(details_rendered.contains("SOLO-OUT"), "{details_rendered}");
    assert!(
        !details_rendered.contains("Loading captured output"),
        "{details_rendered}"
    );
}

#[test]
fn running_card_shows_rolling_tail_budget_of_14_lines() {
    let mut state = test_state();
    let id = next_user_shell_id();
    state.start_user_shell(id, "tail -f app.log");
    let many_lines = (1..=20)
        .map(|i| format!("log-row-{i:02}\n"))
        .collect::<String>();
    assert!(state.append_user_shell_output(id, ToolOutputStream::Stdout, &many_lines));

    let rendered = render_to_text(&state, 96, 26);
    assert!(rendered.contains("(+6 earlier lines)"), "{rendered}");
    assert!(!rendered.contains("log-row-06"), "{rendered}");
    assert!(rendered.contains("log-row-07"), "{rendered}");
    assert!(rendered.contains("log-row-20"), "{rendered}");
}

#[tokio::test]
async fn disabled_process_config_displays_diagnostic_without_losing_shell_draft() {
    let workspace = tempfile::tempdir().expect("workspace");
    let state_dir = tempfile::tempdir().expect("state_dir");
    let provider = TuiProviderConfig::from_provider(
        std::sync::Arc::new(crate::testing::ScriptedProvider::new(Vec::new())),
        crate::testing::model_name(),
    );
    let config = TuiConfig::new(workspace.path(), state_dir.path(), provider)
        .with_process(TuiProcessConfig::disabled());
    let session_store = TuiSessionStore::new(state_dir.path().join("sessions"));
    let mut session = start_tui_runtime_session_with_config(
        &config,
        session_store,
        SessionPickerSelection::New,
        &TuiPreferences::default(),
    )
    .await
    .ok()
    .expect("session starts");

    let mut state = test_state();
    let history_store = InputHistoryStore::for_workspace(state_dir.path(), workspace.path());
    let mut warned = false;
    let (tx, _rx) = mpsc::channel(8);
    let mut active = None;

    let _ = handle_key_event(plain(KeyCode::Char('!')), &mut state);
    type_text(&mut state, "echo blocked");
    let cmd = match handle_key_event(plain(KeyCode::Enter), &mut state) {
        ControllerEffect::RunUserShell(cmd) => cmd,
        other => panic!("expected RunUserShell, got {other:?}"),
    };

    dispatch_run_user_shell(
        cmd,
        &session,
        &mut state,
        InputHistoryController {
            store: &history_store,
            warning_shown: &mut warned,
        },
        &tx,
        &mut active,
    )
    .await;

    assert!(active.is_none());
    assert!(!state.is_running_user_shell());
    assert!(state.is_shell_mode());
    assert_eq!(state.input_text(), "echo blocked");
    assert!(state.timeline().iter().any(|item| matches!(
        item,
        TimelineItem::Diagnostic { body, .. }
            if body == "shell process execution is disabled in this session"
    )));
    session.discard_if_empty().await;
}
