use super::*;
use std::sync::Arc;

fn draft_image(marker: u8) -> DraftImage {
    DraftImage::new(
        Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, marker]),
        2,
        3,
    )
    .expect("valid draft image")
}

#[test]
fn image_placeholder_is_atomic_for_cursor_backspace_and_delete() {
    let mut input = TextInput::default();
    input.insert_str("before ");
    let image_start = input.cursor_byte_index();
    input
        .insert_image(draft_image(1))
        .expect("image should insert");
    let image_end = input.cursor_byte_index();
    input.insert_str(" after");

    input.cursor = image_end;
    input.move_left_with_selection(false);
    assert_eq!(input.cursor_byte_index(), image_start);
    input.move_right_with_selection(false);
    assert_eq!(input.cursor_byte_index(), image_end);

    input.backspace();
    assert_eq!(input.text(), "before  after");
    assert!(input.image_elements().is_empty());

    input.cursor = "before ".len();
    input
        .insert_image(draft_image(2))
        .expect("replacement image should insert");
    input.cursor = "before ".len();
    input.delete();
    assert_eq!(input.text(), "before  after");
    assert!(input.image_elements().is_empty());
}

#[test]
fn replacing_inside_an_image_removes_the_whole_element_and_tracks_utf8_shifts() {
    let mut input = TextInput::default();
    input.insert_str("你");
    input
        .insert_image(draft_image(1))
        .expect("image should insert");
    input.insert_str("好");
    assert_eq!(input.text(), "你[Image #1]好");

    input.replace_range("你[Im".len().."你[Image".len(), "X");

    assert_eq!(input.text(), "你X好");
    assert_eq!(input.cursor_byte_index(), "你X".len());
    assert!(input.image_elements().is_empty());
}

#[test]
fn deleting_an_earlier_image_renumbers_remaining_labels() {
    let mut input = TextInput::default();
    input
        .insert_image(draft_image(1))
        .expect("first image should insert");
    input.insert_str(" ");
    input
        .insert_image(draft_image(2))
        .expect("second image should insert");
    assert_eq!(input.text(), "[Image #1] [Image #2]");

    input.cursor = 0;
    input.delete();

    assert_eq!(input.text(), " [Image #1]");
    assert_eq!(input.image_elements().len(), 1);
    assert_eq!(input.image_elements()[0].placeholder, "[Image #1]");
}

#[test]
fn submission_expands_large_paste_keeps_images_and_builds_text_only_history() {
    let mut input = TextInput::default();
    let pasted = "p".repeat(PASTE_PLACEHOLDER_THRESHOLD_CHARS);
    input.insert_str("start ");
    input.insert_paste(&pasted);
    input.insert_str(" ");
    input
        .insert_image(draft_image(7))
        .expect("image should insert");
    input.insert_str(" end");

    let submission = input
        .take_submission()
        .expect("submission should remain valid")
        .expect("submission should be nonblank");

    assert_eq!(submission.text, format!("start {pasted} [Image #1] end"));
    assert_eq!(submission.history_text, format!("start {pasted}  end"));
    assert_eq!(submission.images.len(), 1);
    assert_eq!(submission.images[0].label(), "[Image #1]");
    assert_eq!(submission.images[0].png_bytes()[8], 7);
    assert!(input.text().is_empty());

    let mut history = InputHistory::default();
    history.record(&submission.history_text);
    let mut restored = TextInput::default();
    history.previous(&mut restored, "");
    assert_eq!(restored.text(), format!("start {pasted}  end"));
    assert!(restored.image_elements().is_empty());
}

#[test]
fn viewport_marks_image_placeholders_and_clear_releases_payloads() {
    let bytes = Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 9]);
    let image = DraftImage::new(Arc::clone(&bytes), 2, 3).expect("valid draft image");
    let mut input = TextInput::default();
    input.insert_image(image).expect("image should insert");
    assert_eq!(Arc::strong_count(&bytes), 2);

    let viewport = input.viewport(80);
    assert_eq!(viewport.highlighted_placeholders, ["[Image #1]"]);

    input.clear();
    assert_eq!(Arc::strong_count(&bytes), 1);
}

