use super::{
    ControllerEffect, KeyAction, KeyCode, KeyEvent, KeyModifiers, Overlay, PaletteCommand,
    Terminal, TestBackend, TimelineItem, TuiProjector, handle_key_action, handle_key_event,
    project_local_effect, render, run_palette_command, state, text_submission,
};
use crate::tui::{
    completion::CompletionSources,
    provider_overlay::{ModelPickerTarget, ProviderOverlayAction},
};
use merry::events::{AgentRunState, QueuedInputView, RuntimeEvent};

#[test]
fn wrapped_command_feedback_stays_visible_at_the_bottom_of_a_full_timeline() {
    for (command, run_state, expected) in [
        (
            "/stop",
            AgentRunState::Interrupting,
            "waiting for current step",
        ),
        (
            "/save",
            AgentRunState::RunningTool,
            "before saving the session.",
        ),
    ] {
        let mut state = state();
        for index in 0..12 {
            state.push_timeline_item(TimelineItem::User {
                text: format!(
                    "Earlier user message {index}: {}",
                    "long history content ".repeat(14)
                ),
            });
        }
        state.set_run_state(run_state);
        state.insert_input_str(command);
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut state),
            ControllerEffect::None
        );

        for (width, height) in [(50, 20), (80, 16), (120, 24)] {
            let rendered = render::render_to_text(&state, width, height);
            assert!(
                rendered.contains(expected),
                "{expected:?} should remain visible at {width}x{height}:\n{rendered}"
            );
        }
    }
}

#[test]
fn locally_accepted_input_closes_the_idle_save_window() {
    let mut state = state();
    state.insert_input_str("start work");
    let submit = handle_key_action(KeyAction::Submit, &mut state);
    assert!(matches!(submit, ControllerEffect::Submit(_)));
    project_local_effect(&submit, &mut state);
    assert!(state.is_active_run());

    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::AgentRunStateChanged {
            state: AgentRunState::WaitingForInput,
        },
        &mut state,
    );
    assert!(state.is_active_run());

    state.insert_input_str("/save");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut state),
        ControllerEffect::None
    );
    assert!(matches!(
        state.timeline().last(),
        Some(TimelineItem::LocalCommand { title, .. }) if title == "Save unavailable"
    ));

    projector.apply(
        RuntimeEvent::QueuedInputAccepted {
            inputs: vec![QueuedInputView {
                id: 1,
                text: "start work".to_owned(),
                position: 0,
            }],
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::AgentRunStateChanged {
            state: AgentRunState::RunningModel,
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::AgentRunStateChanged {
            state: AgentRunState::WaitingForInput,
        },
        &mut state,
    );
    assert!(!state.is_active_run());
}

#[test]
fn submitting_while_running_defers_timeline_item_until_runtime_accepts_it() {
    let mut state = state();
    state.set_run_state(AgentRunState::RunningModel);
    state.insert_input_str("queued next");
    let submit = handle_key_action(KeyAction::Submit, &mut state);
    project_local_effect(&submit, &mut state);
    assert!(
        state.timeline().is_empty(),
        "running submit waits in pending queue instead of pushing a stale timeline echo"
    );

    state.insert_input_str("/stop");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut state),
        ControllerEffect::Interrupt
    );
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::AgentRunStateChanged {
            state: AgentRunState::WaitingForInput,
        },
        &mut state,
    );
    assert!(!state.is_active_run());

    projector.apply(
        RuntimeEvent::QueuedInputAccepted {
            inputs: vec![QueuedInputView {
                id: 1,
                text: "queued next".to_owned(),
                position: 0,
            }],
        },
        &mut state,
    );
    assert_eq!(
        state
            .timeline()
            .iter()
            .filter(|item| matches!(
                item,
                TimelineItem::User { text } if text == "queued next"
            ))
            .count(),
        1
    );
}

#[test]
fn unknown_commands_are_correctable_while_nested_paths_and_plain_text_still_submit() {
    let mut unknown = state();
    unknown.insert_input_str("/unknown");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut unknown),
        ControllerEffect::None
    );
    assert_eq!(unknown.input_text(), "/unknown");
    assert!(unknown.input_history_entries().is_empty());

    let mut path = state();
    path.insert_input_str("/tmp/file");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut path),
        ControllerEffect::Submit(text_submission("/tmp/file"))
    );

    let mut plain = state();
    plain.insert_input_str("save");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut plain),
        ControllerEffect::Submit(text_submission("save"))
    );
}

