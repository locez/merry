use super::HandoffLaunchMode;
use crate::tui::{
    command::PaletteCommand,
    command_controller::run_palette_command,
    completion::CompletionSources,
    controller::{
        ControllerCompletion, ControllerEffect, apply_controller_completion, handle_key_action,
        handle_key_event, handle_mouse_input, handle_mouse_scroll_down_by,
        handle_mouse_scroll_up_by,
    },
    keymap::{KeyAction, Keymap},
    overlay::Overlay,
    projector::TuiProjector,
    render::{prepare_viewport, render_to_buffer, render_to_text},
    state::{TimelineItem, TuiState},
    text_interaction::MouseInput,
    theme::TuiTheme,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::{
    HandoffDistillOutcome,
    events::{AgentRunState, SessionId},
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Size},
};
use std::path::Path;

fn test_state(workspace: &Path) -> TuiState {
    TuiState::new(
        workspace.to_path_buf(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

fn find_text_position(buf: &Buffer, needle: &str) -> Option<(u16, u16)> {
    let area = buf.area;
    for y in area.y..area.y + area.height {
        let mut row = String::new();
        let mut xs = Vec::new();
        for x in area.x..area.x + area.width {
            let sym = buf[(x, y)].symbol();
            for _ in sym.chars() {
                xs.push(x);
            }
            row.push_str(sym);
        }
        if let Some(byte_idx) = row.find(needle) {
            let char_idx = row[..byte_idx].chars().count();
            return Some((*xs.get(char_idx)?, y));
        }
    }
    None
}

fn sample_handoff_outcome() -> HandoffDistillOutcome {
    let long_body = (1..=35)
        .map(|i| format!("- Verified step line {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    HandoffDistillOutcome {
        source_session_id: SessionId::new("session-parent-12345678").expect("id"),
        relative_path: ".merry/handoffs/20261217-153000-auth-refactor.md".to_owned(),
        title: "Auth Refactor".to_owned(),
        content: format!(
            "---\nsource_session_id: \"session-parent-12345678\"\ncreated_at: 2026-12-17T15:30:00Z\n---\n\n\
             # Handoff: Auth Refactor\n\n## Objective & Non-Goals\n{long_body}\n\nTAIL_HANDOFF_MARKER"
        ),
    }
}

#[test]
fn handoff_slash_command_active_run_guard_generation_guard_and_preview_controls() {
    let temp = tempfile::tempdir().expect("tempdir");
    let sources = CompletionSources::from_skill_names(temp.path().to_path_buf(), &[]);
    let completion = sources
        .menu_for_input("/hand", 5, None)
        .expect("handoff completion");
    assert_eq!(completion.items()[0].value(), "/handoff");
    assert_eq!(completion.replacement_text(), Some("/handoff ".to_owned()));

    // Active-run guard rejects `/handoff`.
    let mut busy = test_state(temp.path());
    busy.set_run_state(AgentRunState::RunningModel);
    busy.insert_input_str("/handoff auth");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut busy),
        ControllerEffect::None
    );
    assert!(matches!(
        busy.timeline().last(),
        Some(TimelineItem::LocalCommand { title, .. }) if title == "Handoff unavailable"
    ));

    // Idle `/handoff focus` emits `StartHandoff { focus: Some("focus") }`.
    let mut idle = test_state(temp.path());
    idle.insert_input_str("/handoff focus on auth");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut idle),
        ControllerEffect::StartHandoff {
            focus: Some("focus on auth".to_owned()),
        }
    );
    assert_eq!(
        run_palette_command(PaletteCommand::Handoff, &mut idle),
        ControllerEffect::StartHandoff { focus: None }
    );

    // Esc triggers Interrupt while distillation is running; session mutations & submits stay blocked.
    let gen_1 = idle.begin_handoff_distillation();
    let distilling_render = render_to_text(&idle, 100, 20);
    assert!(
        distilling_render.contains("Distilling handoff…")
            && distilling_render.contains("[Esc stop]")
            && distilling_render.contains("Handoff distilling session… (Esc to cancel)"),
        "distilling state should animate in status bar with [Esc stop]:\n{distilling_render}"
    );
    idle.insert_input_str("racing message");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut idle),
        ControllerEffect::None,
        "submit during handoff distillation must be blocked"
    );
    assert_eq!(
        idle.input_text(),
        "racing message",
        "draft must remain intact when submit is blocked during distillation"
    );
    idle.clear_input();
    for cmd in [
        PaletteCommand::NewSession,
        PaletteCommand::ResumeSession,
        PaletteCommand::SaveSession,
        PaletteCommand::CompactContext,
        PaletteCommand::Handoff,
        PaletteCommand::Orchestrate,
    ] {
        assert_eq!(
            run_palette_command(cmd, &mut idle),
            ControllerEffect::None,
            "{cmd:?} must be blocked during handoff distillation"
        );
    }

    assert_eq!(
        handle_key_action(KeyAction::Interrupt, &mut idle),
        ControllerEffect::Interrupt
    );
    let mut projector = TuiProjector::default();
    let mut active_cancel: Option<tokio_util::sync::CancellationToken> = None;
    let timeline_len_before_cancel = idle.timeline().len();
    let shifted = idle.prepend_archived_segment_items(
        1,
        vec![
            TimelineItem::User {
                text: "Archived turn 1".to_owned(),
            },
            TimelineItem::Assistant {
                text: "Archived reply 1".to_owned(),
            },
        ],
    );
    assert_eq!(shifted, 2);
    idle.cancel_handoff_distillation();
    assert_eq!(idle.timeline().len(), timeline_len_before_cancel + shifted);
    let outcome = sample_handoff_outcome();
    assert!(!apply_controller_completion(
        ControllerCompletion::HandoffDistilled {
            generation: gen_1,
            result: Ok(Some(outcome.clone())),
        },
        &mut idle,
        &mut projector,
        &mut active_cancel,
    ));
    assert!(idle.overlay().is_none());

    // Starting a new distillation (gen_2) must not be clobbered by stale gen_1 completions.
    let gen_2 = idle.begin_handoff_distillation();
    active_cancel = Some(tokio_util::sync::CancellationToken::new());
    assert!(!apply_controller_completion(
        ControllerCompletion::HandoffDistilled {
            generation: gen_1,
            result: Ok(Some(outcome.clone())),
        },
        &mut idle,
        &mut projector,
        &mut active_cancel,
    ));
    assert!(active_cancel.is_some());
    assert!(idle.is_distilling_handoff());

    // R2: `/plan <prompt>` is also blocked while handoff distillation is in progress.
    idle.insert_input_paste("/plan draft migration");
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut idle),
        ControllerEffect::None
    );
    assert!(matches!(
        idle.timeline().last(),
        Some(TimelineItem::LocalCommand { title, body })
            if title == "Handoff in progress" && body.contains("Plan Mode with a prompt")
    ));

    // Matching generation cancellation & error completions update state cleanly.
    assert!(apply_controller_completion(
        ControllerCompletion::HandoffDistilled {
            generation: gen_2,
            result: Ok(None),
        },
        &mut idle,
        &mut projector,
        &mut active_cancel,
    ));
    assert!(active_cancel.is_none());
    assert!(!idle.is_distilling_handoff());

    let gen_3 = idle.begin_handoff_distillation();
    active_cancel = Some(tokio_util::sync::CancellationToken::new());
    assert!(apply_controller_completion(
        ControllerCompletion::HandoffDistilled {
            generation: gen_3,
            result: Err("workspace is read-only".to_owned()),
        },
        &mut idle,
        &mut projector,
        &mut active_cancel,
    ));
    assert!(matches!(idle.overlay(), Some(Overlay::Dialog(_))));
    idle.close_overlay();

    // Ready completion with matching generation opens HandoffPreviewOverlay.
    let gen_4 = idle.begin_handoff_distillation();
    active_cancel = Some(tokio_util::sync::CancellationToken::new());
    assert!(apply_controller_completion(
        ControllerCompletion::HandoffDistilled {
            generation: gen_4,
            result: Ok(Some(outcome.clone())),
        },
        &mut idle,
        &mut projector,
        &mut active_cancel,
    ));
    assert!(matches!(idle.overlay(), Some(Overlay::HandoffPreview(_))));

    let size = Size::new(100, 24);
    prepare_viewport(&mut idle, size);
    let initial = render_to_text(&idle, size.width, size.height);
    assert!(
        initial.contains("Auth Refactor")
            && initial.contains(".merry/handoffs/20261217-153000-auth-refactor.md")
            && initial.contains("Verified step line 01")
            && !initial.contains("TAIL_HANDOFF_MARKER"),
        "preview should open at top with path and title:\n{initial}"
    );

    // Scroll down via mouse wheel reveals tail marker; scroll up returns to top.
    handle_mouse_scroll_down_by(Position::new(20, 8), size, 40, &mut idle);
    assert!(render_to_text(&idle, size.width, size.height).contains("TAIL_HANDOFF_MARKER"));
    handle_mouse_scroll_up_by(Position::new(20, 8), size, 60, &mut idle);
    assert!(render_to_text(&idle, size.width, size.height).contains("Verified step line 01"));

    // Default mode is Orchestrate; Tab toggles to Direct; Enter confirms with selected mode.
    handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &mut idle);
    match handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut idle) {
        ControllerEffect::ConfirmHandoff(spec) => {
            assert_eq!(spec.source_file, outcome.relative_path);
            assert!(spec.source_is_workspace_file);
            assert_eq!(spec.title, "Auth Refactor");
            assert_eq!(spec.launch_mode, HandoffLaunchMode::Direct);
        }
        other => panic!("expected ConfirmHandoff, got {other:?}"),
    }
    assert!(idle.overlay().is_none());

    // Reopen, click [Direct], then Esc cancels cleanly.
    idle.open_handoff_preview(outcome);
    let buf = render_to_buffer(&idle, size.width, size.height);
    let (direct_x, direct_y) = find_text_position(&buf, "[Direct]").expect("[Direct] chip");
    handle_mouse_input(
        MouseInput::Down(Position::new(direct_x + 1, direct_y)),
        size,
        &mut idle,
    );
    if let Some(Overlay::HandoffPreview(view)) = idle.overlay() {
        assert_eq!(view.launch_mode(), HandoffLaunchMode::Direct);
    }
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut idle),
        ControllerEffect::None
    );
    assert!(idle.overlay().is_none());
}

