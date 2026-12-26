use super::{find_text_position, rendered_buffer_text, test_state};
use crate::tui::{
    controller::{ControllerEffect, handle_key_event, handle_mouse_input, handle_paste_event},
    render::{
        cockpit_rects, composer_text_rect, pane_heights_for_area, render_to_buffer,
        render_to_buffer_and_cursor, render_to_text,
    },
    state::TuiState,
    text_interaction::MouseInput,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{AgentRunState, QueuedInputView, QueuedInputsView};
use ratatui::layout::{Position, Rect, Size};

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn plain(code: KeyCode) -> KeyEvent {
    key(code, KeyModifiers::NONE)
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

fn state_with_pending(texts: &[&str], paused: bool) -> TuiState {
    let mut state = test_state();
    state.update_queue_preview(queued_inputs(texts, paused));
    state
}

#[test]
fn main_composer_multiline_edit_preserves_stashed_draft_and_mouse_cursor_placement() {
    let mut state = state_with_pending(&["first queued", "second queued"], false);
    state.insert_input_str("unsent composer draft");
    state.set_composer_columns(70);

    let size = Size::new(90, 24);
    let initial = render_to_buffer(&state, size.width, size.height);
    let (item_x, item_y) = find_text_position(&initial, "first queued").expect("item #1 renders");

    let begin = handle_mouse_input(
        MouseInput::Down(Position::new(item_x, item_y)),
        size,
        &mut state,
    );
    assert_eq!(begin, ControllerEffect::SetPendingPaused(true));
    assert_eq!(state.editing_pending_id(), Some(1));
    assert_eq!(state.input_text(), "first queued");
    assert_eq!(
        state.composer_title(80),
        " Edit pending #1 · Enter saves · Esc cancels "
    );

    // Multiline editing works natively via Shift+Enter and Ctrl+J.
    assert_eq!(
        handle_key_event(key(KeyCode::Enter, KeyModifiers::SHIFT), &mut state),
        ControllerEffect::None
    );
    state.insert_input_str("line two");
    assert_eq!(
        handle_key_event(key(KeyCode::Char('j'), KeyModifiers::CONTROL), &mut state),
        ControllerEffect::None
    );
    state.insert_input_str("line three");
    assert_eq!(state.input_text(), "first queued\nline two\nline three");

    // Clicking inside the main composer places the cursor without committing or unpausing.
    let rects = cockpit_rects(size, &state);
    let text_rect = composer_text_rect(rects.input);
    let click_effect = handle_mouse_input(
        MouseInput::Down(Position::new(text_rect.x + 5, text_rect.y)),
        size,
        &mut state,
    );
    assert_eq!(click_effect, ControllerEffect::None);
    assert_eq!(state.editing_pending_id(), Some(1));
    assert!(state.queue_preview().paused);
    let _ = handle_mouse_input(
        MouseInput::Up(Position::new(text_rect.x + 5, text_rect.y)),
        size,
        &mut state,
    );
    let _ = handle_key_event(plain(KeyCode::Char('*')), &mut state);
    assert_eq!(state.input_text(), "first* queued\nline two\nline three");

    // Bracketed paste inserts into the edited message in the main composer.
    assert_eq!(handle_paste_event("!", &mut state), ControllerEffect::None);
    assert_eq!(state.input_text(), "first*! queued\nline two\nline three");

    // Up/Down navigate within multiline edit without invoking input history.
    state.record_input_history("unrelated history entry");
    assert_eq!(
        handle_key_event(plain(KeyCode::Up), &mut state),
        ControllerEffect::None
    );
    assert_eq!(state.input_text(), "first*! queued\nline two\nline three");

    // Enter saves the multiline edit and restores the stashed composer draft.
    let save = handle_key_event(plain(KeyCode::Enter), &mut state);
    assert_eq!(
        save,
        ControllerEffect::UpdatePendingInput {
            id: 1,
            text: "first*! queued\nline two\nline three".to_owned(),
            resume: true,
        }
    );
    assert!(!state.is_editing_pending());
    assert_eq!(state.input_text(), "unsent composer draft");

    // Switching directly between pending items preserves the original stashed draft on Esc.
    assert_eq!(state.begin_pending_edit(1), Some(true));
    assert!(state.switch_pending_edit(2).is_some());
    assert_eq!(state.editing_pending_id(), Some(2));
    assert_eq!(
        handle_key_event(plain(KeyCode::Esc), &mut state),
        ControllerEffect::SetPendingPaused(false)
    );
    assert_eq!(state.input_text(), "unsent composer draft");
}

#[test]
fn save_empty_and_cancel_strictly_respect_paused_before_edit() {
    // 1. When already paused before editing, neither Enter, [Save], empty-delete,
    // nor Esc may force-unpause the queue.
    let mut paused = state_with_pending(&["alpha", "beta"], true);
    paused.insert_input_str("keep me");
    let size = Size::new(90, 24);

    assert_eq!(paused.begin_pending_edit(1), Some(false));
    let _ = handle_key_event(plain(KeyCode::Char('!')), &mut paused);
    assert_eq!(
        handle_key_event(plain(KeyCode::Enter), &mut paused),
        ControllerEffect::UpdatePendingInput {
            id: 1,
            text: "alpha!".to_owned(),
            resume: false,
        }
    );
    assert!(paused.queue_preview().paused);
    assert_eq!(paused.input_text(), "keep me");

    // Clicking [Save] while paused_before_edit == true also stays paused.
    assert_eq!(paused.begin_pending_edit(1), Some(false));
    let _ = handle_key_event(plain(KeyCode::Char('?')), &mut paused);
    let buf = render_to_buffer(&paused, size.width, size.height);
    let (save_x, save_y) = find_text_position(&buf, "[Save]").expect("[Save] chip renders");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(save_x, save_y)),
            size,
            &mut paused,
        ),
        ControllerEffect::UpdatePendingInput {
            id: 1,
            text: "alpha!?".to_owned(),
            resume: false,
        }
    );
    assert!(paused.queue_preview().paused);
    assert_eq!(paused.input_text(), "keep me");

    // Esc while paused_before_edit == true emits None (never SetPendingPaused(false)).
    assert_eq!(paused.begin_pending_edit(1), Some(false));
    let _ = handle_key_event(plain(KeyCode::Char('Z')), &mut paused);
    assert_eq!(
        handle_key_event(plain(KeyCode::Esc), &mut paused),
        ControllerEffect::None
    );
    assert!(paused.queue_preview().paused);
    assert_eq!(paused.input_text(), "keep me");

    // Whitespace-only Enter deletes item #1 and keeps remaining item #2 paused.
    assert_eq!(paused.begin_pending_edit(1), Some(false));
    paused.input_mut().replace_text("   \n\t ".to_owned());
    assert_eq!(
        handle_key_event(plain(KeyCode::Enter), &mut paused),
        ControllerEffect::RemovePendingInput {
            id: 1,
            resume: None,
        }
    );
    assert_eq!(paused.queue_preview().items.len(), 1);
    assert!(paused.queue_preview().paused);
    assert_eq!(paused.input_text(), "keep me");

    // 2. When unpaused before editing, empty Enter deletes and resumes, and Esc
    // during an active run cancels the edit instead of interrupting the agent.
    let mut unpaused = state_with_pending(&["first", "second"], false);
    unpaused.set_run_state(AgentRunState::RunningModel);
    unpaused.insert_input_str("draft");
    assert_eq!(unpaused.begin_pending_edit(1), Some(true));
    assert_eq!(
        handle_key_event(plain(KeyCode::Esc), &mut unpaused),
        ControllerEffect::SetPendingPaused(false)
    );
    assert!(!unpaused.is_editing_pending());
    assert!(!unpaused.queue_preview().paused);
    assert_eq!(unpaused.input_text(), "draft");

    assert_eq!(unpaused.begin_pending_edit(1), Some(true));
    unpaused.input_mut().replace_text("  ".to_owned());
    assert_eq!(
        handle_key_event(plain(KeyCode::Enter), &mut unpaused),
        ControllerEffect::RemovePendingInput {
            id: 1,
            resume: Some(true),
        }
    );
    assert!(!unpaused.queue_preview().paused);
    assert_eq!(unpaused.input_text(), "draft");
}

