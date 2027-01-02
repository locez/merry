use super::{
    find_text_position, focus_dock_at, press, press_mod, queued_inputs, rendered_buffer_text,
    test_state,
};
use crate::tui::{
    controller::{ControllerEffect as E, handle_mouse_input, handle_paste_event},
    render::{
        cockpit_rects, composer_text_rect, pane_heights_for_area, render_to_buffer,
        render_to_buffer_and_cursor, render_to_text,
    },
    state::TuiState,
    text_interaction::MouseInput,
    user_shell::{LocalShellCapture, next_user_shell_id},
};
use crossterm::event::{KeyCode as K, KeyModifiers as M};
use merry::events::{AgentRunState, QueuedInputView, QueuedInputsView};
use ratatui::layout::{Position, Rect, Size};

fn state_with_pending(texts: &[&str], paused: bool) -> TuiState {
    let mut s = test_state();
    s.update_queue_preview(queued_inputs(texts, paused));
    s
}

fn click(s: &mut TuiState, sz: Size, x: u16, y: u16) -> E {
    handle_mouse_input(MouseInput::Down(Position::new(x, y)), sz, s)
}

fn alt_up(s: &mut TuiState) -> E {
    press_mod(s, K::Up, M::ALT)
}

fn focus_pos(s: &TuiState) -> (usize, usize) {
    let f = s.pending_dock_focus();
    (f.selected, f.scroll_offset)
}

#[test]
fn main_composer_multiline_edit_preserves_stashed_draft_and_mouse_cursor_placement() {
    let mut s = state_with_pending(&["first queued", "second queued"], false);
    s.insert_input_str("unsent composer draft");
    s.set_composer_columns(70);

    let sz = Size::new(90, 24);
    let init = render_to_buffer(&s, sz.width, sz.height);
    let (ix, iy) = find_text_position(&init, "first queued").expect("item #1 renders");

    assert_eq!(click(&mut s, sz, ix, iy), E::SetPendingPaused(true));
    assert_eq!(
        (s.editing_pending_id(), s.input_text()),
        (Some(1), "first queued")
    );
    assert_eq!(
        s.composer_title(80),
        " Edit pending #1 · Enter saves · Esc cancels "
    );

    // Multiline editing works natively via Shift+Enter and Ctrl+J.
    assert_eq!(press_mod(&mut s, K::Enter, M::SHIFT), E::None);
    s.insert_input_str("line two");
    assert_eq!(press_mod(&mut s, K::Char('j'), M::CONTROL), E::None);
    s.insert_input_str("line three");
    assert_eq!(s.input_text(), "first queued\nline two\nline three");

    // Clicking inside the main composer places the cursor without committing or unpausing.
    let tr = composer_text_rect(cockpit_rects(sz, &s).input);
    let pos = Position::new(tr.x + 5, tr.y);
    assert_eq!(click(&mut s, sz, pos.x, pos.y), E::None);
    assert!(s.editing_pending_id() == Some(1) && s.queue_preview().paused);
    let _ = handle_mouse_input(MouseInput::Up(pos), sz, &mut s);
    let _ = press(&mut s, K::Char('*'));
    assert_eq!(s.input_text(), "first* queued\nline two\nline three");

    // Bracketed paste inserts into edited message; Up/Down navigate without history recall.
    assert_eq!(handle_paste_event("!", &mut s), E::None);
    s.record_input_history("unrelated history entry");
    assert_eq!(press(&mut s, K::Up), E::None);
    assert_eq!(s.input_text(), "first*! queued\nline two\nline three");

    // Enter saves the multiline edit and restores the stashed composer draft.
    let exp = E::UpdatePendingInput {
        id: 1,
        text: "first*! queued\nline two\nline three".into(),
        resume: true,
    };
    assert_eq!(press(&mut s, K::Enter), exp);
    assert!(!s.is_editing_pending() && s.input_text() == "unsent composer draft");

    // Switching directly between pending items preserves the original stashed draft on Esc.
    assert_eq!(s.begin_pending_edit(1), Some(true));
    assert!(s.finish_pending_edit(Some(2)).is_some() && s.editing_pending_id() == Some(2));
    assert_eq!(press(&mut s, K::Esc), E::SetPendingPaused(false));
    assert_eq!(s.input_text(), "unsent composer draft");
}

