use crate::{
    config::TuiKeymapToml,
    permission_prompt::{
        PermissionCapabilityBadge, PermissionFallbackNotice, PermissionOptionAction,
        PermissionQueueSummary, PermissionReviewView, build_permission_options_with_workspace,
    },
    program_status::{ProgramStatusKind, ProgramStatusReport},
    tui::{
        controller::{
            ControllerEffect, derive_tui_program_status, handle_key_event, handle_mouse_input,
            handle_mouse_scroll_up, handle_paste_event,
        },
        keymap::Keymap,
        overlay::Overlay,
        permission_dock::PermissionDockMode,
        render::{cockpit_rects, prepare_viewport, render_to_buffer},
        state::{CommandView, TimelineItem, ToolOutputPreview, TuiState},
        terminal::{TerminalEvent, TerminalSession},
        tests::{find_text_position, rendered_buffer_text},
        text_interaction::MouseInput,
        theme::TuiTheme,
        virtual_terminal::{VirtualOutputSink, VirtualTerminalConfig},
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::permissions::{PermissionReviewRisk, PermissionUserAuthorization};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Size},
};

fn base_state() -> TuiState {
    TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn draw(state: &mut TuiState, size: Size) -> Buffer {
    prepare_viewport(state, size);
    render_to_buffer(state, size.width, size.height)
}

fn click(state: &mut TuiState, size: Size, pos: Position) -> ControllerEffect {
    let down = handle_mouse_input(MouseInput::Down(pos), size, state);
    if down != ControllerEffect::None {
        return down;
    }
    handle_mouse_input(MouseInput::Up(pos), size, state)
}

fn point(buffer: &Buffer, needle: &str) -> Position {
    let (x, y) = find_text_position(buffer, needle)
        .unwrap_or_else(|| panic!("expected `{needle}` in:\n{}", rendered_buffer_text(buffer)));
    Position::new(x, y)
}

fn sample_view(
    id: &str,
    command: &str,
    high_risk: bool,
    session_scope: bool,
    workspace_scope: bool,
    previews: Vec<(&str, bool)>,
) -> PermissionReviewView {
    let caps = vec![PermissionCapabilityBadge::Network];
    let queue_previews: Vec<PermissionQueueSummary> = previews
        .into_iter()
        .map(|(label, is_high_risk)| PermissionQueueSummary {
            label: label.to_owned(),
            is_high_risk,
        })
        .collect();
    let queue_total = queue_previews.len().max(1);
    PermissionReviewView {
        approval_id: id.to_owned(),
        title: if high_risk {
            "Destructive action".to_owned()
        } else {
            "Network access".to_owned()
        },
        sandbox_badge: Some("Sandbox: workspace (rw)".to_owned()),
        actor_label: None,
        command: command.to_owned(),
        is_file_action: false,
        is_session_handoff: false,
        cwd: ".".to_owned(),
        capabilities: caps.clone(),
        triggers: Vec::new(),
        protected_target: false,
        allows_session_scope: session_scope,
        allows_workspace_persistence: workspace_scope,
        is_high_risk: high_risk,
        agent_reason: Some("Verify repository state.".to_owned()),
        fallback: high_risk.then(|| PermissionFallbackNotice::ModelDenied {
            risk: PermissionReviewRisk::High,
            user_authorization: PermissionUserAuthorization::Unknown,
            rationale: "Recursive delete outside root requires explicit confirmation.".to_owned(),
        }),
        options: build_permission_options_with_workspace(
            &caps,
            session_scope,
            workspace_scope,
            high_risk,
        ),
        ai_reviewer_active: true,
        queue_total,
        queue_previews,
        plain_body: None,
    }
}

#[test]
fn anti_double_submit_exact_id_lock_invalidation_full_reset_and_same_id_silent_refresh() {
    let mut state = base_state();
    let v1 = sample_view(
        "req-1",
        "curl https://docs.rs",
        false,
        true,
        false,
        vec![("curl", false)],
    );
    state.open_permission_review_view(v1);

    // Select AllowSession, focus Note via 'n', type note, exit Note, switch to FullScreen.
    handle_key_event(key(KeyCode::Char('2')), &mut state);
    handle_key_event(key(KeyCode::Char('n')), &mut state);
    for ch in "allow docs".chars() {
        handle_key_event(key(KeyCode::Char(ch)), &mut state);
    }
    handle_key_event(key(KeyCode::Tab), &mut state);
    handle_key_event(key(KeyCode::Char('f')), &mut state);
    assert_eq!(
        state.permission_dock().map(|d| d.mode()),
        Some(PermissionDockMode::FullScreen)
    );

    // Same-ID background enqueue refreshes queue_previews silently without disturbing note/selection/mode.
    let v1_refreshed = sample_view(
        "req-1",
        "curl https://docs.rs",
        false,
        true,
        false,
        vec![("curl", false), ("rm", true)],
    );
    state.open_permission_review_view(v1_refreshed);
    let dock = state.permission_dock().expect("dock open");
    assert_eq!(dock.mode(), PermissionDockMode::FullScreen);
    assert_eq!(dock.selected_option(), 1);
    assert_eq!(dock.note_text(), "allow docs");
    assert_eq!(dock.view().queue_total, 2);

    // First Enter starts in-flight submission; immediate second Enter is locked out (no double-submit).
    assert_eq!(
        handle_key_event(key(KeyCode::Enter), &mut state),
        ControllerEffect::ResolvePermission {
            approval_id: "req-1".to_owned(),
            action: PermissionOptionAction::AllowSession,
            note: Some("allow docs".to_owned()),
        }
    );
    assert!(state.permission_dock().is_some_and(|d| d.is_submitting()));
    assert_eq!(
        handle_key_event(key(KeyCode::Enter), &mut state),
        ControllerEffect::None
    );

    // Switching to new approval_id ("req-2", AI HOLD high-risk) auto-invalidates exact-ID lock AND
    // performs full per-item reset: Deny default, empty note, note unfocused, scroll 0, FullScreen -> Docked.
    let v2 = sample_view(
        "req-2",
        "rm -rf ../tmp-cache",
        true,
        false,
        false,
        vec![("rm", true)],
    );
    state.open_permission_review_view(v2);
    let dock2 = state.permission_dock().expect("dock switched in place");
    assert!(!dock2.is_submitting());
    assert_eq!(dock2.mode(), PermissionDockMode::Docked);
    assert_eq!(dock2.selected_action(), PermissionOptionAction::Deny);
    assert_eq!(dock2.note_text(), "");
    assert!(!dock2.is_note_focused());
    assert_eq!(dock2.command_scroll(), 0);
    assert_eq!(
        handle_key_event(key(KeyCode::Enter), &mut state),
        ControllerEffect::ResolvePermission {
            approval_id: "req-2".to_owned(),
            action: PermissionOptionAction::Deny,
            note: None,
        }
    );
    // Alt+X is blocked while Docked.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
            &mut state
        ),
        ControllerEffect::None
    );
}