#[test]
fn queued_inputs_changed_race_keeps_pause_and_preserves_edited_text_if_item_consumed() {
    let mut state = state_with_pending(&["first", "second"], false);
    state.insert_input_str("stashed");

    assert_eq!(state.begin_pending_edit(2), Some(true));
    assert_eq!(
        state.composer_title(80),
        " Edit pending #2 · Enter saves · Esc cancels "
    );
    state
        .input_mut()
        .replace_text("carefully rewritten second message".to_owned());

    // In-flight `paused: false` snapshot while item #2 still exists must not clobber pause.
    state.update_queue_preview(QueuedInputsView {
        items: vec![
            QueuedInputView {
                id: 1,
                text: "first".to_owned(),
                position: 0,
            },
            QueuedInputView {
                id: 2,
                text: "second".to_owned(),
                position: 1,
            },
        ],
        paused: false,
    });
    assert!(state.queue_preview().paused);
    assert_eq!(state.editing_pending_id(), Some(2));
    assert_eq!(state.input_text(), "carefully rewritten second message");

    // If item #1 is consumed before pause lands, item #2's ordinal updates to #1.
    state.update_queue_preview(QueuedInputsView {
        items: vec![QueuedInputView {
            id: 2,
            text: "second".to_owned(),
            position: 0,
        }],
        paused: false,
    });
    assert!(state.queue_preview().paused);
    assert_eq!(
        state.composer_title(80),
        " Edit pending #1 · Enter saves · Esc cancels "
    );

    // If the edited item itself was already accepted at a boundary, keep the edited
    // text in the main composer, clear pending_edit, and show a concise status notice.
    state.update_queue_preview(QueuedInputsView {
        items: Vec::new(),
        paused: false,
    });
    assert!(!state.is_editing_pending());
    assert_eq!(state.input_text(), "carefully rewritten second message");
    let notice = state
        .clipboard_feedback()
        .expect("status notice should inform user that draft was kept");
    assert!(!notice.failed);
    assert!(
        notice.message.contains("already sent"),
        "{}",
        notice.message
    );
    let rendered = render_to_text(&state, 100, 22);
    assert!(rendered.contains("already sent"), "{rendered}");
}