#[test]
fn save_empty_and_cancel_strictly_respect_paused_before_edit() {
    let mut p = state_with_pending(&["alpha", "beta"], true);
    p.insert_input_str("keep me");
    let sz = Size::new(90, 24);

    assert_eq!(p.begin_pending_edit(1), Some(false));
    let _ = press(&mut p, K::Char('!'));
    let upd1 = E::UpdatePendingInput {
        id: 1,
        text: "alpha!".into(),
        resume: false,
    };
    assert_eq!(press(&mut p, K::Enter), upd1);
    assert!(p.queue_preview().paused && p.input_text() == "keep me");

    // Clicking [Save] while paused_before_edit == true also stays paused.
    assert_eq!(p.begin_pending_edit(1), Some(false));
    let _ = press(&mut p, K::Char('?'));
    let buf = render_to_buffer(&p, sz.width, sz.height);
    let (sx, sy) = find_text_position(&buf, "[Save]").expect("[Save] chip renders");
    let upd2 = E::UpdatePendingInput {
        id: 1,
        text: "alpha!?".into(),
        resume: false,
    };
    assert_eq!(click(&mut p, sz, sx, sy), upd2);
    assert!(p.queue_preview().paused && p.input_text() == "keep me");

    // Esc while paused_before_edit == true emits None; whitespace Enter deletes and stays paused.
    assert_eq!(p.begin_pending_edit(1), Some(false));
    let _ = press(&mut p, K::Char('Z'));
    assert_eq!(press(&mut p, K::Esc), E::None);
    assert!(p.queue_preview().paused && p.input_text() == "keep me");

    assert_eq!(p.begin_pending_edit(1), Some(false));
    p.input_mut().replace_text("   \n\t ".into());
    assert_eq!(
        press(&mut p, K::Enter),
        E::RemovePendingInput {
            id: 1,
            resume: None
        }
    );
    assert!(p.queue_preview().items.len() == 1 && p.queue_preview().paused);
    assert_eq!(p.input_text(), "keep me");

    // Unpaused before editing: Esc cancels edit (not agent); empty Enter deletes and resumes.
    let mut u = state_with_pending(&["first", "second"], false);
    u.set_run_state(AgentRunState::RunningModel);
    u.insert_input_str("draft");
    assert_eq!(u.begin_pending_edit(1), Some(true));
    assert_eq!(press(&mut u, K::Esc), E::SetPendingPaused(false));
    assert!(!u.is_editing_pending() && !u.queue_preview().paused && u.input_text() == "draft");

    assert_eq!(u.begin_pending_edit(1), Some(true));
    u.input_mut().replace_text("  ".into());
    assert_eq!(
        press(&mut u, K::Enter),
        E::RemovePendingInput {
            id: 1,
            resume: Some(true)
        }
    );
    assert!(!u.queue_preview().paused && u.input_text() == "draft");
}

#[test]
fn queued_inputs_changed_race_keeps_pause_and_preserves_edited_text_if_item_consumed() {
    let mut s = state_with_pending(&["first", "second"], false);
    s.insert_input_str("stashed");

    assert_eq!(s.begin_pending_edit(2), Some(true));
    assert_eq!(
        s.composer_title(80),
        " Edit pending #2 · Enter saves · Esc cancels "
    );
    s.input_mut().replace_text("rewritten second".into());

    // In-flight `paused: false` snapshot while item #2 exists must not clobber pause.
    s.update_queue_preview(queued_inputs(&["first", "second"], false));
    assert!(s.queue_preview().paused && s.editing_pending_id() == Some(2));
    assert_eq!(s.input_text(), "rewritten second");

    // If item #1 is consumed before pause lands, item #2's ordinal updates to #1.
    let only_two = vec![QueuedInputView {
        id: 2,
        text: "second".into(),
        position: 0,
    }];
    s.update_queue_preview(QueuedInputsView {
        items: only_two,
        paused: false,
    });
    assert!(s.queue_preview().paused);
    assert_eq!(
        s.composer_title(80),
        " Edit pending #1 · Enter saves · Esc cancels "
    );

    // If the edited item itself was consumed, keep edited text and show status notice.
    s.update_queue_preview(QueuedInputsView {
        items: Vec::new(),
        paused: false,
    });
    assert!(!s.is_editing_pending() && s.input_text() == "rewritten second");
    let fb = s.clipboard_feedback().expect("status notice");
    assert!(!fb.failed && fb.message.contains("already sent"));
    assert!(render_to_text(&s, 100, 22).contains("already sent"));
}

