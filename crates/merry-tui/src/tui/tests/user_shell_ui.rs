use super::{
    click_mouse, draft_image, drag_mouse, draw_buffer, find_cell_style, focus_dock_at,
    point_in_buffer, press, press_mod, project_finished_command, queued_inputs,
    rendered_buffer_text, test_state,
};
use crate::tui::{
    command_details::{CommandDetails, inspect_user_shell},
    config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
    controller::{
        ControllerCompletion as CC, ControllerEffect as E, InputHistoryController,
        apply_controller_completion, handle_mouse_input, handle_paste_event,
        persist_submitted_input_history,
        user_shell::{ActiveUserShell, dispatch_run_user_shell},
    },
    input::TuiSubmission,
    input_history_store::InputHistoryStore,
    overlay::Overlay,
    preferences::TuiPreferences,
    projector::TuiProjector,
    render::{cockpit_rects, composer_text_rect, render_to_text},
    runtime::{TuiRuntimeSession, start_tui_runtime_session_with_config},
    session_list::TuiSessionStore,
    session_picker::SessionPickerSelection,
    state::{TimelineItem, TuiState},
    text_interaction::MouseInput,
    theme::SemanticColor as C,
    user_shell::{LocalShellCapture, UserShellContextState as S, UserShellId, next_user_shell_id},
};
use crossterm::event::{KeyCode as K, KeyModifiers as M};
use merry::{
    events::{AgentRunState, ToolOutputStream as Stream},
    process::{
        ProcessActionIntent, ProcessRunner, ProcessRunnerContext, ProcessRunnerError,
        ProcessRunnerFuture,
    },
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Size},
    style::{Color, Modifier},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Notify, mpsc};

fn type_text(s: &mut TuiState, text: &str) {
    for ch in text.chars() {
        let _ = press(s, K::Char(ch));
    }
}

fn ctrl(s: &mut TuiState, ch: char) -> E {
    press_mod(s, K::Char(ch), M::CONTROL)
}

fn has_all(haystack: &str, needles: &[&str]) {
    for n in needles {
        assert!(haystack.contains(n), "missing {n:?} in:\n{haystack}");
    }
}

fn click_txt(s: &mut TuiState, sz: Size, buf: &Buffer, needle: &str) -> E {
    click_mouse(s, sz, point_in_buffer(buf, needle))
}

fn enter_submit(s: &mut TuiState) -> TuiSubmission {
    match press(s, K::Enter) {
        E::Submit(sub) => sub,
        other => panic!("expected Submit, got {other:?}"),
    }
}

fn finish_shell(
    s: &mut TuiState,
    cmd: &str,
    code: Option<i32>,
    out: &str,
    err: &str,
) -> UserShellId {
    let id = next_user_shell_id();
    s.start_user_shell(id, cmd);
    let cap = LocalShellCapture {
        id,
        command: cmd.into(),
        cwd: ".".into(),
        exit_code: code,
        cancelled: false,
        elapsed_ms: 140,
        stdout: out.into(),
        stderr: err.into(),
        stdout_truncated: false,
        stderr_truncated: false,
        log_path: None,
    };
    s.finish_user_shell(id, Ok(cap));
    id
}

fn card_state(s: &TuiState, id: UserShellId) -> Option<S> {
    s.timeline().iter().rev().find_map(|item| match item {
        TimelineItem::Command { view } if view.user_shell_id() == Some(id) => {
            view.user_shell_state()
        }
        _ => None,
    })
}