#[test]
fn alt_up_dock_navigation_scrolls_to_items_5_and_6_and_supports_edit_delete_send() {
    // Empty dock ignores Alt+Up.
    let mut empty = test_state();
    assert_eq!(
        handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut empty),
        ControllerEffect::None
    );
    assert!(!empty.is_pending_dock_focused());

    let mut state = state_with_pending(
        &["item-1", "item-2", "item-3", "item-4", "item-5", "item-6"],
        true,
    );

    // Open modal ignores Alt+Up.
    state.open_command_palette();
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut state);
    assert!(!state.is_pending_dock_focused());
    state.close_overlay();

    // Alt+Up focuses dock; pressing Alt+Up again toggles focus off.
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut state);
    assert!(state.is_pending_dock_focused());
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut state);
    assert!(!state.is_pending_dock_focused());

    // Focus dock and navigate down to items #5 and #6 past MAX_PENDING_VISIBLE_ITEMS (4).
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut state);
    for _ in 0..4 {
        assert_eq!(
            handle_key_event(plain(KeyCode::Down), &mut state),
            ControllerEffect::None
        );
    }
    assert_eq!(state.pending_dock_focus().selected, 4);
    assert_eq!(state.pending_dock_focus().scroll_offset, 1);
    let mid_text = render_to_text(&state, 96, 24);
    assert!(mid_text.contains("▸ 5. item-5"), "{mid_text}");
    assert!(mid_text.contains("↑ 1 above · ↓ +1 more"), "{mid_text}");

    let _ = handle_key_event(plain(KeyCode::Down), &mut state);
    assert_eq!(state.pending_dock_focus().selected, 5);
    assert_eq!(state.pending_dock_focus().scroll_offset, 2);
    let size = Size::new(96, 24);
    let bottom_buf = render_to_buffer(&state, size.width, size.height);
    let bottom_text = rendered_buffer_text(&bottom_buf);
    assert!(bottom_text.contains("▸ 6. item-6"), "{bottom_text}");
    assert!(bottom_text.contains("↑ 2 above"), "{bottom_text}");

    // Clicking the scrolled row hits item #6 (not index 3) via the shared window math.
    let (item6_x, item6_y) = find_text_position(&bottom_buf, "item-6").expect("item-6 visible");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(item6_x, item6_y)),
            size,
            &mut state,
        ),
        ControllerEffect::None
    );
    assert_eq!(state.editing_pending_id(), Some(6));
    assert_eq!(
        handle_key_event(plain(KeyCode::Esc), &mut state),
        ControllerEffect::None
    );

    // Re-focus, scroll back to item #6, press `e` to edit in main composer, then save.
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut state);
    for _ in 0..5 {
        let _ = handle_key_event(plain(KeyCode::Down), &mut state);
    }
    assert_eq!(
        handle_key_event(plain(KeyCode::Char('e')), &mut state),
        ControllerEffect::None
    );
    assert!(!state.is_pending_dock_focused());
    assert_eq!(state.editing_pending_id(), Some(6));
    assert_eq!(state.input_text(), "item-6");
    state.insert_input_str(" updated");
    assert_eq!(
        handle_key_event(plain(KeyCode::Enter), &mut state),
        ControllerEffect::UpdatePendingInput {
            id: 6,
            text: "item-6 updated".to_owned(),
            resume: false,
        }
    );

    // Re-focus dock, scroll to #6, press `x` to delete -> clamps to #5.
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut state);
    for _ in 0..5 {
        let _ = handle_key_event(plain(KeyCode::Down), &mut state);
    }
    assert_eq!(
        handle_key_event(plain(KeyCode::Char('x')), &mut state),
        ControllerEffect::RemovePendingInput {
            id: 6,
            resume: None,
        }
    );
    assert!(state.is_pending_dock_focused());
    assert_eq!(state.pending_dock_focus().selected, 4);
    assert_eq!(state.pending_dock_focus().scroll_offset, 1);

    // `s` flushes when paused and exits dock focus.
    assert_eq!(
        handle_key_event(plain(KeyCode::Char('s')), &mut state),
        ControllerEffect::FlushPendingInputs
    );
    assert!(!state.is_pending_dock_focused());

    // `s` is a no-op when unpaused; Backspace/Delete delete and exit focus when empty.
    let mut single = state_with_pending(&["only-one"], false);
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut single);
    assert_eq!(
        handle_key_event(plain(KeyCode::Char('s')), &mut single),
        ControllerEffect::None
    );
    assert!(single.is_pending_dock_focused());
    assert_eq!(
        handle_key_event(plain(KeyCode::Backspace), &mut single),
        ControllerEffect::RemovePendingInput {
            id: 1,
            resume: None,
        }
    );
    assert!(!single.is_pending_dock_focused());
    assert!(!single.has_queue_preview_items());

    // Delete removes the selected item, clamping selection; Esc returns focus to composer.
    let mut pair = state_with_pending(&["one", "two"], false);
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut pair);
    assert!(pair.is_pending_dock_focused());
    assert_eq!(
        handle_key_event(plain(KeyCode::Delete), &mut pair),
        ControllerEffect::RemovePendingInput {
            id: 1,
            resume: None,
        }
    );
    assert!(pair.is_pending_dock_focused());
    assert_eq!(pair.pending_dock_focus().selected, 0);
    assert_eq!(
        handle_key_event(plain(KeyCode::Esc), &mut pair),
        ControllerEffect::None
    );
    assert!(!pair.is_pending_dock_focused());
}