#[test]
fn minimized_peek_focus_allowlist_draft_isolation_and_osc7501_continuity() {
    let keymap = Keymap::from_config(&TuiKeymapToml {
        open_command_details: Some("ctrl+d".to_owned()),
        ..Default::default()
    })
    .expect("custom keymap");
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        keymap,
        TuiTheme::default(),
    );
    state.insert_input_str("keep my hidden draft");
    state.push_timeline_item(TimelineItem::User {
        text: "first user turn".to_owned(),
    });
    state.push_timeline_item(TimelineItem::Command {
        view: CommandView::Finished {
            detail: "cargo check".to_owned(),
            exit_code: Some(0),
            failure: None,
            preview: ToolOutputPreview::new(std::iter::empty(), false),
            command: "cargo check".to_owned(),
            cwd: ".".to_owned(),
            source: crate::tui::user_shell::CommandOutputSource::RuntimeToolCall(
                merry::events::ToolCallId::new("cmd-1").expect("call id"),
            ),
            elapsed: None,
            expanded: false,
            user_shell_state: None,
        },
    });
    state.push_timeline_item(TimelineItem::Assistant {
        text: (0..30)
            .map(|i| format!("timeline line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    });
    let v1 = sample_view(
        "req-peek",
        "git push origin main",
        true,
        false,
        false,
        vec![("git", true)],
    );
    state.open_permission_review_view(v1);
    let expected_osc = ProgramStatusReport::blocked(
        ProgramStatusKind::Permission,
        "Approval needed: git push origin main",
    );
    assert_eq!(derive_tui_program_status(&state), expected_osc);

    // Esc minimizes to MinimizedPeek without denying; 1-row banner replaces Composer & keeps 🎀 badge.
    assert_eq!(
        handle_key_event(key(KeyCode::Esc), &mut state),
        ControllerEffect::None
    );
    assert_eq!(
        state.permission_dock().map(|d| d.mode()),
        Some(PermissionDockMode::MinimizedPeek)
    );
    assert_eq!(derive_tui_program_status(&state), expected_osc);

    let size = Size::new(90, 26);
    let peek_buf = draw(&mut state, size);
    let peek_text = rendered_buffer_text(&peek_buf);
    assert!(
        peek_text.contains("🎀") && peek_text.contains("▲ Permission pending"),
        "{peek_text}"
    );
    assert_eq!(
        cockpit_rects(size, &state)
            .permission_dock
            .map(|r| r.height),
        Some(1)
    );
    assert_eq!(cockpit_rects(size, &state).input.height, 0);

    // Typing, Backspace, Delete, Paste, Esc (twice), and ReviewPreviousUserInput (Alt+U) NEVER mutate hidden draft.
    for ev in [
        key(KeyCode::Char('x')),
        key(KeyCode::Backspace),
        key(KeyCode::Delete),
        key(KeyCode::Esc),
        key(KeyCode::Esc),
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::ALT),
    ] {
        assert_eq!(handle_key_event(ev, &mut state), ControllerEffect::None);
    }
    // Up scrolls Timeline (detaching it), Down scrolls back, without touching hidden Composer history/draft.
    assert_eq!(
        handle_key_event(key(KeyCode::Up), &mut state),
        ControllerEffect::None
    );
    assert!(
        state.is_timeline_detached(),
        "Up in MinimizedPeek must scroll Timeline"
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Down), &mut state),
        ControllerEffect::None
    );
    assert_eq!(
        handle_paste_event("pasted text", &mut state),
        ControllerEffect::None
    );
    assert_eq!(state.input_text(), "keep my hidden draft");

    // Dragging over Timeline while commenting mode is enabled copies read-only and never overwrites hidden draft.
    state.toggle_comment_mode();
    let tl_pos = point(&peek_buf, "timeline line 20");
    let _ = handle_mouse_input(MouseInput::Down(tl_pos), size, &mut state);
    let _ = handle_mouse_input(
        MouseInput::Drag(Position::new(tl_pos.x + 8, tl_pos.y)),
        size,
        &mut state,
    );
    let drag_effect = handle_mouse_input(
        MouseInput::Up(Position::new(tl_pos.x + 8, tl_pos.y)),
        size,
        &mut state,
    );
    assert!(matches!(drag_effect, ControllerEffect::CopyText(_)));
    assert_eq!(state.input_text(), "keep my hidden draft");
    state.toggle_comment_mode();

    // Ctrl+C (CancelInputOrQuit) arms quit then confirms Quit WITHOUT erasing hidden Composer draft.
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::None);
    assert_eq!(state.input_text(), "keep my hidden draft");
    assert_eq!(handle_key_event(ctrl_c, &mut state), ControllerEffect::Quit);
    assert_eq!(state.input_text(), "keep my hidden draft");

    // OpenCommandPanel (Alt+X and macOS `≈`), custom OpenCommandDetails (`Ctrl+D`), and TogglePlan work cleanly
    // while keeping `permission_dock` and OSC 7501 `Permission` status intact.
    handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    assert!(matches!(state.overlay(), Some(Overlay::CommandPalette(_))));
    assert_eq!(derive_tui_program_status(&state), expected_osc);
    handle_key_event(key(KeyCode::Esc), &mut state);
    assert!(state.overlay().is_none());
    assert_eq!(
        state.permission_dock().map(|d| d.mode()),
        Some(PermissionDockMode::MinimizedPeek)
    );

    handle_key_event(key(KeyCode::Char('≈')), &mut state);
    assert!(matches!(state.overlay(), Some(Overlay::CommandPalette(_))));
    state.close_overlay();

    let _ = handle_key_event(
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        &mut state,
    );
    assert!(matches!(state.overlay(), Some(Overlay::CommandDetails(_))));
    assert_eq!(derive_tui_program_status(&state), expected_osc);
    handle_key_event(
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        &mut state,
    );
    assert!(state.overlay().is_none());

    assert!(matches!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT),
            &mut state
        ),
        ControllerEffect::Plan(_)
    ));

    // Symmetric Priority 1 macOS Option glyph toggle (`†` opens & closes CommandDetails).
    let mut default_state = base_state();
    default_state.push_timeline_item(TimelineItem::Command {
        view: CommandView::Finished {
            detail: "cargo test".to_owned(),
            exit_code: Some(0),
            failure: None,
            preview: ToolOutputPreview::new(std::iter::empty(), false),
            command: "cargo test".to_owned(),
            cwd: ".".to_owned(),
            source: crate::tui::user_shell::CommandOutputSource::RuntimeToolCall(
                merry::events::ToolCallId::new("cmd-mac").expect("id"),
            ),
            elapsed: None,
            expanded: false,
            user_shell_state: None,
        },
    });
    default_state.open_permission_review("req-mac".to_owned(), "details".to_owned());
    handle_key_event(key(KeyCode::Esc), &mut default_state);
    let _ = handle_key_event(key(KeyCode::Char('†')), &mut default_state);
    assert!(matches!(
        default_state.overlay(),
        Some(Overlay::CommandDetails(_))
    ));
    let _ = handle_key_event(key(KeyCode::Char('†')), &mut default_state);
    assert!(default_state.overlay().is_none());
    assert_eq!(
        default_state.permission_dock().map(|d| d.mode()),
        Some(PermissionDockMode::MinimizedPeek)
    );

    // In Docked mode with an active Timeline text selection, first Esc clears selection (stays Docked),
    // second Esc minimizes to MinimizedPeek.
    let reopen_buf = draw(&mut state, size);
    let _ = click(&mut state, size, point(&reopen_buf, "Permission pending"));
    assert_eq!(
        state.permission_dock().map(|d| d.mode()),
        Some(PermissionDockMode::Docked)
    );
    let dock_buf = draw(&mut state, size);
    let sel_pos = point(&dock_buf, "timeline line");
    let _ = handle_mouse_input(MouseInput::Down(sel_pos), size, &mut state);
    assert!(state.text_selection().is_some());
    assert_eq!(
        handle_key_event(key(KeyCode::Esc), &mut state),
        ControllerEffect::None
    );
    assert!(state.text_selection().is_none());
    assert_eq!(
        state.permission_dock().map(|d| d.mode()),
        Some(PermissionDockMode::Docked)
    );
    assert_eq!(
        handle_key_event(key(KeyCode::Esc), &mut state),
        ControllerEffect::None
    );
    assert_eq!(
        state.permission_dock().map(|d| d.mode()),
        Some(PermissionDockMode::MinimizedPeek)
    );

    // New item enqueued while in MinimizedPeek updates badge (1/2) silently without force-popping Dock.
    let v1_two = sample_view(
        "req-peek",
        "git push origin main",
        true,
        false,
        false,
        vec![("git", true), ("curl", false)],
    );
    state.open_permission_review_view(v1_two);
    assert_eq!(
        state.permission_dock().map(|d| d.mode()),
        Some(PermissionDockMode::MinimizedPeek)
    );
    let peek2 = rendered_buffer_text(&draw(&mut state, size));
    assert!(peek2.contains("(1/2)"), "{peek2}");

    // Clicking the 1-row banner restores Docked cleanly.
    let peek_buf2 = draw(&mut state, size);
    assert_eq!(
        click(&mut state, size, point(&peek_buf2, "Permission pending")),
        ControllerEffect::None
    );
    assert_eq!(
        state.permission_dock().map(|d| d.mode()),
        Some(PermissionDockMode::Docked)
    );
    assert_eq!(state.input_text(), "keep my hidden draft");
}