async fn start_shell_harness(
    proc_cfg: TuiProcessConfig,
    cmd: &str,
    tx: &mpsc::Sender<CC>,
    s: &mut TuiState,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    TuiRuntimeSession,
    Option<ActiveUserShell>,
) {
    let (ws, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let prov = TuiProviderConfig::from_provider(
        Arc::new(crate::testing::ScriptedProvider::new(Vec::new())),
        crate::testing::model_name(),
    );
    let cfg = TuiConfig::new(ws.path(), dir.path(), prov).with_process(proc_cfg);
    let store = TuiSessionStore::new(dir.path().join("sessions"));
    let sess = start_tui_runtime_session_with_config(
        &cfg,
        store,
        SessionPickerSelection::New,
        &TuiPreferences::default(),
    )
    .await
    .ok()
    .expect("session starts");
    let hist = InputHistoryStore::for_workspace(dir.path(), ws.path());
    let (mut warned, mut active) = (false, None);
    let hc = InputHistoryController {
        store: &hist,
        warning_shown: &mut warned,
    };
    dispatch_run_user_shell(cmd.into(), &sess, s, hc, tx, &mut active).await;
    (ws, dir, sess, active)
}

#[test]
fn shell_mode_enter_prompt_flip_backspace_esc_image_exit_and_submit() {
    let mut s = test_state();
    let sz = Size::new(90, 24);

    assert_eq!(press_mod(&mut s, K::Char('!'), M::SHIFT), E::None);
    assert!(s.is_shell_mode() && s.input_text().is_empty());
    assert_eq!(s.composer_title(80), " Shell · Enter runs · Esc exits ");

    let buf = draw_buffer(&mut s, sz);
    assert!(rendered_buffer_text(&buf).contains("Run a shell command…"));
    let tr = composer_text_rect(cockpit_rects(sz, &s).input);
    let p = &buf[(tr.x - 2, tr.y)];
    assert_eq!(
        (p.symbol(), p.style().fg),
        ("!", s.theme().color(C::Warning))
    );
    assert!(p.style().add_modifier.contains(Modifier::BOLD));

    // Pasting an image while in Shell mode exits Shell mode cleanly.
    s.insert_input_image(draft_image(1)).expect("insert image");
    assert!(!s.is_shell_mode());
    s.clear_input();

    // Backspace on empty shell input exits back to `❯`.
    let _ = press(&mut s, K::Char('!'));
    assert_eq!(press(&mut s, K::Backspace), E::None);
    assert!(!s.is_shell_mode());
    assert_eq!(draw_buffer(&mut s, sz)[(tr.x - 2, tr.y)].symbol(), "❯");

    // Enter on whitespace shell input exits without spawning; Esc preserves typed text.
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "   ");
    assert_eq!(press(&mut s, K::Enter), E::None);
    assert!(!s.is_shell_mode() && s.input_text().is_empty());

    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "git status");
    assert_eq!(press(&mut s, K::Esc), E::None);
    assert!(!s.is_shell_mode() && s.input_text() == "git status");

    // Non-empty Enter runs immediately and resets to empty normal `❯`.
    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cargo check");
    assert_eq!(
        press(&mut s, K::Enter),
        E::RunUserShell("cargo check".into())
    );
    assert!(!s.is_shell_mode() && s.input_text().is_empty());
}

#[test]
fn leading_space_escapes_bang_and_large_paste_executes_expanded_command() {
    let mut s = test_state();
    type_text(&mut s, " !foo");
    assert!(!s.is_shell_mode() && s.input_text() == " !foo");
    assert_eq!(enter_submit(&mut s).text, " !foo");

    assert_eq!(handle_paste_event(" !bar", &mut s), E::None);
    assert!(!s.is_shell_mode());
    s.clear_input();

    let body = format!("echo {}", "a".repeat(280));
    assert_eq!(handle_paste_event(&format!("!{body}"), &mut s), E::None);
    assert!(s.is_shell_mode() && s.input_text().starts_with("[pasted "));
    assert_eq!(press(&mut s, K::Enter), E::RunUserShell(body));
    assert!(!s.is_shell_mode());
}

#[test]
fn history_recall_up_down_and_ctrl_r_absorb_leading_bang_into_shell_mode() {
    let mut s = test_state();
    s.record_input_history("explain this");
    s.record_input_history("!cargo test -p merry-tui");

    assert_eq!(press(&mut s, K::Up), E::None);
    assert!(s.is_shell_mode() && s.input_text() == "cargo test -p merry-tui");
    assert_eq!(press(&mut s, K::Up), E::None);
    assert!(!s.is_shell_mode() && s.input_text() == "explain this");
    let _ = press(&mut s, K::Down);
    assert!(s.is_shell_mode() && s.input_text() == "cargo test -p merry-tui");
    let _ = press(&mut s, K::Down);
    assert!(!s.is_shell_mode() && s.input_text().is_empty());

    let _ = ctrl(&mut s, 'r');
    type_text(&mut s, "cargo test");
    let _ = press(&mut s, K::Enter);
    assert!(s.is_shell_mode() && s.input_text() == "cargo test -p merry-tui");
}

#[tokio::test]
async fn history_store_keeps_bang_command_and_omits_shell_output_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let store = InputHistoryStore::for_workspace(dir.path(), dir.path());
    let (mut s, mut warned) = (test_state(), false);
    persist_submitted_input_history(&store, &mut s, "!git status -sb", &mut warned).await;

    let id = finish_shell(
        &mut s,
        "git status -sb",
        Some(0),
        "M a.rs\nHUGE-STDOUT\n",
        "",
    );
    assert!(s.unstage_user_shell(id) && s.insert_shell_quote(id));
    type_text(&mut s, "please inspect");
    let sub = enter_submit(&mut s);
    assert!(sub.text.contains("HUGE-STDOUT") && !sub.history_text.contains("HUGE-STDOUT"));
    assert!(sub.history_text.contains("please inspect"));

    persist_submitted_input_history(&store, &mut s, &sub.history_text, &mut warned).await;
    let loaded = store.load().await;
    assert_eq!(loaded[0], "!git status -sb");
    assert!(loaded.iter().all(|e| !e.contains("HUGE-STDOUT")));
}

