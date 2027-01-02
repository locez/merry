use crate::tui::{
    controller::{
        ControllerEffect, apply_clipboard_image_completion, handle_key_action, handle_key_event,
        handle_paste_event,
    },
    keymap::{KeyAction, KeyBinding, Keymap},
    state::{TimelineItem, TuiState},
    tests::{draft_image, text_submission},
    theme::TuiTheme,
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use merry::events::AgentRunState;

#[test]
fn configured_image_paste_binding_replaces_the_default() {
    let keymap = Keymap::from_config(&crate::config::TuiKeymapToml {
        paste_image: Some("ctrl+n".to_owned()),
        ..crate::config::TuiKeymapToml::default()
    })
    .expect("configured keymap should validate");

    assert_eq!(
        keymap.action_for(KeyBinding::new(KeyCode::Char('n'), KeyModifiers::CONTROL)),
        Some(KeyAction::PasteImage)
    );
    assert_eq!(
        keymap.action_for(KeyBinding::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
        None
    );
}

#[test]
fn controller_only_starts_image_paste_from_the_main_composer() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );

    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut state,
        ),
        ControllerEffect::PasteImage
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::SUPER),
            &mut state,
        ),
        ControllerEffect::PasteImage
    );

    state.open_command_palette();
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &mut state,
        ),
        ControllerEffect::None
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::SUPER),
            &mut state,
        ),
        ControllerEffect::None
    );
}

#[test]
fn clipboard_image_completion_updates_the_draft_or_reports_a_nonfatal_diagnostic() {
    let mut state = super::test_state();
    state.insert_input_str("before ");

    apply_clipboard_image_completion(Ok(vec![draft_image(9)]), &mut state);
    assert_eq!(state.input_text(), "before [Image #1]");

    apply_clipboard_image_completion(Err("clipboard has no image".to_owned()), &mut state);
    assert_eq!(state.input_text(), "before [Image #1]");
    assert!(matches!(
        state.timeline().last(),
        Some(TimelineItem::Diagnostic { title, body })
            if title == "clipboard_image" && body == "clipboard has no image"
    ));

    // Multi-attachment completion separates entries with spaces and enforces MAX_USER_IMAGES.
    state.clear_input();
    apply_clipboard_image_completion(Ok(vec![draft_image(1), draft_image(2)]), &mut state);
    assert_eq!(state.input_text(), "[Image #1] [Image #2]");

    let overflow = vec![draft_image(3); merry::events::MAX_USER_IMAGES];
    apply_clipboard_image_completion(Ok(overflow), &mut state);
    assert_eq!(state.input_image_count(), merry::events::MAX_USER_IMAGES);
    assert!(matches!(
        state.timeline().last(),
        Some(TimelineItem::Diagnostic { title, body })
            if title == "clipboard_image" && body.contains("at most")
    ));
}

#[test]
fn paste_event_only_auto_attaches_media_paths_in_active_main_composer() {
    use crate::permission_prompt::PermissionReviewView;

    let mut state = super::test_state();
    // Active composer and space-escaped `" /attach "` both trigger auto-attach.
    for prefix in ["", " /attach "] {
        state.clear_input();
        state.insert_input_str(prefix);
        assert_eq!(
            handle_paste_event("/tmp/report.pdf", &mut state),
            ControllerEffect::AttachPastedPaths {
                raw_text: "/tmp/report.pdf".into(),
                paths: vec!["/tmp/report.pdf".into()],
                draft_generation: state.input_draft_generation(),
            }
        );
        assert_eq!(state.input_text(), prefix);
    }

    let assert_plain = |state: &mut TuiState, text: &str, expected: &str| {
        assert_eq!(handle_paste_event(text, state), ControllerEffect::None);
        assert_eq!(state.input_text(), expected);
    };

    // Non-media paths and `/attach ` / `/attach\t` drafts stay plain text.
    for (prefix, pasted) in [
        ("", "/tmp/main.rs"),
        ("/attach ", "file:///tmp/my%20file.pdf"),
        ("/attach\t", "/tmp/report.pdf"),
    ] {
        state.clear_input();
        state.insert_input_str(prefix);
        assert_plain(&mut state, pasted, &format!("{prefix}{pasted}"));
    }

    // Shell mode, overlays, permission dock, and history search never trigger auto-attach.
    state.clear_input();
    state.enter_shell_mode();
    assert_plain(&mut state, "/tmp/clip.mp4", "/tmp/clip.mp4");
    state.exit_shell_mode();

    state.clear_input();
    state.open_command_palette();
    assert_plain(&mut state, "/tmp/report.pdf", "");
    state.close_overlay();

    state.open_permission_review_view(PermissionReviewView::from_plain_text(
        "req-paste".into(),
        "details".into(),
    ));
    assert_plain(&mut state, "/tmp/report.pdf", "");
    state.dismiss_permission_review();

    state.record_input_history("earlier");
    state.begin_or_older_history_search();
    let eff = handle_paste_event("/tmp/report.pdf", &mut state);
    assert_eq!(eff, ControllerEffect::None);
    assert_eq!(
        state.history_search().map(|s| s.query()),
        Some("/tmp/report.pdf")
    );
}

