use super::{
    command::PaletteCommand,
    command_controller::run_palette_command,
    completion::{CompletionKind, CompletionSources},
    controller::{ControllerEffect, handle_key_action, handle_key_event, project_local_effect},
    input::{DraftImage, TuiSubmission},
    keymap::{KeyAction, Keymap},
    overlay::Overlay,
    projector::TuiProjector,
    render,
    state::{TimelineItem, TuiState},
    theme::TuiTheme,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{AgentRunState, ErrorInfo, RuntimeEvent, RuntimeEventSource, SessionId};
use ratatui::{Terminal, backend::TestBackend};
use std::sync::Arc;

fn state() -> TuiState {
    TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

fn text_submission(text: &str) -> TuiSubmission {
    TuiSubmission {
        text: text.to_owned(),
        history_text: text.to_owned(),
        images: Vec::new(),
    }
}

fn draft_image() -> DraftImage {
    DraftImage::new(
        Arc::<[u8]>::from([137, 80, 78, 71, 13, 10, 26, 10, 7]),
        2,
        3,
    )
    .expect("valid draft image")
}

fn sample_plan_document() -> merry::events::PlanDocument {
    merry::events::PlanDocument {
        summary: merry::events::PlanDocumentSummary {
            id: merry::events::PlanId::new("plan-1").expect("plan id"),
            title: "Slash test plan".to_owned(),
            file_name: "001-slash-test-plan.md".to_owned(),
            workspace_path: None,
            status: merry::events::PlanDocumentStatus::AwaitingApproval,
            revision: 1,
            created_at_ms: 1,
            updated_at_ms: 2,
        },
        content: "# Slash test plan\n\n- Step 1\n".to_owned(),
    }
}

fn assert_timeline_feedback(state: &TuiState, expected: &[&str]) {
    for (width, height) in [(50, 20), (80, 16), (120, 24)] {
        let rendered = render::render_to_text(state, width, height);
        for value in expected {
            assert!(
                rendered.contains(value),
                "{value:?} should render at {width}x{height}:\n{rendered}"
            );
        }
    }
}

fn run_cancelled_event() -> RuntimeEvent {
    RuntimeEvent::RunCancelled {
        diagnostic: ErrorInfo::new("cancelled", "runtime step cancelled")
            .expect("valid diagnostic"),
        source: runtime_source(),
    }
}

fn runtime_source() -> RuntimeEventSource {
    RuntimeEventSource::new(SessionId::new("slash-stop-test").expect("session id"), 1)
}

#[test]
fn slash_completion_uses_the_shared_registry_only_at_the_input_start() {
    let sources = CompletionSources::from_skill_names("/repo".into(), &[]);
    let all = sources
        .menu_for_input("/", 1, None)
        .expect("slash completion");
    let values = all
        .items()
        .iter()
        .map(|item| item.value())
        .collect::<Vec<_>>();
    assert!(
        all.items()
            .iter()
            .all(|item| item.kind() == &CompletionKind::Slash)
    );
    for expected in [
        "/code-review",
        "/compact",
        "/copy",
        "/exit",
        "/expand",
        "/handoff",
        "/help",
        "/model",
        "/new",
        "/orchestrate",
        "/plan",
        "/plans",
        "/resume",
        "/save",
        "/security-review",
        "/settings",
        "/shortcuts",
        "/skills",
        "/status",
        "/stop",
        "/tasks",
    ] {
        assert!(
            values.contains(&expected),
            "{expected} missing from slash completions: {values:?}"
        );
    }

    let save = sources
        .menu_for_input("/sa", 3, None)
        .expect("save completion");
    assert_eq!(save.items()[0].value(), "/save");
    assert!(save.items()[0].detail().is_some());
    assert!(sources.menu_for_input("hello", 5, None).is_none());
    assert!(sources.menu_for_input("hello /sa", 9, None).is_none());
    assert!(sources.menu_for_input("/xyz", 4, None).is_none());

    // Alias and substring queries surface matching canonical slash commands.
    let clear = sources
        .menu_for_input("/clear", 6, None)
        .expect("clear alias completion");
    assert_eq!(clear.items()[0].value(), "/new");
    assert_eq!(clear.selected_index(), 0);

    let review = sources
        .menu_for_input("/rev", 4, None)
        .expect("review substring completion");
    assert_eq!(
        review
            .items()
            .iter()
            .map(|item| item.value())
            .collect::<Vec<_>>(),
        vec!["/code-review", "/security-review"]
    );

    let middle = sources
        .menu_for_input("/save", 3, None)
        .expect("mid-token slash completion");
    assert_eq!(middle.replacement_range(), 0..5);
    assert_eq!(middle.replacement_text(), Some("/save".to_owned()));

    let compact = sources
        .menu_for_input("/comp", 5, None)
        .expect("compact completion");
    assert_eq!(compact.replacement_text(), Some("/compact ".to_owned()));
}

#[test]
fn slash_completion_does_not_auto_submit_multiline_or_attached_input() {
    let mut multiline = state();
    multiline.insert_input_str("/sa\nexplain");
    multiline.handle_input_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    for _ in 0..3 {
        multiline.handle_input_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    }
    assert!(multiline.completion_menu().is_none());

    let mut attached = state();
    attached.insert_input_str("/sa ");
    attached
        .insert_input_image(draft_image())
        .expect("image attaches");
    attached.handle_input_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    for _ in 0..3 {
        attached.handle_input_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    }
    assert!(attached.completion_menu().is_none());
}

#[test]
fn enter_executes_a_slash_completion_once_while_tab_only_completes() {
    let mut enter_state = state();
    enter_state.insert_input_str("/sa");
    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut enter_state,
    );
    assert_eq!(effect, ControllerEffect::SaveSession);
    assert_eq!(enter_state.input_text(), "");
    assert!(enter_state.input_history_entries().is_empty());

    let mut tab_state = state();
    tab_state.insert_input_str("/sa");
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &mut tab_state,
        ),
        ControllerEffect::None
    );
    assert_eq!(tab_state.input_text(), "/save");
    assert!(tab_state.completion_menu().is_none());
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut tab_state,
        ),
        ControllerEffect::SaveSession
    );

    let mut mid_token = state();
    mid_token.set_run_state(AgentRunState::RunningModel);
    mid_token.insert_input_str("/stop");
    for _ in 0..3 {
        mid_token.handle_input_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    }
    assert_eq!(
        mid_token
            .completion_menu()
            .and_then(|menu| menu.replacement_text()),
        Some("/stop".to_owned())
    );
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut mid_token,
        ),
        ControllerEffect::Interrupt
    );

    // Commands with required arguments (e.g. `/rename <title>`) complete on Enter
    // instead of firing immediately with empty arguments.
    let mut rename_complete = state();
    rename_complete.insert_input_str("/ren");
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut rename_complete,
        ),
        ControllerEffect::None
    );
    assert_eq!(rename_complete.input_text(), "/rename ");
    assert!(rename_complete.completion_menu().is_none());
    rename_complete.insert_input_str("只读");
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut rename_complete,
        ),
        ControllerEffect::RenameSession("只读".to_owned())
    );
    assert_eq!(rename_complete.input_text(), "");
}