#[test]
fn ctrl_a_and_cmd_a_select_all_and_edits_replace_selection() {
    let mut input = TextInput::default();
    input.insert_str("hello world");

    input.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(input.selection_range(), Some(0..11));
    assert_eq!(input.selected_text().as_deref(), Some("hello world"));

    // Typing replaces the selected range.
    input.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE));
    assert_eq!(input.text(), "X");
    assert_eq!(input.selection_range(), None);

    // Cmd+A (SUPER) also selects all and Backspace deletes it.
    input.insert_str("yz");
    input.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::SUPER));
    assert_eq!(input.selection_range(), Some(0..3));
    input.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(input.text(), "");
    assert_eq!(input.selection_range(), None);
}

#[test]
fn shift_arrows_extend_selection_and_plain_arrows_collapse_to_bounds() {
    let mut input = TextInput::default();
    input.insert_str("alpha beta");

    input.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
    input.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
    assert_eq!(input.selected_text().as_deref(), Some("ta"));

    // Plain Left collapses to selection start.
    input.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(input.selection_range(), None);
    assert_eq!(input.cursor_byte_index(), "alpha be".len());

    // Shift+Home selects to line start, plain Right collapses to selection end.
    input.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::SHIFT));
    assert_eq!(input.selected_text().as_deref(), Some("alpha be"));
    input.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(input.selection_range(), None);
    assert_eq!(input.cursor_byte_index(), "alpha be".len());
}

#[test]
fn word_navigation_and_deletion_respect_boundaries_and_atoms() {
    let mut input = TextInput::default();
    input.insert_str("foo bar ");
    input
        .insert_image(draft_image(3))
        .expect("image should insert");
    input.insert_str(" baz");

    // Jump left over "baz", then over [Image #1], then over "bar".
    input.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
    assert_eq!(&input.text()[input.cursor_byte_index()..], "baz");
    input.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
    assert_eq!(&input.text()[input.cursor_byte_index()..], "[Image #1] baz");
    input.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
    assert_eq!(
        &input.text()[input.cursor_byte_index()..],
        "bar [Image #1] baz"
    );

    // Alt+Delete removes "bar", leaving the trailing space + image.
    input.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::ALT));
    assert_eq!(input.text(), "foo  [Image #1] baz");

    // Jump to end and Ctrl+Backspace removes "baz".
    input.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    input.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL));
    assert_eq!(input.text(), "foo  [Image #1] ");
}

#[test]
fn undo_and_redo_restore_edits_and_atomic_images() {
    let mut input = TextInput::default();
    input.insert_str("hello ");
    input
        .insert_image(draft_image(5))
        .expect("image should insert");
    assert_eq!(input.text(), "hello [Image #1]");

    input.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    input.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(input.text(), "");
    assert!(input.image_elements().is_empty());

    // Ctrl+Z restores the full text + atomic image.
    input.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(input.text(), "hello [Image #1]");
    assert_eq!(input.image_elements().len(), 1);

    // Ctrl+Shift+Z (or Ctrl+Y) redoes the deletion.
    input.handle_key(KeyEvent::new(
        KeyCode::Char('Z'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    assert_eq!(input.text(), "");

    // Cmd+Z undoes again.
    input.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::SUPER));
    assert_eq!(input.text(), "hello [Image #1]");
}

#[test]
fn super_and_alt_ascii_chords_never_leak_literal_characters() {
    let mut input = TextInput::default();
    input.insert_str("keep");
    input.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::SUPER));
    input.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
    assert_eq!(input.text(), "keep");
}