#[test]
fn alt_up_dock_navigation_scrolls_to_items_5_and_6_and_supports_edit_delete_send() {
    let mut empty = test_state();
    assert_eq!(alt_up(&mut empty), E::None);
    assert!(!empty.is_pending_dock_focused());

    let items = ["item-1", "item-2", "item-3", "item-4", "item-5", "item-6"];
    let mut s = state_with_pending(&items, true);

    s.open_command_palette();
    let _ = alt_up(&mut s);
    assert!(!s.is_pending_dock_focused());
    s.close_overlay();

    let _ = alt_up(&mut s);
    assert!(s.is_pending_dock_focused());
    let _ = alt_up(&mut s);
    assert!(!s.is_pending_dock_focused());

    // Focus dock and scroll past MAX_PENDING_VISIBLE_ITEMS (4) to items #5 and #6.
    focus_dock_at(&mut s, 4);
    assert_eq!(focus_pos(&s), (4, 1));
    let mid = render_to_text(&s, 96, 24);
    assert!(
        mid.contains("▸ 5. item-5") && mid.contains("↑ 1 above · ↓ +1 more"),
        "{mid}"
    );

    let _ = press(&mut s, K::Down);
    assert_eq!(focus_pos(&s), (5, 2));
    let sz = Size::new(96, 24);
    let bot_buf = render_to_buffer(&s, sz.width, sz.height);
    let bot = rendered_buffer_text(&bot_buf);
    assert!(
        bot.contains("▸ 6. item-6") && bot.contains("↑ 2 above"),
        "{bot}"
    );

    // Clicking the scrolled row hits item #6 via shared window math.
    let (x6, y6) = find_text_position(&bot_buf, "item-6").expect("item-6 visible");
    assert_eq!(click(&mut s, sz, x6, y6), E::None);
    assert_eq!(s.editing_pending_id(), Some(6));
    assert_eq!(press(&mut s, K::Esc), E::None);

    // Re-focus, scroll to #6, `e` edits in main composer, Enter saves.
    focus_dock_at(&mut s, 5);
    assert_eq!(press(&mut s, K::Char('e')), E::None);
    assert!(!s.is_pending_dock_focused() && s.editing_pending_id() == Some(6));
    s.insert_input_str(" updated");
    let upd6 = E::UpdatePendingInput {
        id: 6,
        text: "item-6 updated".into(),
        resume: false,
    };
    assert_eq!(press(&mut s, K::Enter), upd6);

    // Re-focus, scroll to #6, `x` deletes -> clamps to #5; `s` flushes paused queue.
    focus_dock_at(&mut s, 5);
    assert_eq!(
        press(&mut s, K::Char('x')),
        E::RemovePendingInput {
            id: 6,
            resume: None
        }
    );
    assert!(s.is_pending_dock_focused() && focus_pos(&s) == (4, 1));
    assert!(
        render_to_text(&s, 96, 24)
            .contains("paused · ↑/↓ select · e edit · x drop · s send · Esc back")
    );
    assert_eq!(press(&mut s, K::Char('s')), E::FlushPendingInputs);
    assert!(!s.is_pending_dock_focused());

    // `s` is a no-op when unpaused; Backspace removes & exits focus when empty.
    let mut one = state_with_pending(&["only-one"], false);
    focus_dock_at(&mut one, 0);
    assert!(render_to_text(&one, 96, 24).contains("↑/↓ select · e edit · x drop · Esc back"));
    assert_eq!(press(&mut one, K::Char('s')), E::None);
    assert!(one.is_pending_dock_focused());
    assert_eq!(
        press(&mut one, K::Backspace),
        E::RemovePendingInput {
            id: 1,
            resume: None
        }
    );
    assert!(!one.is_pending_dock_focused() && one.queue_preview().is_empty());

    // Delete removes selected item, clamping selection; Esc returns focus to composer.
    let mut two = state_with_pending(&["one", "two"], false);
    focus_dock_at(&mut two, 0);
    assert_eq!(
        press(&mut two, K::Delete),
        E::RemovePendingInput {
            id: 1,
            resume: None
        }
    );
    assert!(two.is_pending_dock_focused() && two.pending_dock_focus().selected == 0);
    assert_eq!(press(&mut two, K::Esc), E::None);
    assert!(!two.is_pending_dock_focused());
}