#[test]
fn controller_ctrl_j_inserts_newline_without_submitting() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.insert_input_str("first");

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &mut state,
    );
    state.insert_input_str("second");

    assert_eq!(effect, ControllerEffect::None);
    assert_eq!(state.input_text(), "first\nsecond");
}

#[test]
fn controller_configured_insert_newline_binding_takes_precedence() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::from_config(&crate::config::TuiKeymapToml {
            insert_newline: Some("ctrl+r".to_owned()),
            ..crate::config::TuiKeymapToml::default()
        })
        .unwrap(),
        TuiTheme::default(),
    );

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        &mut state,
    );

    assert_eq!(effect, ControllerEffect::None);
    assert_eq!(state.input_text(), "\n");
}

#[test]
fn controller_ctrl_c_clears_input_before_quitting_on_empty_input() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.insert_input_str("draft");

    let first = handle_key_event(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut state,
    );

    assert_eq!(first, ControllerEffect::None);
    assert_eq!(state.input_text(), "");

    let second = handle_key_event(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut state,
    );

    assert_eq!(second, ControllerEffect::Quit);
}

#[test]
fn controller_ctrl_c_quit_confirmation_resets_after_new_input() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );

    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut state,
        ),
        ControllerEffect::None
    );

    state.insert_input_str("draft");

    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut state),
        ControllerEffect::Submit(text_submission("draft"))
    );
    assert_eq!(state.input_text(), "");

    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut state,
        ),
        ControllerEffect::None
    );

    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut state,
        ),
        ControllerEffect::Quit
    );
}

#[test]
fn controller_respects_configured_ctrl_c_interrupt_binding() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::from_config(&crate::config::TuiKeymapToml {
            interrupt: Some("ctrl+c".to_owned()),
            ..crate::config::TuiKeymapToml::default()
        })
        .unwrap(),
        TuiTheme::default(),
    );
    state.set_run_state(AgentRunState::RunningModel);

    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut state,
    );

    assert_eq!(effect, ControllerEffect::Interrupt);
}

#[test]
fn controller_ctrl_c_interrupts_active_streaming_without_quitting_tui() {
    use crate::tui::controller::project_local_effect;

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);

    // A stale idle quit-arm is cleared as soon as an active run starts.
    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::None);
    assert!(state.is_quit_armed());

    state.set_run_state(AgentRunState::RunningModel);
    state.push_timeline_item(TimelineItem::Assistant {
        text: "partial stream".to_owned(),
    });
    assert!(!state.is_quit_armed());

    // Single Ctrl+C on empty composer cooperatively interrupts the active turn.
    let first = handle_key_event(ctrl_c, &mut state);
    assert_eq!(first, ControllerEffect::Interrupt);
    assert!(!state.is_quit_armed());
    project_local_effect(&first, &mut state);
    assert!(state.is_interrupting());

    // A second Ctrl+C while stopping reinforces stop feedback instead of exiting the TUI.
    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::None);
    assert!(!state.is_quit_armed());
    assert!(matches!(
        state.timeline().last(),
        Some(TimelineItem::Muted { title, detail })
            if title == "⊘ Stopping…" && detail == "waiting for current step"
    ));

    // Once the run returns to idle, double Ctrl+C resumes normal quit confirmation.
    state.set_run_state(AgentRunState::WaitingForInput);
    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::None);
    assert!(state.is_quit_armed());
    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::Quit);

    // Esc still interrupts an active turn directly and repeats feedback while stopping.
    state.set_run_state(AgentRunState::RunningTool);
    let esc_stop = handle_key_event(esc, &mut state);
    assert_eq!(esc_stop, ControllerEffect::Interrupt);
    project_local_effect(&esc_stop, &mut state);
    assert!(state.is_interrupting());
    assert_eq!(handle_key_event(esc, &mut state), ControllerEffect::None);
}