#[test]
fn local_slash_commands_do_not_enter_user_history_or_runtime_queue() {
    let mut help = state();
    help.insert_input_str("/help");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut help),
        ControllerEffect::None
    );
    assert_eq!(help.input_text(), "");
    assert!(help.input_history_entries().is_empty());
    assert!(matches!(
        help.timeline().last(),
        Some(TimelineItem::LocalCommand { title, body })
            if title == "Command help" && body.contains("/status")
    ));

    let mut status = state();
    status.insert_input_str("/status");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut status),
        ControllerEffect::None
    );
    assert!(matches!(
        status.timeline().last(),
        Some(TimelineItem::LocalCommand { title, body })
            if title == "Session status"
                && body.contains("Run: ready")
                && body.contains("Plan: inactive")
                && body.contains("Workspace: /repo")
    ));
    assert!(
        status
            .timeline()
            .iter()
            .all(|item| !matches!(item, TimelineItem::User { .. }))
    );
}

#[test]
fn help_and_status_render_complete_bodies_at_supported_terminal_sizes() {
    for (width, height) in [(50, 20), (80, 16), (80, 24), (120, 24), (120, 36)] {
        let mut help = state();
        help.insert_input_str("/help");
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut help),
            ControllerEffect::None
        );
        let help_text = render::render_to_text(&help, width, height);
        for expected in [
            "Command help",
            "/new",
            "/clear",
            "/compact",
            "/copy",
            "/code-review",
            "/expand",
            "/orchestrate",
            "/security-review",
            "/model",
            "/resume",
            "/settings",
            "/help",
            "/save",
            "/status",
            "/stop",
            "Submit",
            "Commands",
            "Stop",
        ] {
            assert!(
                help_text.contains(expected),
                "{expected:?} should render at {width}x{height}:\n{help_text}"
            );
        }

        let mut status = state();
        status.insert_input_str("/status");
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut status),
            ControllerEffect::None
        );
        let status_text = render::render_to_text(&status, width, height);
        for expected in [
            "Session status",
            "Run: ready",
            "Model: gpt-test",
            "Usage:",
            "Plan: inactive",
            "Workspace: /repo",
        ] {
            assert!(
                status_text.contains(expected),
                "{expected:?} should render at {width}x{height}:\n{status_text}"
            );
        }
    }
}