#[test]
fn active_run_concurrency_preserves_thinking_phase_archive_indices_and_interrupt_precedence() {
    let mut s = test_state();
    s.set_run_state(AgentRunState::RunningModel);
    s.append_reasoning_delta("first thought ");
    assert_eq!(s.active_phase_label(), "Thinking…");

    let sid = next_user_shell_id();
    s.start_user_shell(sid, "cargo check");
    assert_eq!(s.active_phase_label(), "Thinking…");

    // Prepending archived items shifts indices, yet opaque UserShellId still updates.
    s.set_unloaded_archive_segments(vec![1]);
    let old = vec![TimelineItem::User {
        text: "older".into(),
    }];
    assert_eq!(s.prepend_archived_segment_items(1, old), 1);
    assert!(s.append_user_shell_output(sid, Stream::Stdout, "Checking merry-tui\n"));

    // Reasoning deltas keep appending to the single open Thinking block.
    s.append_reasoning_delta("second thought");
    let blocks: Vec<_> = s
        .timeline()
        .iter()
        .filter_map(|i| match i {
            TimelineItem::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(blocks, vec!["first thought second thought"]);

    // Dual-running status bar shows both Agent and `!` interrupt hints.
    s.set_run_state(AgentRunState::RunningTool);
    has_all(
        &render_to_text(&s, 110, 20),
        &["Working… · ! running (Ctrl+C stop shell · Esc stop agent)"],
    );

    // Second `!` while running keeps draft and shows feedback.
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "git diff");
    assert_eq!(press(&mut s, K::Enter), E::None);
    assert_eq!(s.input_text(), "git diff");
    assert!(
        s.clipboard_feedback()
            .is_some_and(|fb| fb.message.contains("already running"))
    );

    // Ctrl+C copies selection; without selection stops `!` and never arms quit; Esc stops Agent.
    s.input_mut().select_all();
    assert_eq!(ctrl(&mut s, 'c'), E::CopyText("git diff".into()));
    s.clear_input_selection();
    assert_eq!(ctrl(&mut s, 'c'), E::CancelUserShell);
    assert!(!s.is_quit_armed());
    assert_eq!(press(&mut s, K::Esc), E::Interrupt);

    // Ctrl+C still stops `!` while PermissionDock is open (Docked and MinimizedPeek).
    s.open_permission_review("req-1".into(), "write file".into());
    assert_eq!(ctrl(&mut s, 'c'), E::CancelUserShell);
    assert!(!s.is_quit_armed());
    let _ = press(&mut s, K::Esc);
    assert_eq!(ctrl(&mut s, 'c'), E::CancelUserShell);
    s.dismiss_permission_review();

    // Idle Agent + running `!`: Esc stops `!`.
    s.set_run_state(AgentRunState::WaitingForInput);
    assert_eq!(press(&mut s, K::Esc), E::CancelUserShell);

    // Removing an earlier item keeps stop_feedback and handoff_distill indices aligned.
    s.set_run_state(AgentRunState::RunningTool);
    s.begin_stop_feedback();
    let dgen = s.begin_handoff_distillation();
    assert!(s.remove_timeline_item(0).is_some());
    assert!(s.complete_stop_feedback() && s.finish_handoff_distillation(dgen, "done".into()));
}

#[test]
fn cancelled_completion_preserves_streamed_partial_output_in_timeline_and_details() {
    let mut s = test_state();
    let (mut proj, mut hcancel) = (TuiProjector::default(), None);
    let id = next_user_shell_id();
    let cmd = "printf 'partial-out\\n'; sleep 60";
    s.start_user_shell(id, cmd);

    let out = CC::UserShellOutput {
        id,
        stream: Stream::Stdout,
        delta: "partial-out\n".into(),
    };
    assert!(apply_controller_completion(
        out,
        &mut s,
        &mut proj,
        &mut hcancel
    ));
    let cap = LocalShellCapture {
        id,
        command: cmd.into(),
        cwd: ".".into(),
        exit_code: None,
        cancelled: true,
        elapsed_ms: 140,
        stdout: String::new(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        log_path: None,
    };
    let done = CC::UserShellFinished {
        id,
        result: Ok(cap),
    };
    assert!(apply_controller_completion(
        done,
        &mut s,
        &mut proj,
        &mut hcancel
    ));

    let saved = s
        .find_user_shell_capture(id)
        .expect("cancelled capture saved");
    assert!(saved.cancelled && saved.stdout.contains("partial-out"));
    assert_eq!(
        (card_state(&s, id), s.staged_user_shells().len()),
        (Some(S::Staged), 1)
    );
    assert_eq!(inspect_user_shell(&mut s, id), E::None);
    assert!(render_to_text(&s, 100, 24).contains("partial-out"));
}

#[test]
fn readable_card_ignores_hide_setting_preserves_ansi_indent_stderr_multiline_header_and_hits() {
    let mut s = test_state().with_successful_command_output(false);
    project_finished_command(&mut s, "ai-1", "echo ai-hidden", ".", "AI-SECRET-LINE");

    let out = "  indented line\n\n\x1b[32mgreen-ok\x1b[0m\n";
    let id = finish_shell(&mut s, "cargo test", Some(101), out, "stderr fail\n");
    let sz = Size::new(96, 26);
    let buf = draw_buffer(&mut s, sz);
    let text = rendered_buffer_text(&buf);
    has_all(
        &text,
        &[
            "▾ ! cargo test",
            "exit 101",
            "[queued ×]",
            "▎   indented line",
            "▎ green-ok",
            "── stderr ─",
            "▎ stderr fail",
        ],
    );
    assert!(!text.contains("AI-SECRET-LINE") && !text.contains('●') && !text.contains("local ·"));
    let queued_style = find_cell_style(&buf, "[queued ×]").expect("queued chip");
    assert_eq!(queued_style.fg, s.theme().color(C::Muted));
    assert!(!queued_style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(
        find_cell_style(&buf, "green-ok").and_then(|st| st.fg),
        Some(Color::Green)
    );
    assert_eq!(
        find_cell_style(&buf, "stderr fail").and_then(|st| st.fg),
        s.theme().color(C::Error)
    );

    // Drag-copy across rail lines strips the `  ▎ ` prefix cleanly.
    let p0 = point_in_buffer(&buf, "indented line");
    let p1 = point_in_buffer(&buf, "green-ok");
    match drag_mouse(&mut s, sz, p0, Position::new(p1.x + 8, p1.y)) {
        E::CopyText(v) => {
            assert!(!v.contains('▎') && v.contains("indented line") && v.contains("green-ok"))
        }
        other => panic!("expected CopyText, got {other:?}"),
    }

    // Clicking `[queued ×]` unstages without drag selection; clicking `[+ quote]` quotes chip.
    assert_eq!(click_txt(&mut s, sz, &buf, "[queued ×]"), E::None);
    assert!(s.text_selection().is_none() && s.staged_user_shells().is_empty());
    assert_eq!(card_state(&s, id), Some(S::Local));
    let lbuf = draw_buffer(&mut s, sz);
    let ltxt = rendered_buffer_text(&lbuf);
    assert!(ltxt.contains("[+ quote]") && !ltxt.contains("local ·"));
    let quote_style = find_cell_style(&lbuf, "[+ quote]").expect("quote chip");
    assert_eq!(quote_style.fg, s.theme().color(C::Focus));
    assert!(!quote_style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(click_txt(&mut s, sz, &lbuf, "[+ quote]"), E::None);
    assert!(s.input_text().contains("[! cargo test]"));
    let cstyle = find_cell_style(&draw_buffer(&mut s, sz), "[! cargo test]").expect("chip");
    assert_eq!(cstyle.fg, s.theme().color(C::Status));
    assert!(cstyle.add_modifier.contains(Modifier::BOLD));

    // Multiline `!` command collapses `\n` in 1-row header and keeps right chip hit-testable.
    let mid = finish_shell(&mut s, "echo one\necho two", Some(0), "one\ntwo\n", "");
    let mbuf = draw_buffer(&mut s, sz);
    let (hpos, cpos) = (
        point_in_buffer(&mbuf, "! echo one ↵ echo two"),
        point_in_buffer(&mbuf, "[queued ×]"),
    );
    assert_eq!(cpos.y, hpos.y);
    assert_eq!(click_mouse(&mut s, sz, cpos), E::None);
    assert_eq!(card_state(&s, mid), Some(S::Local));

    // Long finished output shows 22 inline lines + `[Alt+T full]`; click opens locally.
    let long_out = (1..=30)
        .map(|i| format!("line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let lid = finish_shell(&mut s, "seq 30", Some(0), &long_out, "");
    let lsz = Size::new(100, 34);
    let fbuf = draw_buffer(&mut s, lsz);
    let ftxt = rendered_buffer_text(&fbuf);
    has_all(&ftxt, &["line-22", "+8 more lines", "full]"]);
    assert!(!ftxt.contains("line-23"));

    assert_eq!(click_txt(&mut s, lsz, &fbuf, "full]"), E::None);
    assert!(matches!(
        s.overlay(),
        Some(Overlay::CommandDetails(CommandDetails { .. }))
    ));
    let dbuf = draw_buffer(&mut s, Size::new(110, 28));
    has_all(
        &rendered_buffer_text(&dbuf),
        &["! Command", "! seq 30", "[Unstage]"],
    );
    assert_eq!(
        find_cell_style(&dbuf, "[Unstage]").and_then(|st| st.fg),
        s.theme().color(C::Muted)
    );

    // `x` inside CommandDetails unstages -> `[+ Quote]`; `a` quotes into Composer and closes.
    assert_eq!(press(&mut s, K::Char('x')), E::None);
    assert_eq!(card_state(&s, lid), Some(S::Local));
    assert!(render_to_text(&s, 110, 28).contains("[+ Quote]"));
    assert_eq!(press(&mut s, K::Char('a')), E::None);
    assert!(s.overlay().is_none() && s.input_text().contains("[! seq 30]"));
}

#[test]
fn unified_dock_navigation_mixed_scroll_clear_shell_and_submit_dedup() {
    let mut s = test_state();
    s.update_queue_preview(queued_inputs(&["follow-up 1", "follow-up 2"], false));
    let s1 = finish_shell(&mut s, "git status", Some(0), "M a.rs\n", "");
    let s2 = finish_shell(&mut s, "cargo check", Some(0), "ok\nline2\n", "");
    let s3 = finish_shell(&mut s, "git diff --stat", Some(0), "1 file\n", "");

    // 3 staged shells + 2 queued messages = 5 rows (> MAX_PENDING_VISIBLE_ITEMS = 4).
    let sz = Size::new(100, 28);
    let dock_buf = draw_buffer(&mut s, sz);
    has_all(
        &rendered_buffer_text(&dock_buf),
        &[
            "Pending · 2 messages · 3 shell outputs",
            "[Clear shell]",
            "! git status (exit 0 · 1 line)",
            "! cargo check (exit 0 · 2 lines)",
            "[view]",
        ],
    );
    let clear_style = find_cell_style(&dock_buf, "[Clear shell]").expect("clear chip");
    assert_eq!(clear_style.fg, s.theme().color(C::Muted));
    assert!(!clear_style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(
        find_cell_style(&dock_buf, "! git status").and_then(|st| st.fg),
        s.theme().color(C::Focus)
    );
    assert_eq!(
        find_cell_style(&dock_buf, "git status (exit 0").and_then(|st| st.fg),
        s.theme().color(C::TextSecondary)
    );
    assert_eq!(
        find_cell_style(&dock_buf, "(exit 0 · 1 line)").and_then(|st| st.fg),
        s.theme().color(C::Muted)
    );

    // Alt+Up scrolls past MAX_PENDING_VISIBLE_ITEMS across mixed shells + queued messages.
    focus_dock_at(&mut s, 4);
    let f = s.pending_dock_focus();
    assert_eq!((f.selected, f.scroll_offset), (4, 1));
    has_all(
        &render_to_text(&s, 100, 28),
        &["▸ 2. follow-up 2", "↑ 1 above"],
    );
    assert_eq!(press(&mut s, K::Esc), E::None);

    // `v` opens CommandDetails for selected shell; `x` unstages second shell.
    focus_dock_at(&mut s, 0);
    assert_eq!(press(&mut s, K::Char('v')), E::None);
    assert!(matches!(s.overlay(), Some(Overlay::CommandDetails(_))));
    s.close_overlay();

    focus_dock_at(&mut s, 1);
    assert_eq!(press(&mut s, K::Char('x')), E::None);
    assert_eq!(
        (
            s.staged_user_shells().len(),
            card_state(&s, s2),
            card_state(&s, s1)
        ),
        (2, Some(S::Local), Some(S::Staged))
    );

    // Clicking `[Clear shell]` unstages remaining staged shells.
    let _ = press(&mut s, K::Esc);
    let cpos = point_in_buffer(&draw_buffer(&mut s, sz), "[Clear shell]");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(cpos), sz, &mut s),
        E::None
    );
    assert!(s.staged_user_shells().is_empty());
    assert_eq!(
        (card_state(&s, s1), card_state(&s, s3)),
        (Some(S::Local), Some(S::Local))
    );

    // Staged + inline quote for same UserShellId deduplicates on Submit and flips to Sent.
    let dup = finish_shell(&mut s, "echo dup", Some(0), "UNIQUE-BODY\n", "");
    assert!(s.insert_shell_quote(dup));
    type_text(&mut s, "check this");
    let sub = enter_submit(&mut s);
    assert_eq!(sub.text.matches("UNIQUE-BODY").count(), 1, "{}", sub.text);
    assert!(sub.text.contains("check this") && !sub.history_text.contains("UNIQUE-BODY"));
    assert!(sub.history_text.contains("check this") && s.staged_user_shells().is_empty());
    assert_eq!(card_state(&s, dup), Some(S::Sent));

    // Empty-output staged shell renders `(exit 0 · no output)` instead of `0 lines`;
    // after submit, its timeline card switches to calm `[sent · + quote]`.
    let empty_id = finish_shell(&mut s, "true", Some(0), "", "");
    let empty_text = rendered_buffer_text(&draw_buffer(&mut s, sz));
    assert!(
        empty_text.contains("! true (exit 0 · no output)") && !empty_text.contains("0 lines"),
        "{empty_text}"
    );
    let _ = enter_submit(&mut s);
    assert_eq!(card_state(&s, empty_id), Some(S::Sent));
    let sent_buf = draw_buffer(&mut s, sz);
    let sent_style = find_cell_style(&sent_buf, "[sent · + quote]").expect("sent chip");
    assert_eq!(sent_style.fg, s.theme().color(C::Muted));
    assert!(!sent_style.add_modifier.contains(Modifier::BOLD));

    // Empty prose + staged shell submits cleanly and opens locally without loading state.
    let solo_id = finish_shell(&mut s, "echo solo", Some(0), "SOLO-OUT\n", "");
    let solo = enter_submit(&mut s);
    assert!(solo.text.contains("SOLO-OUT") && solo.history_text.trim().is_empty());
    assert!(s.staged_user_shells().is_empty() && card_state(&s, solo_id) == Some(S::Sent));
    assert_eq!(inspect_user_shell(&mut s, solo_id), E::None);
    let det = render_to_text(&s, 100, 24);
    assert!(det.contains("SOLO-OUT") && !det.contains("Loading captured output"));
}

#[test]
fn running_card_shows_rolling_tail_budget_of_14_lines() {
    let mut s = test_state();
    let id = next_user_shell_id();
    s.start_user_shell(id, "tail -f app.log");
    let lines: String = (1..=20).map(|i| format!("log-row-{i:02}\n")).collect();
    assert!(s.append_user_shell_output(id, Stream::Stdout, &lines));
    let out = render_to_text(&s, 96, 26);
    has_all(&out, &["(+6 earlier lines)", "log-row-07", "log-row-20"]);
    assert!(!out.contains("log-row-06"));
}

#[tokio::test]
async fn disabled_process_config_displays_diagnostic_without_losing_shell_draft() {
    let mut s = test_state();
    let (tx, _rx) = mpsc::channel(8);
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "echo blocked");
    let E::RunUserShell(cmd) = press(&mut s, K::Enter) else {
        panic!("expected RunUserShell")
    };
    let (_ws, _dir, mut sess, active) =
        start_shell_harness(TuiProcessConfig::disabled(), &cmd, &tx, &mut s).await;

    assert!(active.is_none() && !s.is_running_user_shell() && s.is_shell_mode());
    assert_eq!(s.input_text(), "echo blocked");
    let ok = s.timeline().iter().any(|i| matches!(
        i, TimelineItem::Diagnostic { body, .. } if body == "shell process execution is disabled in this session"
    ));
    assert!(ok);
    sess.discard_if_empty().await;
}

#[tokio::test]
async fn shutdown_completes_promptly_when_completion_channel_is_full_and_unconsumed() {
    struct NoisyRunner(Arc<Notify>);
    impl ProcessRunner for NoisyRunner {
        fn run<'a>(
            &'a self,
            _: ProcessActionIntent,
            ctx: ProcessRunnerContext,
        ) -> ProcessRunnerFuture<'a> {
            let emitted = Arc::clone(&self.0);
            Box::pin(async move {
                if let Some(sink) = ctx.output_sink() {
                    sink.emit(Stream::Stdout, b"noise\n");
                }
                emitted.notify_one();
                ctx.cancellation_token().cancelled().await;
                Err(ProcessRunnerError::Cancelled)
            })
        }
    }

    let emitted = Arc::new(Notify::new());
    let cfg = TuiProcessConfig::from_runner(Arc::new(NoisyRunner(Arc::clone(&emitted))));
    let (tx, _rx_open) = mpsc::channel(1);
    let fill = CC::UserShellOutput {
        id: next_user_shell_id(),
        stream: Stream::Stdout,
        delta: "x".into(),
    };
    tx.try_send(fill).expect("pre-filled cap 1");

    let mut s = test_state();
    let (_ws, _dir, mut sess, mut active) = start_shell_harness(cfg, "yes", &tx, &mut s).await;
    tokio::time::timeout(Duration::from_secs(2), emitted.notified())
        .await
        .expect("emitted");
    let shell = active.take().expect("active shell");
    tokio::time::timeout(Duration::from_secs(2), shell.shutdown())
        .await
        .expect("shutdown must not deadlock when completion_tx is full");
    sess.discard_if_empty().await;
}

fn shell_completion_workspace() -> (tempfile::TempDir, TuiState) {
    use crate::tui::{keymap::Keymap, theme::TuiTheme};
    use std::fs;

    let temp = tempfile::tempdir().expect("tempdir");
    let ws = temp.path();
    for dir in ["src", "my dir", "中文"] {
        fs::create_dir_all(ws.join(dir)).expect("mkdir");
    }
    for file in [
        "src/main.rs",
        "Cargo.toml",
        "alpha.txt",
        "alpha.log",
        "my dir/read me.md",
        "run.sh",
        "foo",
        "foobar",
        "out",
        ".env",
        "中文/文档.txt",
    ] {
        fs::write(ws.join(file), "").expect("write fixture file");
    }
    let state = TuiState::new(
        ws.to_path_buf(),
        "model".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    (temp, state)
}

#[test]
fn shell_mode_path_completion_auto_popups_drills_dirs_handles_flags_and_tab() {
    let (_temp, mut s) = shell_completion_workspace();

    // `! cat ./` auto-opens popup; directory has no trailing space and drills into children;
    // file emits raw path without `@` plus trailing space and closes menu.
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat ./");
    let menu = s.completion_menu().expect("auto-popup for ./");
    assert!(menu.items().iter().any(|i| i.value() == "./src/"));
    type_text(&mut s, "sr");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat ./src/");
    let sub = s.completion_menu().expect("drilled into ./src/");
    assert_eq!(sub.items()[0].value(), "./src/main.rs");
    assert_eq!(press(&mut s, K::Enter), E::None);
    assert_eq!(s.input_text(), "cat ./src/main.rs ");
    assert!(s.completion_menu().is_none());

    // Exact manually typed file suppresses auto-popup so Enter runs immediately.
    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat ./Cargo.toml");
    assert!(s.completion_menu().is_none());
    assert_eq!(
        press(&mut s, K::Enter),
        E::RunUserShell("cat ./Cargo.toml".into())
    );

    // `src/` auto-opens children without looping on `src/` itself.
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "ls src/");
    let src_menu = s.completion_menu().expect("src/ children menu");
    assert_eq!(src_menu.items()[0].value(), "src/main.rs");
    assert!(src_menu.items().iter().all(|i| i.value() != "src/"));

    // `--file=./` and `FOO=./` preserve the flag/env prefix and replace only the path.
    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat --file=./Car");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat --file=./Cargo.toml ");

    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "FOO=./run");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "FOO=./run.sh ");

    // Escaped spaces round-trip cleanly into shell-escaped paths without `@`.
    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat ./my");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat ./my\\ dir/");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat ./my\\ dir/read\\ me.md ");

    // Bare command word 0 ignores Tab; path at word 0 completes; bare arg Tab accepts unique
    // match immediately and opens menu for multiple matches.
    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "Car");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "Car");
    assert!(s.completion_menu().is_none());

    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "./ru");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "./run.sh ");

    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat Cargo");
    assert!(s.completion_menu().is_none());
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat Cargo.toml ");
    assert!(s.completion_menu().is_none());

    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat alpha");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(
        s.completion_menu().expect("multi-match menu").items().len(),
        2
    );
    assert_eq!(press(&mut s, K::Down), E::None);
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat alpha.txt ");
}