#[test]
fn command_palette_searches_the_same_slash_aliases() {
    for query in ["save", "/save"] {
        let mut state = state();
        state.open_command_palette();
        assert!(state.insert_overlay_paste(query));
        let Overlay::CommandPalette(palette) = state.overlay().expect("command palette") else {
            panic!("expected command palette");
        };
        let entries = palette.visible_entries();
        assert!(entries.iter().any(|item| {
            item.entry.action
                == crate::tui::overlay::PaletteAction::Command(PaletteCommand::SaveSession)
                && item.entry.detail.contains("/save")
        }));
    }
}

#[test]
fn slash_completion_renders_all_commands_at_compact_and_standard_sizes() {
    for (width, height) in [(80, 16), (120, 24)] {
        let mut state = state();
        state.insert_input_str("/");
        let total_items = state
            .completion_menu()
            .expect("slash completion menu")
            .items()
            .len();
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| render::render(frame, &state))
            .expect("render slash completion");
        let buffer = terminal.backend().buffer();
        let text = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for command in [
            "/attach",
            "/code-review",
            "/compact",
            "/exit",
            "/handoff",
            "/help",
        ] {
            assert!(
                text.contains(command),
                "{command} should render at {width}x{height}"
            );
        }
        // Navigating to the end reveals the remaining slash commands in the bounded popup.
        for _ in 0..total_items.saturating_sub(1) {
            state.select_next_completion();
        }
        terminal
            .draw(|frame| render::render(frame, &state))
            .expect("render scrolled slash completion");
        let scrolled = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for command in ["/stop", "/tasks"] {
            assert!(
                scrolled.contains(command),
                "{command} should render after scrolling at {width}x{height}"
            );
        }
    }
}

#[test]
fn new_resume_and_compact_slash_commands_respect_run_state_and_aliases() {
    for input in ["/new", "/clear"] {
        let mut idle = state();
        idle.insert_input_str(input);
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut idle),
            ControllerEffect::NewSession
        );
        assert_eq!(idle.input_text(), "");

        let mut running = state();
        running.set_run_state(AgentRunState::RunningModel);
        running.insert_input_str(input);
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut running),
            ControllerEffect::None
        );
        assert!(matches!(
            running.timeline().last(),
            Some(TimelineItem::LocalCommand { title, .. }) if title == "New session unavailable"
        ));
    }

    let mut resume_idle = state();
    resume_idle.insert_input_str("/resume");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut resume_idle),
        ControllerEffect::ResumeSession
    );

    for (input, expected) in [
        ("/rename Custom UI Redesign", "Custom UI Redesign"),
        ("/rename 只读\n", "只读"),
        ("/rename  nihc\nnih", "nihc\nnih"),
        ("/rename只读", "只读"),
        ("／rename 只读", "只读"),
    ] {
        let mut rename_with_title = state();
        rename_with_title.set_run_state(AgentRunState::RunningModel);
        rename_with_title.insert_input_str(input);
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut rename_with_title),
            ControllerEffect::RenameSession(expected.to_owned()),
            "input {input:?} must rename instead of submitting as a query"
        );
    }

    let mut rename_empty = state().with_session_topic(Some("Existing title".to_owned()));
    rename_empty.insert_input_str("/rename");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut rename_empty),
        ControllerEffect::None
    );
    assert!(matches!(
        rename_empty.timeline().last(),
        Some(TimelineItem::LocalCommand { title, body })
            if title == "Rename session" && body.contains("Existing title")
    ));

    let mut resume_running = state();
    resume_running.set_run_state(AgentRunState::RunningTool);
    resume_running.insert_input_str("/resume");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut resume_running),
        ControllerEffect::None
    );
    assert!(matches!(
        resume_running.timeline().last(),
        Some(TimelineItem::LocalCommand { title, .. }) if title == "Resume unavailable"
    ));

    let mut compact_idle = state();
    compact_idle.insert_input_str("/compact keep auth invariants");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut compact_idle),
        ControllerEffect::CompactContext {
            focus: Some("keep auth invariants".to_owned()),
        }
    );

    let mut compact_running = state();
    compact_running.set_run_state(AgentRunState::RunningModel);
    compact_running.insert_input_str("/compact");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut compact_running),
        ControllerEffect::None
    );
    assert!(matches!(
        compact_running.timeline().last(),
        Some(TimelineItem::LocalCommand { title, .. }) if title == "Compaction unavailable"
    ));
}

#[test]
fn review_workflow_slash_commands_submit_structured_prompts_with_compact_history() {
    for (input, expected_scope, expected_phrase) in [
        ("/code-review", "git diff", "CONFIRMED"),
        ("/review main..HEAD", "main..HEAD", "role: \"review\""),
        ("/security-review", "git diff", "Hard Exclusions"),
        (
            "/sec-review crates/merry-tools/src/ssrf.rs",
            "crates/merry-tools/src/ssrf.rs",
            "security review",
        ),
    ] {
        let mut s = state();
        s.insert_input_str(input);
        let effect = handle_key_action(KeyAction::Submit, &mut s);
        let ControllerEffect::Submit(submission) = effect else {
            panic!("expected workflow submit for {input}, got {effect:?}");
        };
        assert_eq!(submission.history_text, input);
        assert!(
            submission.text.contains(expected_scope),
            "{input} prompt missing scope {expected_scope:?}"
        );
        assert!(
            submission.text.contains(expected_phrase),
            "{input} prompt missing phrase {expected_phrase:?}"
        );
        assert_eq!(s.input_text(), "");
    }
}