#[test]
fn cramped_viewport_protects_focused_and_editing_dock_height() {
    let items = ["item-1", "item-2", "item-3", "item-4", "item-5", "item-6"];
    let mut s = state_with_pending(&items, false);
    s.insert_input_str("/h");
    assert!(s.completion_menu().is_some());

    let cramped = Rect::new(0, 0, 80, 12);
    assert_eq!(pane_heights_for_area(&s, cramped).queue, 0);

    let tight = Rect::new(0, 0, 80, 10);
    focus_dock_at(&mut s, 5);
    assert!(pane_heights_for_area(&s, tight).queue >= 2);
    let focused = render_to_text(&s, tight.width, tight.height);
    assert!(
        focused.contains("Pending (6)") && focused.contains("▸ 6. item-6"),
        "{focused}"
    );

    let _ = press(&mut s, K::Enter);
    assert_eq!(s.editing_pending_id(), Some(6));
    s.input_mut().replace_text("/".into());
    let _ = press(&mut s, K::Char('h'));
    assert!(s.completion_menu().is_some() && pane_heights_for_area(&s, cramped).queue >= 2);
    let ed = render_to_text(&s, cramped.width, cramped.height);
    assert!(
        ed.contains("Pending (6)") && ed.contains("6. item-6"),
        "{ed}"
    );
    assert!(ed.contains("Edit pending #6"), "{ed}");

    let (_, cur) = render_to_buffer_and_cursor(&s, cramped.width, cramped.height);
    let tr = composer_text_rect(cockpit_rects(Size::new(cramped.width, cramped.height), &s).input);
    assert_eq!(cur.y, tr.y);
}