#[test]
fn status_reports_every_runtime_state_and_the_current_plan_phase() {
    for (run_state, expected) in [
        (AgentRunState::WaitingForInput, "Run: ready"),
        (AgentRunState::RunningModel, "Run: running model"),
        (AgentRunState::RunningTool, "Run: running tool"),
        (AgentRunState::Interrupting, "Run: interrupting"),
        (AgentRunState::Closed, "Run: closed"),
    ] {
        let mut state = state();
        state
            .plan_mut()
            .set_mode(merry::events::PlanModeState::Active);
        state.plan_mut().upsert_plan(sample_plan_document());
        state.set_run_state(run_state);

        assert_eq!(
            run_palette_command(PaletteCommand::ShowStatus, &mut state),
            ControllerEffect::None
        );
        assert!(matches!(
            state.timeline().last(),
            Some(TimelineItem::LocalCommand { body, .. })
                if body.contains(expected) && body.contains("Plan: active (planning)")
        ));
    }
}

#[test]
fn palette_slash_commands_reveal_feedback_from_plan_overlay() {
    for (width, height) in [(50, 20), (80, 16), (120, 24)] {
        for (command, run_state, effect, expected) in [
            (
                PaletteCommand::ShowHelp,
                AgentRunState::WaitingForInput,
                ControllerEffect::None,
                "Commands",
            ),
            (
                PaletteCommand::ShowStatus,
                AgentRunState::WaitingForInput,
                ControllerEffect::None,
                "Workspace: /repo",
            ),
            (
                PaletteCommand::Interrupt,
                AgentRunState::RunningModel,
                ControllerEffect::Interrupt,
                "⊘ Stopping…",
            ),
            (
                PaletteCommand::SaveSession,
                AgentRunState::RunningTool,
                ControllerEffect::None,
                "Stop the active run",
            ),
        ] {
            let mut state = state();
            state.plan_mut().upsert_plan(sample_plan_document());
            state.open_plan_view(None);
            state.set_run_state(run_state);

            assert!(state.overlay().is_some());
            assert_eq!(run_palette_command(command, &mut state), effect);
            assert!(state.overlay().is_none());

            let rendered = render::render_to_text(&state, width, height);
            assert!(
                rendered.contains(expected),
                "{expected:?} should render for {command:?} at {width}x{height}:\n{rendered}"
            );
        }
    }
}

#[test]
fn invalid_slash_feedback_is_visible_and_remains_correctable() {
    for (input, expected) in [
        ("/unknown", "Unknown command"),
        ("/help now", "Command not run"),
    ] {
        let mut state = state();
        state
            .plan_mut()
            .set_mode(merry::events::PlanModeState::Active);
        state.insert_input_str(input);

        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut state),
            ControllerEffect::None
        );
        assert_eq!(state.input_text(), input);
        assert!(render::render_to_text(&state, 80, 16).contains(expected));
    }
}