#[test]
fn shell_completion_passive_popup_never_traps_enter_and_skips_recall_or_paste() {
    let (_temp, mut s) = shell_completion_workspace();

    // Directory-ending commands open a passive popup that Enter dismisses and runs immediately.
    for cmd in ["ls ./", "ls src/"] {
        let _ = press(&mut s, K::Char('!'));
        type_text(&mut s, cmd);
        let menu = s.completion_menu().expect("passive popup");
        assert!(!menu.accepts_on_enter());
        assert_eq!(press(&mut s, K::Enter), E::RunUserShell(cmd.into()));
        assert!(s.completion_menu().is_none());
    }

    // Exact file with fuzzy siblings (`./foo` vs `./foobar`) and backslash paths suppress passive
    // popup and execute directly; explicit Tab still offers the siblings.
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat ./foo");
    assert!(s.completion_menu().is_none());
    assert_eq!(press(&mut s, K::Enter), E::RunUserShell("cat ./foo".into()));

    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat ./foo");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert!(
        s.completion_menu()
            .expect("tab siblings")
            .accepts_on_enter()
    );
    assert_eq!(press(&mut s, K::Down), E::None);
    assert_eq!(press(&mut s, K::Enter), E::None);
    assert_eq!(s.input_text(), "cat ./foobar ");

    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "type .\\Cargo.toml");
    assert!(s.completion_menu().is_none());
    assert_eq!(
        press(&mut s, K::Enter),
        E::RunUserShell("type .\\Cargo.toml".into())
    );

    // Passive popup still lets Tab accept item 0, and Down engages Enter acceptance.
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "ls ./");
    let first = s.completion_menu().unwrap().items()[0].value().to_owned();
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), format!("ls {}", first.replace(' ', "\\ ")));

    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "ls ./");
    let second = s.completion_menu().unwrap().items()[1].value().to_owned();
    assert_eq!(press(&mut s, K::Down), E::None);
    assert!(s.completion_menu().unwrap().accepts_on_enter());
    assert_eq!(press(&mut s, K::Enter), E::None);
    assert_eq!(s.input_text(), format!("ls {}", second.replace(' ', "\\ ")));

    // Tab engages bare-arg completion so Down + Enter accepts the navigated item.
    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat alpha");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert!(s.completion_menu().unwrap().accepts_on_enter());
    assert_eq!(press(&mut s, K::Down), E::None);
    assert_eq!(press(&mut s, K::Enter), E::None);
    assert_eq!(s.input_text(), "cat alpha.txt ");

    // History recall (Up, Ctrl+R) and bracketed paste skip passive popup so Enter runs cleanly.
    s.clear_input();
    s.record_input_history("!ls src/");
    assert_eq!(press(&mut s, K::Up), E::None);
    assert!(s.is_shell_mode() && s.completion_menu().is_none());
    assert_eq!(press(&mut s, K::Enter), E::RunUserShell("ls src/".into()));

    let _ = ctrl(&mut s, 'r');
    type_text(&mut s, "ls src");
    assert_eq!(press(&mut s, K::Enter), E::None);
    assert!(s.is_shell_mode() && s.completion_menu().is_none());
    assert_eq!(press(&mut s, K::Enter), E::RunUserShell("ls src/".into()));

    assert_eq!(handle_paste_event("!ls src/", &mut s), E::None);
    assert!(s.is_shell_mode() && s.completion_menu().is_none());
    assert_eq!(press(&mut s, K::Enter), E::RunUserShell("ls src/".into()));
}