#[test]
fn handoff_preview_supports_code_block_copy_and_link_click() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut state = test_state(temp.path());
    let content = "# Handoff: Snippet Preview\n\nSee [DocsGuide](https://example.com/docs).\n\n```sh\ncargo test --workspace\n```\n";
    let outcome = HandoffDistillOutcome {
        source_session_id: SessionId::new("session-parent-copy").expect("id"),
        relative_path: ".merry/handoffs/20261217-153000-snippet-preview.md".to_owned(),
        title: "Snippet Preview".to_owned(),
        content: content.to_owned(),
    };
    state.open_handoff_preview(outcome);
    let size = Size::new(100, 24);
    prepare_viewport(&mut state, size);
    let buf = render_to_buffer(&state, size.width, size.height);

    let (copy_x, copy_y) =
        find_text_position(&buf, "Copy").expect("fenced code block Copy control");
    let effect = handle_mouse_input(
        MouseInput::Down(Position::new(copy_x, copy_y)),
        size,
        &mut state,
    );
    assert_eq!(
        effect,
        ControllerEffect::CopyText("cargo test --workspace\n".to_owned()),
        "clicking code-block Copy in HandoffPreviewOverlay must copy the fenced snippet without leaked reply chrome"
    );

    let (link_x, link_y) = find_text_position(&buf, "DocsGuide").expect("markdown link");
    handle_mouse_input(
        MouseInput::Move(Position::new(link_x, link_y)),
        size,
        &mut state,
    );
    let hovered = state
        .overlay()
        .and_then(Overlay::child_timeline_state)
        .and_then(TuiState::hovered_link)
        .map(|link| link.url.as_str());
    assert_eq!(hovered, Some("https://example.com/docs"));

    handle_mouse_input(
        MouseInput::Down(Position::new(link_x, link_y)),
        size,
        &mut state,
    );
    let open = handle_mouse_input(
        MouseInput::Up(Position::new(link_x, link_y)),
        size,
        &mut state,
    );
    assert_eq!(
        open,
        ControllerEffect::OpenUrl("https://example.com/docs".to_owned())
    );

    // R6: Drag-selecting text in HandoffPreviewOverlay copies the selected text,
    // and clear_all_text_selections() clears an active overlay selection (e.g. on Resize).
    let (code_x, code_y) = find_text_position(&buf, "cargo test").expect("code line");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(code_x, code_y)),
            size,
            &mut state,
        ),
        ControllerEffect::None
    );
    assert_eq!(
        handle_mouse_input(
            MouseInput::Drag(Position::new(code_x + 9, code_y)),
            size,
            &mut state,
        ),
        ControllerEffect::None
    );
    assert!(
        state
            .overlay()
            .and_then(Overlay::child_timeline_state)
            .and_then(TuiState::text_selection)
            .is_some(),
        "active drag selection must live on HandoffPreviewOverlay child state"
    );
    // prepare_viewport must preserve active selection during drag.
    prepare_viewport(&mut state, size);
    assert!(
        state
            .overlay()
            .and_then(Overlay::child_timeline_state)
            .and_then(TuiState::text_selection)
            .is_some()
    );
    let copied = handle_mouse_input(
        MouseInput::Up(Position::new(code_x + 9, code_y)),
        size,
        &mut state,
    );
    match copied {
        ControllerEffect::CopyText(selected) => {
            assert!(
                selected.contains("cargo test"),
                "drag selection should copy selected snippet, got {selected:?}"
            );
        }
        other => panic!("expected CopyText from drag selection, got {other:?}"),
    }

    // Start another selection and verify clear_all_text_selections() clears it (Resize path).
    handle_mouse_input(
        MouseInput::Down(Position::new(code_x, code_y)),
        size,
        &mut state,
    );
    handle_mouse_input(
        MouseInput::Drag(Position::new(code_x + 4, code_y)),
        size,
        &mut state,
    );
    assert!(
        state
            .overlay()
            .and_then(Overlay::child_timeline_state)
            .and_then(TuiState::text_selection)
            .is_some()
    );
    state.clear_all_text_selections();
    assert!(
        state
            .overlay()
            .and_then(Overlay::child_timeline_state)
            .and_then(TuiState::text_selection)
            .is_none()
    );
}