#[test]
fn quick_ui_and_quit_slash_commands_route_to_existing_overlays_and_effects() {
    for input in ["/provider", "/providers"] {
        let mut s = state();
        s.insert_input_str(input);
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut s),
            ControllerEffect::Provider(ProviderOverlayAction::OpenProviderManager)
        );
    }

    // /model falls back to ProviderManager when no provider is configured yet,
    // and opens the QuickSwitch model picker when a provider is configured.
    let mut no_provider = state();
    no_provider.insert_input_str("/model");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut no_provider),
        ControllerEffect::Provider(ProviderOverlayAction::OpenProviderManager)
    );
    let mut with_provider = state();
    with_provider.configure_preferences(
        crate::tui::preferences::TuiPreferences::default(),
        crate::tui::preferences::TuiSettingsDefaults {
            provider_aliases: vec!["compat".to_owned()],
            provider: Some("compat".to_owned()),
            ..crate::tui::preferences::TuiSettingsDefaults::default()
        },
    );
    with_provider.insert_input_str("/model");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut with_provider),
        ControllerEffect::Provider(ProviderOverlayAction::OpenModelPicker {
            alias: "compat".to_owned(),
            target: ModelPickerTarget::QuickSwitch,
        })
    );

    for input in ["/settings", "/config"] {
        let mut s = state();
        s.insert_input_str(input);
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut s),
            ControllerEffect::None
        );
        assert!(matches!(s.overlay(), Some(Overlay::Settings(_))));
    }

    for input in ["/shortcuts", "/keys"] {
        let mut s = state();
        s.insert_input_str(input);
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut s),
            ControllerEffect::None
        );
        assert!(matches!(
            s.overlay(),
            Some(Overlay::Settings(settings))
                if settings.category() == crate::tui::settings_overlay::SettingsCategory::Shortcuts
        ));
    }

    for input in ["/exit", "/quit"] {
        let mut s = state();
        s.insert_input_str(input);
        assert_eq!(
            handle_key_action(KeyAction::Submit, &mut s),
            ControllerEffect::Quit
        );
    }
}

#[test]
fn tab_on_argument_slash_command_appends_space_while_enter_executes_immediately() {
    let mut tab_state = state();
    tab_state.insert_input_str("/comp");
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &mut tab_state,
        ),
        ControllerEffect::None
    );
    assert_eq!(tab_state.input_text(), "/compact ");

    let mut enter_state = state();
    enter_state.insert_input_str("/comp");
    let enter_state_effect = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut enter_state,
    );
    assert_eq!(
        enter_state_effect,
        ControllerEffect::CompactContext { focus: None }
    );
}

#[test]
fn slash_fuzzy_acronym_completion_matches_review_commands() {
    let sources = CompletionSources::from_skill_names("/repo".into(), &[]);
    let cr = sources
        .menu_for_input("/cr", 3, None)
        .expect("fuzzy acronym match for /code-review");
    assert_eq!(cr.items()[0].value(), "/code-review");
    assert!(!cr.items()[0].match_positions().is_empty());

    let sr = sources
        .menu_for_input("/sr", 3, None)
        .expect("fuzzy acronym match for /security-review");
    assert_eq!(sr.items()[0].value(), "/security-review");
}

#[test]
fn skills_slash_command_opens_fuzzy_picker_and_inserts_skill_token() {
    let mut empty = state();
    empty.insert_input_str("/skills");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut empty),
        ControllerEffect::None
    );
    assert!(empty.overlay().is_none());
    assert!(matches!(
        empty.timeline().last(),
        Some(TimelineItem::LocalCommand { title, body })
            if title == "Skills" && body.contains("No skills loaded")
    ));

    let skills = vec![
        merry::events::SkillMetadata::new(
            "brainstorming",
            "Explore intent and architecture collaboratively.",
            std::path::PathBuf::from("skills/brainstorming/SKILL.md"),
            std::path::PathBuf::from("/skills"),
        )
        .expect("valid skill"),
        merry::events::SkillMetadata::new(
            "frontend-design",
            "Create distinctive production UI.",
            std::path::PathBuf::from("skills/frontend-design/SKILL.md"),
            std::path::PathBuf::from("/skills"),
        )
        .expect("valid skill"),
    ];
    let mut populated = state();
    populated.set_completion_skills(skills);
    populated.insert_input_str("/skill");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut populated),
        ControllerEffect::None
    );
    assert!(matches!(populated.overlay(), Some(Overlay::Skills(_))));

    let rendered = render::render_to_text(&populated, 100, 24);
    assert!(rendered.contains("Skills"));
    assert!(rendered.contains("$brainstorming"));
    assert!(rendered.contains("$frontend-design"));

    // Filter live by acronym `fd` and insert `$frontend-design ` into composer.
    for ch in ['f', 'd'] {
        assert_eq!(
            handle_key_event(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut populated
            ),
            ControllerEffect::None
        );
    }
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut populated
        ),
        ControllerEffect::None
    );
    assert!(populated.overlay().is_none());
    assert_eq!(populated.input_text(), "$frontend-design ");
    assert!(populated.completion_menu().is_none());
}