#[test]
fn viewport_exposes_row_selections_and_maps_clicks() {
    let mut input = TextInput::default();
    input.insert_str("abcdef\nghijkl");
    input.select_all();

    let viewport = input.viewport_rows(16, 4);
    assert_eq!(viewport.row_selections, vec![Some(0..6), Some(0..6)]);

    input.move_to_viewport_position(16, 4, 0, 2, false);
    assert_eq!(input.selection_range(), None);
    assert_eq!(input.cursor_byte_index(), 2);

    input.move_to_viewport_position(16, 4, 1, 3, true);
    assert_eq!(input.selected_text().as_deref(), Some("cdef\nghi"));
}

#[test]
fn shell_output_expands_on_submit_omits_in_history_and_disables_plain_text() {
    let mut input = TextInput::default();
    let shell_id = UserShellId(42);
    let expanded = "<user_shell_output command=\"cargo test\" cwd=\".\" status=\"exit 101\">\nfailed\n</user_shell_output>";

    input.insert_str("check ");
    input.insert_shell_output(shell_id, "[! cargo test]".to_owned(), expanded.to_owned());
    input.insert_str(" please");

    assert_eq!(input.text(), "check [! cargo test] please");
    assert_eq!(input.plain_text(), None);
    assert!(input.contains_shell_output());
    assert!(!input.contains_image());
    assert_eq!(input.shell_output_ids(), vec![shell_id]);
    assert_eq!(
        input.rendered_text(true),
        format!("check {expanded} please")
    );
    assert_eq!(input.rendered_text(false), "check  please");
    assert_eq!(input.history_text(), "check  please");
    assert_eq!(input.note_text(), "check  please");

    let submission = input
        .take_submission()
        .expect("submission should succeed")
        .expect("submission should be non-empty");
    assert_eq!(submission.text, format!("check {expanded} please"));
    assert_eq!(submission.history_text, "check  please");
    assert!(submission.images.is_empty());
    assert!(!input.contains_shell_output());
    assert!(input.shell_output_ids().is_empty());
}

#[test]
fn shell_output_is_atomic_for_navigation_backspace_undo_redo_and_highlights() {
    let mut input = TextInput::default();
    let first = UserShellId(1);
    let second = UserShellId(2);
    input.insert_str("see ");
    let chip_start = input.cursor_byte_index();
    input.insert_shell_output(first, "[! git status]".to_owned(), "<out1/>".to_owned());
    let chip_end = input.cursor_byte_index();
    input.insert_str(" and ");
    input
        .insert_image(draft_image(4))
        .expect("image should insert");
    input.insert_str(" ");
    input.insert_shell_output(second, "[! cargo check]".to_owned(), "<out2/>".to_owned());

    // Both Image and ShellOutput placeholders are exposed for chip highlighting.
    let single_vp = input.viewport(120);
    assert_eq!(
        single_vp.highlighted_placeholders,
        vec!["[! git status]", "[Image #1]", "[! cargo check]"]
    );
    let rows_vp = input.viewport_rows(120, 4);
    assert_eq!(
        rows_vp.highlighted_placeholders,
        vec!["[! git status]", "[Image #1]", "[! cargo check]"]
    );
    assert_eq!(input.shell_output_ids(), vec![first, second]);

    // Atomic Left / Right stepping across the shell chip.
    input.cursor = chip_end;
    input.move_left_with_selection(false);
    assert_eq!(input.cursor_byte_index(), chip_start);
    input.move_right_with_selection(false);
    assert_eq!(input.cursor_byte_index(), chip_end);

    // Single Backspace deletes the entire shell chip cleanly.
    input.backspace();
    assert_eq!(input.text(), "see  and [Image #1] [! cargo check]");
    assert_eq!(input.shell_output_ids(), vec![second]);

    // Undo restores the deleted shell chip; Redo removes it again.
    assert!(input.undo());
    assert_eq!(
        input.text(),
        "see [! git status] and [Image #1] [! cargo check]"
    );
    assert_eq!(input.shell_output_ids(), vec![first, second]);

    assert!(input.redo());
    assert_eq!(input.text(), "see  and [Image #1] [! cargo check]");
    assert_eq!(input.shell_output_ids(), vec![second]);
}