fn stage_shell(s: &mut TuiState, cmd: &str) {
    let id = next_user_shell_id();
    s.start_user_shell(id, cmd);
    s.finish_user_shell(
        id,
        Ok(LocalShellCapture {
            id,
            command: cmd.into(),
            cwd: ".".into(),
            exit_code: Some(0),
            cancelled: false,
            elapsed_ms: 10,
            stdout: "ok\n".into(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            log_path: None,
        }),
    );
}

#[test]
fn narrow_header_truncates_title_so_clear_shell_and_send_chips_align_with_hits() {
    let mut s = state_with_pending(&["first", "second"], true);
    for cmd in ["echo 1", "echo 2", "echo 3"] {
        stage_shell(&mut s, cmd);
    }
    let sz = Size::new(50, 24);
    let buf = render_to_buffer(&s, sz.width, sz.height);
    let (cx, cy) = find_text_position(&buf, "[Clear shell]").expect("Clear shell renders cleanly");
    let (sx, sy) = find_text_position(&buf, "[Send]").expect("Send renders cleanly");
    assert_eq!(cy, sy);
    assert_eq!(click(&mut s, sz, sx, sy), E::FlushPendingInputs);
    assert_eq!(click(&mut s, sz, cx, cy), E::None);
    assert!(s.staged_user_shells().is_empty());
}

#[test]
fn focused_dock_shell_selected_shows_view_hint_with_optional_send() {
    let mut s = test_state();
    stage_shell(&mut s, "git status");
    focus_dock_at(&mut s, 0);
    let unpaused = render_to_text(&s, 100, 24);
    assert!(
        unpaused.contains("↑/↓ select · Enter view · x drop · Esc back")
            && !unpaused.contains("s send"),
        "{unpaused}"
    );

    s.update_queue_preview(queued_inputs(&["queued msg"], true));
    let paused = render_to_text(&s, 130, 24);
    assert!(
        paused.contains("paused · ↑/↓ select · Enter view · x drop · s send · Esc back"),
        "{paused}"
    );
}

#[test]
fn multiline_tab_ansi_user_shell_previews_match_across_timeline_dock_and_citation_chips() {
    use crate::tui::state::{CommandView, TimelineItem};

    let raw_cmd = "echo\t\x1b[31mone\x1b[0m\r\nprintf\t'two'\x07";
    let expected = "echo one ↵ printf 'two'";
    let mut s = test_state();
    let id = next_user_shell_id();

    // 1. Running timeline card + stored CommandView::Running detail
    s.start_user_shell(id, raw_cmd);
    let running_text = render_to_text(&s, 120, 24);
    assert!(
        running_text.contains(&format!("! {expected}")),
        "{running_text}"
    );
    assert!(!running_text.contains("[31m"), "{running_text}");
    let TimelineItem::Command {
        view: CommandView::Running { detail, .. },
    } = &s.timeline()[0]
    else {
        panic!("expected running user shell command");
    };
    assert_eq!(detail, expected);

    // 2. Finished timeline card + Pending Queue Dock + stored CommandView::Finished
    s.finish_user_shell(
        id,
        Ok(LocalShellCapture {
            id,
            command: raw_cmd.into(),
            cwd: ".".into(),
            exit_code: Some(0),
            cancelled: false,
            elapsed_ms: 15,
            stdout: "one\ntwo\n".into(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            log_path: None,
        }),
    );

    let finished_text = render_to_text(&s, 120, 24);
    let occurrences = finished_text.matches(&format!("! {expected}")).count();
    assert!(
        occurrences >= 2,
        "expected consistent '! {expected}' on both timeline card and pending dock, got {occurrences}:\n{finished_text}"
    );
    assert!(!finished_text.contains("[31m"), "{finished_text}");
    assert!(
        !finished_text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r')),
        "{finished_text}"
    );

    let TimelineItem::Command {
        view: CommandView::Finished {
            detail, command, ..
        },
    } = &s.timeline()[0]
    else {
        panic!("expected finished user shell command");
    };
    assert_eq!(detail, expected);
    assert_eq!(command, raw_cmd);

    // Narrow dock truncates cleanly without leaking ANSI escapes.
    let narrow_dock = render_to_text(&s, 42, 24);
    assert!(!narrow_dock.contains("[31m"), "{narrow_dock}");

    // 3. Citation chip label uses unified preview, truncates long commands, and
    //    preserves raw command in model submission XML.
    let cap = s.find_user_shell_capture(id).expect("capture present");
    assert_eq!(cap.short_label(), format!("[! {expected}]"));
    assert!(s.unstage_user_shell(id) && s.insert_shell_quote(id));
    assert!(
        s.input_text().contains(&format!("[! {expected}]")),
        "{}",
        s.input_text()
    );
    s.insert_input_str("inspect");
    let submission = s
        .take_input_for_submit()
        .expect("quoted shell chip should submit");
    assert!(
        submission.text.contains(&cap.render_model_context()),
        "{:?}",
        submission.text
    );
    assert!(
        submission.text.contains("inspect")
            && submission.text.contains("<user_shell_output command=\"")
            && submission.text.contains("one\ntwo")
            && !submission.text.contains(" ↵ "),
        "raw command context must not be rewritten with preview separator: {:?}",
        submission.text
    );
    assert!(
        submission.history_text.contains("inspect")
            && !submission.history_text.contains("one\ntwo"),
        "{:?}",
        submission.history_text
    );

    // Long multi-line + ANSI command truncates short_label cleanly to SHORT_LABEL_MAX.
    let long_id = next_user_shell_id();
    let long_raw = "git\tdiff\t--check\r\ngit\t\x1b[32mstatus\x1b[0m\t--short\nfind . -maxdepth 2";
    s.start_user_shell(long_id, long_raw);
    s.finish_user_shell(
        long_id,
        Ok(LocalShellCapture {
            id: long_id,
            command: long_raw.into(),
            cwd: ".".into(),
            exit_code: Some(0),
            cancelled: false,
            elapsed_ms: 10,
            stdout: "ok\n".into(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            log_path: None,
        }),
    );
    let long_cap = s.find_user_shell_capture(long_id).expect("long capture");
    let long_label = long_cap.short_label();
    assert!(
        long_label.starts_with("[! git diff --check ↵ ") && long_label.ends_with("…]"),
        "{long_label}"
    );
    assert_eq!(long_label.chars().count(), 28, "{long_label}");
    assert!(!long_label.contains("[32m"), "{long_label}");
}