#[test]
fn dynamic_options_click_safety_brand_badge_and_dock_hides_secondary_panes() {
    let mut state = base_state();
    // Seed queue preview to verify Docked hides queue/completion/plan_banner in cockpit_layout.
    state.update_queue_preview(merry::events::QueuedInputsView {
        items: vec![merry::events::QueuedInputView {
            id: 1,
            position: 1,
            text: "queued".to_owned(),
        }],
        paused: false,
    });

    for (session_scope, workspace_scope, expected_len) in
        [(false, false, 2), (true, false, 3), (true, true, 4)]
    {
        let view = sample_view(
            &format!("dyn-{expected_len}"),
            "rm -rf ../out",
            true,
            session_scope,
            workspace_scope,
            vec![("rm", true), ("curl", false), ("git", false)],
        );
        assert_eq!(view.options.len(), expected_len);
        assert_eq!(
            view.options.last().map(|o| o.action),
            Some(PermissionOptionAction::Deny)
        );
        state.open_permission_review_view(view);
        assert_eq!(
            state.permission_dock().map(|d| d.selected_action()),
            Some(PermissionOptionAction::Deny)
        );

        let size = Size::new(96, 30);
        let rects = cockpit_rects(size, &state);
        assert!(rects.queue.is_none());
        assert_eq!(rects.completion.height, 0);
        assert!(rects.plan_banner.is_none());

        let buf = draw(&mut state, size);
        let text = rendered_buffer_text(&buf);
        assert!(text.contains("🎀"), "{text}");
        assert!(text.contains("[● 1 rm]"), "{text}");
        assert!(text.contains(&format!("▌ {expected_len}. Deny")), "{text}");

        // Single-click option 1 selects only (NEVER submits); Confirm button submits.
        assert_eq!(
            click(&mut state, size, point(&buf, "1. Allow once")),
            ControllerEffect::None
        );
        assert_eq!(
            state.permission_dock().map(|d| d.selected_action()),
            Some(PermissionOptionAction::AllowOnce)
        );
        let updated = draw(&mut state, size);
        assert_eq!(
            click(&mut state, size, point(&updated, "Confirm: Allow once")),
            ControllerEffect::ResolvePermission {
                approval_id: format!("dyn-{expected_len}"),
                action: PermissionOptionAction::AllowOnce,
                note: None,
            }
        );
        state.dismiss_permission_review();
    }
}