#[test]
fn controller_ctrl_c_clears_draft_before_interrupting_active_run_and_cancels_handoff() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

    state.set_run_state(AgentRunState::RunningModel);
    state.insert_input_str("queued follow-up");

    // First Ctrl+C clears non-empty draft without arming quit or interrupting the active turn.
    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::None);
    assert_eq!(state.input_text(), "");
    assert!(!state.is_quit_armed());

    // Second Ctrl+C on empty composer interrupts the active run cleanly.
    assert_eq!(
        handle_key_event(ctrl_c, &mut state),
        ControllerEffect::Interrupt
    );
    assert!(!state.is_quit_armed());

    // Single Ctrl+C during handoff distillation with empty composer also cancels cleanly.
    state.set_run_state(AgentRunState::WaitingForInput);
    let _ = state.begin_handoff_distillation();
    assert_eq!(
        handle_key_event(ctrl_c, &mut state),
        ControllerEffect::Interrupt
    );
    assert!(!state.is_quit_armed());
}

#[test]
fn controller_ctrl_c_clearing_streaming_draft_preserves_undo_redo_history() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let ctrl_z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL);
    let ctrl_y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);

    state.set_run_state(AgentRunState::RunningModel);
    // Build multiple undo checkpoints before clearing the draft during streaming.
    state.insert_input_str("first");
    state.insert_input_str(" second");
    state.insert_input_str(" third");
    assert_eq!(state.input_text(), "first second third");

    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::None);
    assert_eq!(state.input_text(), "");
    assert!(!state.is_quit_armed());

    // Ctrl+Z recovers prior undo checkpoints instead of finding wiped undo history.
    assert_eq!(handle_key_event(ctrl_z, &mut state), ControllerEffect::None);
    assert_eq!(state.input_text(), "first second");
    assert_eq!(handle_key_event(ctrl_z, &mut state), ControllerEffect::None);
    assert_eq!(state.input_text(), "first");

    // Redo steps back forward cleanly.
    assert_eq!(handle_key_event(ctrl_y, &mut state), ControllerEffect::None);
    assert_eq!(state.input_text(), "first second");
}

#[test]
fn controller_ctrl_c_key_repeat_across_interrupt_boundary_never_quits() {
    use crate::tui::controller::project_local_effect;

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let ctrl_c_press = KeyEvent::new_with_kind(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
        KeyEventKind::Press,
    );
    let ctrl_c_repeat = KeyEvent::new_with_kind(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
        KeyEventKind::Repeat,
    );

    state.set_run_state(AgentRunState::RunningModel);

    // Initial fresh Press interrupts the active run.
    let first = handle_key_event(ctrl_c_press, &mut state);
    assert_eq!(first, ControllerEffect::Interrupt);
    project_local_effect(&first, &mut state);
    assert!(state.is_interrupting());

    // Held Ctrl+C repeats while Interrupting never arm quit.
    assert_eq!(
        handle_key_event(ctrl_c_repeat, &mut state),
        ControllerEffect::None
    );
    assert!(!state.is_quit_armed());

    // Runtime transitions back to WaitingForInput while key repeats are still arriving:
    // repeats must neither arm nor confirm quit.
    state.set_run_state(AgentRunState::WaitingForInput);
    for _ in 0..3 {
        assert_eq!(
            handle_key_event(ctrl_c_repeat, &mut state),
            ControllerEffect::None
        );
        assert!(!state.is_quit_armed());
    }

    // A deliberate fresh idle Press arms quit, held Repeat still cannot confirm quit,
    // and only a second fresh Press exits.
    assert_eq!(
        handle_key_event(ctrl_c_press, &mut state),
        ControllerEffect::None
    );
    assert!(state.is_quit_armed());
    assert_eq!(
        handle_key_event(ctrl_c_repeat, &mut state),
        ControllerEffect::None
    );
    assert!(state.is_quit_armed());
    assert_eq!(
        handle_key_event(ctrl_c_press, &mut state),
        ControllerEffect::Quit
    );
}

#[test]
fn configured_navigation_bindings_take_precedence() {
    let keymap = Keymap::from_config(&crate::config::TuiKeymapToml {
        history_previous: Some("ctrl+p".to_owned()),
        history_next: Some("ctrl+n".to_owned()),
        review_previous_user_input: Some("ctrl+u".to_owned()),
        scroll_up: Some("up".to_owned()),
        scroll_down: Some("down".to_owned()),
        ..crate::config::TuiKeymapToml::default()
    })
    .unwrap();

    assert_eq!(
        keymap.action_for(KeyBinding::new(KeyCode::Char('p'), KeyModifiers::CONTROL,)),
        Some(KeyAction::HistoryPrevious)
    );
    assert_eq!(
        keymap.action_for(KeyBinding::new(KeyCode::Char('n'), KeyModifiers::CONTROL,)),
        Some(KeyAction::HistoryNext)
    );
    assert_eq!(
        keymap.action_for(KeyBinding::new(KeyCode::Up, KeyModifiers::NONE)),
        Some(KeyAction::ScrollUp)
    );
    assert_eq!(
        keymap.action_for(KeyBinding::new(KeyCode::Down, KeyModifiers::NONE)),
        Some(KeyAction::ScrollDown)
    );
    assert_eq!(
        keymap.action_for(KeyBinding::new(KeyCode::Char('u'), KeyModifiers::CONTROL,)),
        Some(KeyAction::ReviewPreviousUserInput)
    );
}