#[test]
fn slash_completion_aligns_description_column_across_commands() {
    use unicode_width::UnicodeWidthStr;

    let mut s = state();
    s.insert_input_str("/");
    let rendered = render::render_to_text(&s, 110, 20);
    let col_of = |needle: &str| {
        rendered
            .lines()
            .find_map(|line| {
                line.find(needle)
                    .map(|idx| UnicodeWidthStr::width(&line[..idx]))
            })
            .unwrap_or_else(|| panic!("{needle:?} not found in rendered completion:\n{rendered}"))
    };
    let attach_col = col_of("Attach an image, audio, video, or PDF file");
    let review_col = col_of("Review recent changes");
    let compact_col = col_of("Compact conversation history");
    let quit_col = col_of("Quit Merry");
    let handoff_col = col_of("Distill this session");
    let help_col = col_of("List slash commands");

    assert_eq!(col_of("❯ /attach"), 1);
    assert_eq!(col_of("/attach"), 3);
    assert_eq!(col_of("/code-review"), 3);
    assert_eq!(col_of("/compact"), 3);
    assert_eq!(review_col, attach_col);
    assert_eq!(compact_col, attach_col);
    assert_eq!(quit_col, attach_col);
    assert_eq!(handoff_col, attach_col);
    assert_eq!(help_col, attach_col);
}

#[test]
fn copy_slash_command_copies_latest_assistant_response_and_handles_empty_or_oversized_state() {
    let mut empty = state();
    empty.push_timeline_item(TimelineItem::User {
        text: "Hello".to_owned(),
    });
    empty.insert_input_str("/copy");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut empty),
        ControllerEffect::None
    );
    assert_eq!(empty.input_text(), "");
    assert!(empty.input_history_entries().is_empty());
    assert!(
        render::render_to_text(&empty, 100, 20)
            .contains("Nothing to copy: no assistant response yet")
    );

    let mut populated = state();
    populated.push_timeline_item(TimelineItem::User {
        text: "Explain the change".to_owned(),
    });
    populated.push_timeline_item(TimelineItem::Assistant {
        text: "Let me check the file first.".to_owned(),
    });
    populated.push_timeline_item(TimelineItem::Muted {
        title: "Read".to_owned(),
        detail: "src/lib.rs".to_owned(),
    });
    let final_output = "# Final Summary\n\nAll checks passed.\n\n```rust\nfn ok() {}\n```\n";
    populated.push_timeline_item(TimelineItem::Assistant {
        text: final_output.to_owned(),
    });
    populated.push_timeline_item(TimelineItem::LocalCommand {
        title: "Session status".to_owned(),
        body: "Run: ready".to_owned(),
    });
    let timeline_len_before = populated.timeline().len();
    populated.insert_input_str("/copy");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut populated),
        ControllerEffect::CopyText(final_output.to_owned())
    );
    assert_eq!(populated.input_text(), "");
    assert_eq!(populated.timeline().len(), timeline_len_before);
    assert!(populated.input_history_entries().is_empty());

    // Invoking via Command Palette closes the overlay and copies the same final output.
    populated.open_command_palette();
    assert!(populated.overlay().is_some());
    assert_eq!(
        run_palette_command(PaletteCommand::CopyLastResponse, &mut populated),
        ControllerEffect::CopyText(final_output.to_owned())
    );
    assert!(populated.overlay().is_none());

    // Responses exceeding MAX_CLIPBOARD_BYTES return CopyTextTooLarge.
    let mut oversized = state();
    oversized.push_timeline_item(TimelineItem::Assistant {
        text: "x".repeat(crate::tui::copy_controls::MAX_CLIPBOARD_BYTES + 1),
    });
    oversized.insert_input_str("/copy");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut oversized),
        ControllerEffect::CopyTextTooLarge
    );
}