#[tokio::test]
async fn virtual_terminal_sgr_timeline_scroll_portrait_48x38_and_cramped_48x19_budget() {
    let mut state = base_state();
    state.push_timeline_item(TimelineItem::Assistant {
        text: (0..40)
            .map(|i| format!("live-timeline-row-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
    });
    let long_cmd = (1..=14)
        .map(|i| format!("cmd_step_{i:02} --arg"))
        .collect::<Vec<_>>()
        .join("\n");
    state.open_permission_review_view(sample_view(
        "vt-dock",
        &long_cmd,
        true,
        true,
        true,
        vec![("rm", true), ("curl", false)],
    ));

    // 1. SGR wheel over live Timeline above Dock scrolls Timeline; SGR wheel over Dock scrolls Command.
    let desktop = Size::new(96, 32);
    let _ = draw(&mut state, desktop);
    let rects = cockpit_rects(desktop, &state);
    let dock_rect = rects.permission_dock.expect("dock rect");
    let (mut vt, handle) = TerminalSession::enter_virtual(
        VirtualTerminalConfig::new(desktop.width, desktop.height),
        VirtualOutputSink::from_callback(|_| {}),
    )
    .expect("enter vt");
    let sgr = format!(
        "\x1b[<64;{};{}M\x1b[<65;{};{}M",
        rects.timeline.x + 5,
        rects.timeline.y + 3,
        dock_rect.x + 5,
        dock_rect.y + 3,
    );
    handle.send_input(sgr.into_bytes()).expect("send sgr");
    for _ in 0..2 {
        match vt.next_event().await.expect("ev").expect("some") {
            TerminalEvent::MouseScrollUp(pos) => {
                handle_mouse_scroll_up(pos, desktop, &mut state);
            }
            TerminalEvent::MouseScrollDown(pos) => {
                crate::tui::controller::handle_mouse_scroll_down(pos, desktop, &mut state);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(
        state.is_timeline_detached(),
        "wheel over live Timeline above Dock must scroll Timeline"
    );
    assert!(
        state
            .permission_dock()
            .is_some_and(|d| d.command_scroll() > 0),
        "wheel over Dock must scroll command box"
    );

    // 2. Portrait 48x38 (`Compact` + `Tall`): stacked Note + full-width Confirm, FIFO pills visible.
    let portrait = Size::new(48, 38);
    let p_buf = draw(&mut state, portrait);
    let p_text = rendered_buffer_text(&p_buf);
    assert!(p_text.contains("[● 1 rm]"), "{p_text}");
    assert!(p_text.contains("Note (Tab/n):"), "{p_text}");
    assert!(p_text.contains("Confirm: Deny"), "{p_text}");

    // 3. Soft-keyboard Cramped 48x19: Dock <= 10 rows, live Timeline >= 7 rows, divider == 0,
    //    merged Note + Confirm row, complete VT Note + click [ Confirm ] flow.
    let cramped = Size::new(48, 19);
    let c_buf = draw(&mut state, cramped);
    let c_rects = cockpit_rects(cramped, &state);
    let c_dock = c_rects.permission_dock.expect("cramped dock rect");
    assert!(
        c_dock.height <= 10,
        "Cramped Dock height must be <= 10, got {}",
        c_dock.height
    );
    assert!(
        c_rects.timeline.height >= 7,
        "Cramped live Timeline must stay >= 7 rows, got {}",
        c_rects.timeline.height
    );
    // Verify divider = 0 and [▲][▼] rendered cleanly on Cramped meta row without overwriting bottom border.
    let opt4 = point(&c_buf, "4. Deny");
    let confirm_pos = point(&c_buf, "Confirm");
    assert_eq!(
        confirm_pos.y,
        opt4.y + 1,
        "Cramped mode must omit divider (divider = 0)"
    );
    let c_text = rendered_buffer_text(&c_buf);
    assert!(c_text.contains("[▲][▼]"), "{c_text}");
    assert!(
        confirm_pos.y < c_dock.bottom() - 1,
        "Confirm must stay inside bottom border"
    );

    // Ultra-short viewport (48x12 Cramped) keeps bottom border intact and never overflows area.
    let tiny = Size::new(48, 12);
    let tiny_buf = draw(&mut state, tiny);
    let tiny_dock = cockpit_rects(tiny, &state)
        .permission_dock
        .expect("tiny dock");
    assert_eq!(
        tiny_buf[(tiny_dock.x, tiny_dock.bottom() - 1)].symbol(),
        "┗",
        "ultra-short Cramped viewport must preserve bottom border intact"
    );
    let _ = draw(&mut state, cramped);

    // Complete Note + Confirm flow in 48x19 via VirtualTerminalTransport + vt_input.
    let (mut vt_cramped, handle_cramped) = TerminalSession::enter_virtual(
        VirtualTerminalConfig::new(cramped.width, cramped.height),
        VirtualOutputSink::from_callback(|_| {}),
    )
    .expect("enter cramped vt");
    let vt_bytes = format!(
        "nok\x1b[<0;{};{}M\x1b[<0;{};{}m",
        confirm_pos.x + 1,
        confirm_pos.y + 1,
        confirm_pos.x + 1,
        confirm_pos.y + 1,
    );
    handle_cramped
        .send_input(vt_bytes.into_bytes())
        .expect("send cramped flow");
    let mut resolved = None;
    for _ in 0..5 {
        match vt_cramped.next_event().await.expect("ev").expect("some") {
            TerminalEvent::Key(k) => {
                let _ = handle_key_event(k, &mut state);
            }
            TerminalEvent::Mouse(m) => {
                let eff = handle_mouse_input(m, cramped, &mut state);
                if eff != ControllerEffect::None {
                    resolved = Some(eff);
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(
        resolved,
        Some(ControllerEffect::ResolvePermission {
            approval_id: "vt-dock".to_owned(),
            action: PermissionOptionAction::Deny,
            note: Some("ok".to_owned()),
        })
    );
}

#[test]
fn approval_dock_uses_border_focus_for_normal_and_risk_for_high_risk_across_themes() {
    use crate::tui::theme::{SemanticColor, ThemePreset};
    use merry::permissions::ActionReviewTrigger;

    let size = Size::new(96, 28);
    let fg_at = |buf: &Buffer, p: Position| Some(buf[(p.x, p.y)].fg);
    for theme in [
        TuiTheme::from_preset(ThemePreset::Sakura),
        TuiTheme::from_preset(ThemePreset::Sakura).with_transparent_background(true),
        TuiTheme::from_preset(ThemePreset::PaperLight),
        TuiTheme::from_preset(ThemePreset::Terminal),
    ] {
        let mut state = TuiState::new(
            "/repo".into(),
            "gpt-test".to_owned(),
            Keymap::default(),
            theme.clone(),
        );

        let mut normal = sample_view(
            "req-normal",
            "curl https://docs.rs",
            false,
            true,
            false,
            vec![("curl", false)],
        );
        normal.triggers = vec![ActionReviewTrigger::GitReview {
            subcommand: "commit".to_owned(),
        }];
        state.open_permission_review_view(normal.clone());
        let dock_rect = cockpit_rects(size, &state).permission_dock.expect("dock");
        let buf = draw(&mut state, size);
        let border_fg = Some(buf[(dock_rect.x, dock_rect.y)].fg);
        assert_eq!(border_fg, theme.color(SemanticColor::BorderFocus));
        assert_ne!(border_fg, theme.color(SemanticColor::Warning));
        assert_eq!(
            fg_at(&buf, point(&buf, "Network access")),
            theme.color(SemanticColor::BorderFocus)
        );
        assert_eq!(
            fg_at(&buf, point(&buf, "Network")),
            theme.color(SemanticColor::Status)
        );
        assert_eq!(
            fg_at(&buf, point(&buf, "! Git")),
            theme.color(SemanticColor::Status)
        );

        // AI HOLD (ModelDenied with Medium risk, is_high_risk == false) upgrades border/title to Risk.
        let mut ai_hold = normal;
        ai_hold.approval_id = "req-ai-hold".to_owned();
        ai_hold.fallback = Some(PermissionFallbackNotice::ModelDenied {
            risk: PermissionReviewRisk::Medium,
            user_authorization: PermissionUserAuthorization::Unknown,
            rationale: "Needs user sign-off.".to_owned(),
        });
        state.open_permission_review_view(ai_hold);
        let hold_rect = cockpit_rects(size, &state).permission_dock.expect("dock");
        let hold_buf = draw(&mut state, size);
        assert_eq!(
            Some(hold_buf[(hold_rect.x, hold_rect.y)].fg),
            theme.color(SemanticColor::Risk)
        );
        assert_eq!(
            fg_at(&hold_buf, point(&hold_buf, "Network access")),
            theme.color(SemanticColor::Risk)
        );

        state.open_permission_review_view(sample_view(
            "req-risk",
            "rm -rf ../tmp-cache",
            true,
            false,
            false,
            vec![("rm", true)],
        ));
        let high_rect = cockpit_rects(size, &state).permission_dock.expect("dock");
        let high_buf = draw(&mut state, size);
        assert_eq!(
            Some(high_buf[(high_rect.x, high_rect.y)].fg),
            theme.color(SemanticColor::Risk)
        );
        assert_eq!(
            fg_at(&high_buf, point(&high_buf, "Destructive action")),
            theme.color(SemanticColor::Risk)
        );
    }
}