#[test]
fn ctrl_r_searches_history_and_enter_keeps_the_line() {
    use crate::tui::render::render_to_text;

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.record_input_history("older cargo");
    state.record_input_history("newer cargo test");
    state.insert_input_str("keep me");

    let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert_eq!(handle_key_event(ctrl_r, &mut state), ControllerEffect::None);
    // Draft stays untouched while the search filter and candidate list are shown.
    assert_eq!(state.input_text(), "keep me");
    assert_eq!(state.history_search().unwrap().query(), "");
    assert_eq!(state.history_search().unwrap().selected_pos(), 0);
    assert!(state.interaction_status_text().contains("Ctrl+R select"));
    let open_view = render_to_text(&state, 90, 14);
    assert!(open_view.contains("Search history · 1/2"), "{open_view}");
    assert!(open_view.contains("❯ newer cargo test"), "{open_view}");
    assert!(open_view.contains("older cargo"), "{open_view}");
    assert!(open_view.contains("Type to filter history"), "{open_view}");

    // Ctrl+R / Down steps to older match; Ctrl+S / Up steps back to newer match.
    assert_eq!(handle_key_event(ctrl_r, &mut state), ControllerEffect::None);
    assert_eq!(state.history_search().unwrap().selected_pos(), 1);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            &mut state
        ),
        ControllerEffect::None
    );
    assert_eq!(state.history_search().unwrap().selected_pos(), 0);

    // Typing edits the filter query directly in the composer (never the draft).
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    assert_eq!(state.history_search().unwrap().query(), "z");
    assert!(state.interaction_status_text().contains("No history match"));
    let empty_view = render_to_text(&state, 90, 14);
    assert!(
        empty_view.contains("No matching history entries"),
        "{empty_view}"
    );
    assert!(empty_view.contains("❯ z"), "{empty_view}");

    // Backspace edits the filter query cleanly and restores matches.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    assert_eq!(state.history_search().unwrap().query(), "");

    // Filter with "test" (case-insensitive) and verify Ctrl+A selects the filter, not draft.
    for ch in "TEST".chars() {
        assert_eq!(
            handle_key_event(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut state
            ),
            ControllerEffect::None
        );
    }
    assert_eq!(state.history_search().unwrap().matches().len(), 1);
    assert!(state.interaction_status_text().contains("History · TEST"));

    // Ctrl+A + Backspace clears the whole filter query while keeping search open.
    handle_key_event(
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        &mut state,
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        &mut state,
    );
    assert!(state.history_search_active());
    assert_eq!(state.history_search().unwrap().query(), "");

    // Type 't' to match "newer cargo test" and press Enter to load into composer.
    handle_key_event(
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE),
        &mut state,
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    assert_eq!(state.input_text(), "newer cargo test");
    assert!(!state.history_search_active());

    // Down restores the original draft.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    assert_eq!(state.input_text(), "keep me");
}

#[test]
fn esc_and_empty_backspace_cancel_history_search() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.record_input_history("alpha");
    state.insert_input_str("draft");

    let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    handle_key_event(ctrl_r, &mut state);
    assert!(state.history_search_active());
    assert_eq!(state.input_text(), "draft");
    handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    assert!(!state.history_search_active());
    assert_eq!(state.input_text(), "draft");

    handle_key_event(ctrl_r, &mut state);
    handle_key_event(
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        &mut state,
    );
    assert!(!state.history_search_active());
    assert_eq!(state.input_text(), "draft");

    handle_key_event(ctrl_r, &mut state);
    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::None);
    assert!(!state.history_search_active());
    assert_eq!(state.input_text(), "draft");
    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::None);
    assert_eq!(state.input_text(), "");
}

#[cfg(not(feature = "web"))]
#[test]
fn open_session_in_browser_config_validates_syntax_without_binding_when_web_is_disabled() {
    let keymap = Keymap::from_config(&crate::config::TuiKeymapToml {
        open_session_in_browser: Some("ctrl+g".to_owned()),
        ..crate::config::TuiKeymapToml::default()
    })
    .expect("open_session_in_browser should remain accepted by config");
    assert_eq!(
        keymap.action_for(KeyBinding::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        None
    );

    let error = Keymap::from_config(&crate::config::TuiKeymapToml {
        open_session_in_browser: Some("invalid+chord".to_owned()),
        ..crate::config::TuiKeymapToml::default()
    })
    .expect_err("invalid key syntax should still fail validation");
    assert!(error.to_string().contains("unsupported TUI key binding"));
}