#[test]
fn cramped_viewport_protects_focused_and_editing_dock_height() {
    let mut state = state_with_pending(
        &["item-1", "item-2", "item-3", "item-4", "item-5", "item-6"],
        false,
    );
    // An open slash completion popup in a cramped viewport normally starves an unfocused dock to 0 rows.
    state.insert_input_str("/h");
    assert!(state.completion_menu().is_some());

    let cramped = Rect::new(0, 0, 80, 12);
    let unfocused_heights = pane_heights_for_area(&state, cramped);
    assert_eq!(unfocused_heights.queue, 0);

    // Focus dock and scroll to item #6 even in a 10-row cramped viewport (exact 2-row dock floor):
    // header + selected row #6 both remain visible.
    let tight = Rect::new(0, 0, 80, 10);
    let _ = handle_key_event(key(KeyCode::Up, KeyModifiers::ALT), &mut state);
    for _ in 0..5 {
        let _ = handle_key_event(plain(KeyCode::Down), &mut state);
    }
    let focused_heights = pane_heights_for_area(&state, tight);
    assert!(
        focused_heights.queue >= 2,
        "focused dock must keep >= 2 rows in cramped viewport: {focused_heights:?}"
    );
    let focused_text = render_to_text(&state, tight.width, tight.height);
    assert!(focused_text.contains("Pending (6)"), "{focused_text}");
    assert!(focused_text.contains("▸ 6. item-6"), "{focused_text}");

    // Enter edit on item #6 and reopen completion popup in the 12-row cramped viewport:
    // dock stays protected at >= 2 rows instead of collapsing to 0.
    let _ = handle_key_event(plain(KeyCode::Enter), &mut state);
    assert_eq!(state.editing_pending_id(), Some(6));
    state.input_mut().replace_text("/".to_owned());
    let _ = handle_key_event(plain(KeyCode::Char('h')), &mut state);
    assert!(state.completion_menu().is_some());

    let editing_heights = pane_heights_for_area(&state, cramped);
    assert!(
        editing_heights.queue >= 2,
        "editing dock must keep >= 2 rows even with completion popup: {editing_heights:?}"
    );
    let editing_text = render_to_text(&state, cramped.width, cramped.height);
    assert!(editing_text.contains("Pending (6)"), "{editing_text}");
    assert!(editing_text.contains("6. item-6"), "{editing_text}");
    assert!(editing_text.contains("Edit pending #6"), "{editing_text}");

    // Also verify terminal cursor renders in main composer during edit.
    let (_, cursor) = render_to_buffer_and_cursor(&state, cramped.width, cramped.height);
    let rects = cockpit_rects(Size::new(cramped.width, cramped.height), &state);
    let text_rect = composer_text_rect(rects.input);
    assert_eq!(cursor.y, text_rect.y);
}