#[test]
fn help_remains_complete_at_80_by_16() {
    let mut state = state();

    assert_eq!(
        run_palette_command(PaletteCommand::ShowHelp, &mut state),
        ControllerEffect::None
    );

    let rendered = render::render_to_text(&state, 80, 16);
    for expected in [
        "Command help",
        "/new",
        "/clear",
        "/resume",
        "/compact",
        "/copy",
        "/code-review",
        "/expand",
        "/handoff",
        "/orchestrate",
        "/security-review",
        "/model",
        "/settings",
        "/help",
        "/plan",
        "/plans",
        "/save",
        "/status",
        "/stop",
        "/tasks",
        "Submit",
        "Commands",
        "Stop",
    ] {
        assert!(
            rendered.contains(expected),
            "{expected:?} should render at 80x16:\n{rendered}"
        );
    }
}

#[test]
fn local_slash_input_bypasses_timeline_review_confirmation() {
    let mut timeline_review = state();
    timeline_review.push_timeline_item(TimelineItem::User {
        text: "earlier request".to_owned(),
    });
    timeline_review.jump_to_previous_user_input();
    timeline_review.insert_input_str("/help");

    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut timeline_review),
        ControllerEffect::None
    );
    assert!(!timeline_review.is_timeline_detached());
    assert_eq!(timeline_review.input_text(), "");
    assert!(matches!(
        timeline_review.timeline().last(),
        Some(TimelineItem::LocalCommand { title, .. }) if title == "Command help"
    ));

    let mut invalid_input = state();
    invalid_input.insert_input_str("/unknown");

    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut invalid_input),
        ControllerEffect::None
    );
    assert_eq!(invalid_input.input_text(), "/unknown");
    assert!(matches!(
        invalid_input.timeline().last(),
        Some(TimelineItem::Muted { title, .. }) if title == "Unknown command"
    ));

    let mut provider_input = state();
    provider_input.insert_input_str("/tmp/file");

    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut provider_input),
        ControllerEffect::Submit(text_submission("/tmp/file"))
    );
    assert_eq!(provider_input.input_text(), "");
}

#[test]
fn keyboard_stop_reveals_the_same_feedback_as_slash_stop() {
    let mut state = state();
    state.set_run_state(AgentRunState::RunningModel);

    let effect = handle_key_action(KeyAction::Interrupt, &mut state);
    assert_eq!(effect, ControllerEffect::Interrupt);
    project_local_effect(&effect, &mut state);

    assert!(matches!(
        state.timeline().last(),
        Some(TimelineItem::Muted { title, .. }) if title == "⊘ Stopping…"
    ));

    assert_eq!(
        handle_key_action(KeyAction::Interrupt, &mut state),
        ControllerEffect::None
    );
    assert!(matches!(
        state.timeline().last(),
        Some(TimelineItem::Muted { title, detail })
            if title == "⊘ Stopping…" && detail == "waiting for current step"
    ));
}

#[test]
fn stop_and_save_respect_the_current_run_state() {
    let mut idle_stop = state();
    idle_stop.insert_input_str("/stop");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut idle_stop),
        ControllerEffect::None
    );
    assert!(matches!(
        idle_stop.timeline().last(),
        Some(TimelineItem::LocalCommand { title, .. }) if title == "Nothing to stop"
    ));
    assert_timeline_feedback(&idle_stop, &["Nothing to stop", "No model or tool run"]);

    let mut running_stop = state();
    running_stop.set_run_state(AgentRunState::RunningModel);
    running_stop.insert_input_str("/stop");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut running_stop),
        ControllerEffect::Interrupt
    );
    assert_timeline_feedback(&running_stop, &["⊘ Stopping…"]);

    let mut cancelled_stop = state();
    cancelled_stop.set_run_state(AgentRunState::RunningModel);
    cancelled_stop.insert_input_str("/stop");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut cancelled_stop),
        ControllerEffect::Interrupt
    );
    TuiProjector::default().apply(run_cancelled_event(), &mut cancelled_stop);
    assert!(matches!(
        cancelled_stop.timeline().last(),
        Some(TimelineItem::Muted { title, .. }) if title == "⊘ Stopped"
    ));
    assert!(
        cancelled_stop
            .timeline()
            .iter()
            .all(|item| !matches!(item, TimelineItem::Diagnostic { .. }))
    );
    assert_timeline_feedback(&cancelled_stop, &["⊘ Stopped"]);

    let mut unexpected_cancel = state();
    TuiProjector::default().apply(run_cancelled_event(), &mut unexpected_cancel);
    assert!(matches!(
        unexpected_cancel.timeline().last(),
        Some(TimelineItem::Diagnostic { title, body })
            if title == "cancelled" && body == "runtime step cancelled"
    ));

    running_stop.insert_input_str("/stop");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut running_stop),
        ControllerEffect::None
    );
    assert!(matches!(
        running_stop.timeline().last(),
        Some(TimelineItem::Muted { title, detail })
            if title == "⊘ Stopping…" && detail == "waiting for current step"
    ));
    assert_eq!(running_stop.timeline().len(), 1);
    assert_timeline_feedback(&running_stop, &["⊘ Stopping…", "waiting for current step"]);
    TuiProjector::default().apply(run_cancelled_event(), &mut running_stop);
    assert_eq!(running_stop.timeline().len(), 1);
    assert!(matches!(
        running_stop.timeline().last(),
        Some(TimelineItem::Muted { title, .. }) if title == "⊘ Stopped"
    ));

    let mut interrupting = state();
    interrupting.set_run_state(AgentRunState::Interrupting);
    interrupting.insert_input_str("/stop");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut interrupting),
        ControllerEffect::None
    );

    let mut running_save = state();
    running_save.set_run_state(AgentRunState::RunningTool);
    running_save.insert_input_str("/save");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut running_save),
        ControllerEffect::None
    );
    assert!(matches!(
        running_save.timeline().last(),
        Some(TimelineItem::LocalCommand { title, .. }) if title == "Save unavailable"
    ));
    assert_timeline_feedback(
        &running_save,
        &["Save unavailable", "Stop the active run", "before saving"],
    );
}