#[test]
fn shell_completion_respects_operators_large_paste_utf8_and_special_dirs() {
    use crate::tui::{keymap::Keymap, theme::TuiTheme};

    let (temp, mut s) = shell_completion_workspace();

    // Shell operators bound the completed token without deleting trailing pipeline/redirects.
    for (draft, lefts, expected) in [
        ("cat ./fo|grep", 5, "cat ./foo |grep"),
        ("cat ./fo>out", 4, "cat ./foo >out"),
        ("echo hi>./ou", 0, "echo hi>./out "),
        ("$(cat ./fo)", 1, "$(cat ./foo )"),
    ] {
        s.clear_input();
        let _ = press(&mut s, K::Char('!'));
        type_text(&mut s, draft);
        for _ in 0..lefts {
            let _ = press(&mut s, K::Left);
        }
        assert_eq!(press(&mut s, K::Tab), E::None);
        assert_eq!(s.input_text(), expected, "draft={draft:?}");
    }

    // Tab completion adjacent to a LargePaste placeholder preserves the pasted payload.
    let payload = "x".repeat(300);
    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat ");
    assert_eq!(handle_paste_event(&payload, &mut s), E::None);
    assert_eq!(s.input_text(), "cat [pasted 300 chars]");
    let _ = press(&mut s, K::Left);
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(press(&mut s, K::Enter), E::None);
    assert!(s.input_text().ends_with("[pasted 300 chars]"));
    let E::RunUserShell(cmd) = press(&mut s, K::Enter) else {
        panic!("expected RunUserShell");
    };
    assert!(cmd.ends_with(&payload), "paste payload was lost: {cmd}");

    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat ");
    assert_eq!(handle_paste_event(&payload, &mut s), E::None);
    type_text(&mut s, "./Car");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat [pasted 300 chars]./Cargo.toml ");

    // CJK UTF-8 paths, hidden `./.`, parent `../`, and absolute `/tmp/`.
    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat ./中");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat ./中文/");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat ./中文/文档.txt ");

    s.clear_input();
    let _ = press(&mut s, K::Char('!'));
    type_text(&mut s, "cat ./.e");
    assert_eq!(press(&mut s, K::Tab), E::None);
    assert_eq!(s.input_text(), "cat ./.env ");

    let mut nested = TuiState::new(
        temp.path().join("src"),
        "model".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let _ = press(&mut nested, K::Char('!'));
    type_text(&mut nested, "cat ../Car");
    assert_eq!(press(&mut nested, K::Tab), E::None);
    assert_eq!(nested.input_text(), "cat ../Cargo.toml ");

    #[cfg(unix)]
    {
        s.clear_input();
        let _ = press(&mut s, K::Char('!'));
        type_text(&mut s, "ls /tmp/");
        assert_eq!(press(&mut s, K::Enter), E::RunUserShell("ls /tmp/".into()));
    }
}