#[test]
fn expand_and_orchestrate_slash_commands_complete_and_submit_workflow_prompts() {
    let sources = CompletionSources::from_skill_names("/repo".into(), &[]);
    let prompt_expand = sources
        .menu_for_input("/prompt-exp", 11, None)
        .expect("prompt-expand alias completion");
    assert_eq!(prompt_expand.items()[0].value(), "/expand");
    assert_eq!(
        prompt_expand.replacement_text(),
        Some("/expand ".to_owned())
    );

    let orch = sources
        .menu_for_input("/orch", 5, None)
        .expect("orchestrate completion");
    assert_eq!(orch.items()[0].value(), "/orchestrate");
    assert_eq!(orch.replacement_text(), Some("/orchestrate ".to_owned()));

    let swarm = sources
        .menu_for_input("/sw", 3, None)
        .expect("swarm alias completion");
    assert_eq!(swarm.items()[0].value(), "/orchestrate");
    assert_eq!(swarm.replacement_text(), Some("/orchestrate ".to_owned()));

    for input in [
        "/expand build cache metrics",
        "/prompt-expand build cache metrics",
    ] {
        let mut s = state();
        s.insert_input_str(input);
        match handle_key_action(KeyAction::Submit, &mut s) {
            ControllerEffect::Submit(submission) => {
                assert_eq!(submission.history_text, input);
                assert!(submission.text.contains("build cache metrics"));
                assert!(submission.text.contains("L1 Direct"));
                assert!(submission.text.contains("prompt-level read-only"));
            }
            other => panic!("expected workflow Submit for {input}, got {other:?}"),
        }
    }

    for input in ["/orchestrate ship slice 1", "/swarm ship slice 1"] {
        let mut s = state();
        s.insert_input_str(input);
        match handle_key_action(KeyAction::Submit, &mut s) {
            ControllerEffect::Submit(submission) => {
                assert_eq!(submission.history_text, input);
                assert!(
                    submission
                        .text
                        .contains("lifting default single-agent restraint")
                );
                assert!(submission.text.contains("ship slice 1"));
                assert!(submission.text.contains(".merry/worktrees/<name>"));
            }
            other => panic!("expected workflow Submit for {input}, got {other:?}"),
        }
    }

    // Palette execution dispatches the same workflow submission cleanly.
    let mut palette_state = state();
    match run_palette_command(PaletteCommand::Orchestrate, &mut palette_state) {
        ControllerEffect::Submit(submission) => {
            assert_eq!(submission.history_text, "/orchestrate");
            assert!(
                submission
                    .text
                    .contains("lifting default single-agent restraint")
            );
        }
        other => panic!("expected workflow Submit from palette, got {other:?}"),
    }
}

mod commands;
