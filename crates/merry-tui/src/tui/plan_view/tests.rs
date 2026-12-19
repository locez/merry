use crate::tui::{
    controller::{
        ControllerEffect, handle_key_action, handle_key_event, handle_mouse_input,
        handle_mouse_scroll_down_by, handle_mouse_scroll_up_by,
    },
    keymap::{KeyAction, Keymap},
    layout::ViewportProfile,
    overlay::Overlay,
    plan_controller::PlanEffect,
    projector::TuiProjector,
    render::{render_to_buffer, render_to_buffer_and_cursor, render_to_text},
    state::{TimelineItem, TuiState},
    text_interaction::MouseInput,
    theme::TuiTheme,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{
    PlanDocument, PlanDocumentStatus, PlanDocumentSummary, PlanId, PlanModeState, RuntimeEvent,
    RuntimeEventSource, SessionId, TodoItem, TodoStatus,
};
use ratatui::layout::{Position, Rect, Size};

fn test_state() -> TuiState {
    TuiState::new(
        "/repo".into(),
        "test/model".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

fn source() -> RuntimeEventSource {
    RuntimeEventSource::new(SessionId::new("plan-tui-test").expect("valid id"), 1)
}

fn plan_doc(id: &str, title: &str, file_name: &str, content: &str) -> PlanDocument {
    PlanDocument {
        summary: PlanDocumentSummary {
            id: PlanId::new(id).expect("valid plan id"),
            title: title.to_owned(),
            file_name: file_name.to_owned(),
            workspace_path: None,
            status: PlanDocumentStatus::AwaitingApproval,
            revision: 1,
            created_at_ms: 10,
            updated_at_ms: 20,
        },
        content: content.to_owned(),
    }
}

fn find_text_position(buffer: &ratatui::buffer::Buffer, needle: &str) -> Option<(u16, u16)> {
    let area = buffer.area;
    for y in area.y..area.y + area.height {
        let mut row = String::new();
        let mut cols = Vec::new();
        for x in area.x..area.x + area.width {
            let sym = buffer[(x, y)].symbol();
            let start = row.len();
            row.push_str(sym);
            cols.push((start, x));
        }
        if let Some(byte_idx) = row.find(needle)
            && let Some(&(_, col)) = cols.iter().find(|&&(start, _)| start == byte_idx)
        {
            return Some((col, y));
        }
    }
    None
}

#[test]
fn plan_view_renders_markdown_multi_plan_rail_and_inline_alt_c_comments() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();
    let plan1 = plan_doc(
        "plan-1",
        "Auth Refactor",
        "001-auth-refactor.md",
        "# Auth Refactor\n\nReplace legacy session cookie parsing with signed tokens.",
    );
    let plan2 = plan_doc(
        "plan-2",
        "Database Migration",
        "002-database-migration.md",
        "# Database Migration\n\nAdd index on sessions table before backfilling rows.",
    );

    projector.apply(
        RuntimeEvent::PlanSaved {
            plan: plan1,
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::PlanApprovalRequested {
            plan: plan2,
            source: source(),
        },
        &mut state,
    );

    // Auto-opened on plan-2
    assert!(matches!(state.overlay(), Some(Overlay::PlanView(_))));
    let size = Size::new(110, 28);
    let buf = render_to_buffer(&state, size.width, size.height);
    let text = render_to_text(&state, size.width, size.height);
    assert!(
        text.contains("PLANS"),
        "multi-plan rail should render:\n{text}"
    );
    assert!(text.contains("Auth Refactor"), "{text}");
    assert!(text.contains("Database Migration"), "{text}");
    assert!(text.contains("Add index on sessions table"), "{text}");
    assert!(text.contains("[Approve & Handoff]"), "{text}");
    assert!(text.contains("[Approve in-place]"), "{text}");
    assert!(text.contains("[Revise (r)]"), "{text}");
    assert!(text.contains("[Abandon (q)]"), "{text}");

    // Drag-select text inside the plan body to add an inline comment (Alt+C mode is active by default).
    let (start_x, start_y) = find_text_position(&buf, "Add index").expect("quote start");
    let end_x = start_x + 8; // "Add index"
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(start_x, start_y)),
            size,
            &mut state
        ),
        ControllerEffect::None
    );
    assert_eq!(
        handle_mouse_input(
            MouseInput::Drag(Position::new(end_x, start_y)),
            size,
            &mut state
        ),
        ControllerEffect::None
    );
    assert_eq!(
        handle_mouse_input(
            MouseInput::Up(Position::new(end_x, start_y)),
            size,
            &mut state
        ),
        ControllerEffect::None
    );

    // Pending quote captured in child_state; type note and press Enter to pin it.
    for ch in "use concurrent index".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut state,
        );
    }
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    let after_pin = render_to_text(&state, size.width, size.height);
    assert!(
        after_pin.contains("[Approve & Handoff (1)]")
            && after_pin.contains("[Approve in-place (1)]"),
        "footer should reflect pinned inline comment:\n{after_pin}"
    );

    // Pressing 'a' approves in-place with the formatted inline comments attached!
    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        &mut state,
    );
    match effect {
        ControllerEffect::Plan(PlanEffect::Approve {
            plan_id,
            note,
            handoff,
            ..
        }) => {
            assert_eq!(plan_id.as_str(), "plan-2");
            assert!(!handoff, "'a' hotkey must approve in-place");
            let note = note.expect("inline comment note should be attached");
            assert!(note.contains("Review comments:"), "{note}");
            assert!(note.contains("> Add index"), "{note}");
            assert!(note.contains("use concurrent index"), "{note}");
        }
        other => panic!("expected Approve with note, got {other:?}"),
    }
    assert!(state.overlay().is_none());
}

#[test]
fn shift_tab_and_slash_plan_toggle_plan_mode_and_status_chips() {
    let mut state = test_state();
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &mut state
        ),
        ControllerEffect::Plan(PlanEffect::SetMode {
            enabled: true,
            initial_prompt: None,
        })
    );

    state.insert_input_str("/plan build todo dock");
    assert_eq!(
        handle_key_action(KeyAction::Submit, &mut state),
        ControllerEffect::Plan(PlanEffect::SetMode {
            enabled: true,
            initial_prompt: Some("build todo dock".to_owned()),
        })
    );

    state.plan_mut().set_mode(PlanModeState::Active);
    let rendered = render_to_text(&state, 100, 20);
    assert!(
        rendered.contains("PLAN"),
        "status bar should show PLAN chip:\n{rendered}"
    );
    assert!(
        rendered.contains("Plan Mode — describe what to plan"),
        "composer placeholder should show Plan Mode hint:\n{rendered}"
    );
}

#[test]
fn todo_dock_collapses_expands_and_scrolls_above_timeline() {
    let mut state = test_state();
    state.push_timeline_item(TimelineItem::User {
        text: "USER_PROMPT".to_owned(),
    });
    state.push_timeline_item(TimelineItem::Assistant {
        text: "Working through checklist.".to_owned(),
    });

    let size = Size::new(100, 24);
    let profile = ViewportProfile::for_area(Rect::new(0, 0, size.width, size.height));
    assert!(!render_to_text(&state, size.width, size.height).contains("[Todos"));

    let mut projector = TuiProjector::default();
    let items: Vec<TodoItem> = (1..=7)
        .map(|i| TodoItem {
            id: format!("t{i}"),
            content: format!("Task item {i:02}"),
            status: match i {
                1 | 2 => TodoStatus::Completed,
                3 => TodoStatus::InProgress,
                _ => TodoStatus::Pending,
            },
        })
        .collect();
    projector.apply(
        RuntimeEvent::TodoListUpdated {
            items,
            source: source(),
        },
        &mut state,
    );

    // Desktop auto-expands when incomplete todos arrive.
    assert!(state.todo_dock().is_expanded_for(profile));
    let initial_buf = render_to_buffer(&state, size.width, size.height);
    let initial_text = render_to_text(&state, size.width, size.height);
    assert!(initial_text.contains("1–5/7"), "{initial_text}");
    assert!(initial_text.contains("[Collapse]"), "{initial_text}");
    assert!(initial_text.contains("Task item 01"), "{initial_text}");
    assert!(initial_text.contains("Task item 05"), "{initial_text}");

    // Clicking [Collapse] collapses to the 1-row bar.
    let (col_x, col_y) = find_text_position(&initial_buf, "[Collapse]").expect("collapse chip");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(col_x, col_y)),
            size,
            &mut state
        ),
        ControllerEffect::None
    );
    assert!(!state.todo_dock().is_expanded_for(profile));
    let collapsed_buf = render_to_buffer(&state, size.width, size.height);
    let collapsed_text = render_to_text(&state, size.width, size.height);
    assert!(collapsed_text.contains("[Todos 2/7 ▸]"), "{collapsed_text}");
    assert!(collapsed_text.contains("Task item 03"), "{collapsed_text}");

    // Clicking the collapsed bar expands it again, and wheel scrolling advances rows.
    let (dock_x, dock_y) = find_text_position(&collapsed_buf, "Task item 03").expect("todo dock");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(dock_x, dock_y)),
            size,
            &mut state
        ),
        ControllerEffect::None
    );
    assert!(state.todo_dock().is_expanded_for(profile));
    let expanded_buf = render_to_buffer(&state, size.width, size.height);
    let (row_x, row_y) = find_text_position(&expanded_buf, "Task item 01").expect("todo row");
    handle_mouse_scroll_down_by(Position::new(row_x, row_y), size, 1, &mut state);
    assert_eq!(state.todo_dock().scroll(), 1);
}

#[test]
fn plan_view_wraps_compact_footer_actions_and_hit_tests_on_mobile_narrow_screens() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();
    let plan = plan_doc(
        "plan-mobile",
        "Mobile Responsive Plan Review",
        "001-mobile-responsive-plan-review.md",
        "# Mobile Plan\n\nVerify all actions stay visible on a 40-column phone terminal.",
    );
    projector.apply(
        RuntimeEvent::PlanApprovalRequested {
            plan,
            source: source(),
        },
        &mut state,
    );

    let size = Size::new(40, 24);
    let buf = render_to_buffer(&state, size.width, size.height);
    let text = render_to_text(&state, size.width, size.height);
    for expected in [
        "[⧉]",
        "[×]",
        "[Handoff]",
        "[Approve]",
        "[Revise]",
        "[Abandon]",
        "[Comment ●]",
    ] {
        assert!(
            text.contains(expected),
            "narrow mobile screen (40x24) should show {expected}:\n{text}"
        );
    }

    // Verify hoisted header [⧉] copies the plan and wrapped row-2 [Comment ●] hit-tests cleanly.
    let (copy_x, copy_y) = find_text_position(&buf, "[⧉]").expect("header Copy chip");
    assert_eq!(copy_y, 0, "copy badge should sit in modal top header");
    let (approve_x, approve_y) = find_text_position(&buf, "[Approve]").expect("Approve chip");
    let (comment_x, comment_y) =
        find_text_position(&buf, "[Comment ●]").expect("Comment chip on wrapped row");
    assert!(
        comment_y > approve_y,
        "secondary actions should wrap onto a lower footer row at 40 cols (approve_y={approve_y}, comment_y={comment_y})"
    );
    match handle_mouse_input(
        MouseInput::Down(Position::new(copy_x + 1, copy_y)),
        size,
        &mut state,
    ) {
        ControllerEffect::CopyText(copied) => {
            assert!(copied.contains("# Mobile Plan"), "{copied}");
        }
        other => panic!("expected CopyText from header [⧉] chip, got {other:?}"),
    }
    let _ = handle_mouse_input(
        MouseInput::Down(Position::new(comment_x + 1, comment_y)),
        size,
        &mut state,
    );
    assert!(
        matches!(state.overlay(), Some(Overlay::PlanView(v)) if !v.child_state().is_commenting()),
        "clicking wrapped row-2 [Comment ●] chip should toggle comment mode off"
    );

    // Click [Approve] on row 1 -> approves in-place (handoff: false).
    match handle_mouse_input(
        MouseInput::Down(Position::new(approve_x + 1, approve_y)),
        size,
        &mut state,
    ) {
        ControllerEffect::Plan(PlanEffect::Approve {
            plan_id, handoff, ..
        }) => {
            assert_eq!(plan_id.as_str(), "plan-mobile");
            assert!(!handoff);
        }
        other => panic!("expected Approve from [Approve] chip, got {other:?}"),
    }
}

#[test]
fn plan_view_left_rail_and_right_body_both_scroll_cleanly() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();
    let long_body = (1..=40)
        .map(|line| format!("- Detailed step line {line:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    for index in 1..=16 {
        let doc = plan_doc(
            &format!("plan-{index:02}"),
            &format!("Plan Item {index:02}"),
            &format!("{index:03}-plan-item.md"),
            &format!("# Plan Item {index:02}\n\n{long_body}\n\nTAIL_MARKER_{index:02}"),
        );
        projector.apply(
            if index == 16 {
                RuntimeEvent::PlanApprovalRequested {
                    plan: doc,
                    source: source(),
                }
            } else {
                RuntimeEvent::PlanSaved {
                    plan: doc,
                    source: source(),
                }
            },
            &mut state,
        );
    }

    // Height 16 gives inner height 14 -> main height 12 -> rail shows header + 11 visible rows.
    let size = Size::new(110, 16);
    crate::tui::render::prepare_viewport(&mut state, size);
    let initial_buf = render_to_buffer(&state, size.width, size.height);
    let initial_text = render_to_text(&state, size.width, size.height);
    assert!(
        initial_text.contains("PLANS 6-16/16") && initial_text.contains("Plan Item 16"),
        "latest selected plan should auto-scroll into view:\n{initial_text}"
    );
    assert!(
        initial_text.contains("Detailed step line 01") && !initial_text.contains("TAIL_MARKER_16"),
        "plan body should open at the top:\n{initial_text}"
    );

    // 1. Scroll DOWN over the right-hand plan Markdown body: must move immediately on first tick!
    let (body_x, body_y) = find_text_position(&initial_buf, "Detailed step line 01").expect("body");
    handle_mouse_scroll_down_by(Position::new(body_x, body_y), size, 3, &mut state);
    let after_one_tick = render_to_text(&state, size.width, size.height);
    assert!(
        !after_one_tick.contains("Plan Item 16\n")
            && after_one_tick.contains("Detailed step line 05"),
        "first mouse wheel tick down must scroll immediately:\n{after_one_tick}"
    );
    handle_mouse_scroll_down_by(Position::new(body_x, body_y), size, 50, &mut state);
    let body_scrolled_down = render_to_text(&state, size.width, size.height);
    assert!(
        body_scrolled_down.contains("TAIL_MARKER_16")
            && !body_scrolled_down.contains("Detailed step line 01"),
        "scrolling down over right plan body should reveal tail:\n{body_scrolled_down}"
    );

    // Scroll UP over the right-hand plan body: returns to top.
    handle_mouse_scroll_up_by(Position::new(body_x, body_y), size, 60, &mut state);
    let body_scrolled_up = render_to_text(&state, size.width, size.height);
    assert!(
        body_scrolled_up.contains("Detailed step line 01"),
        "scrolling up over right plan body should return to top:\n{body_scrolled_up}"
    );

    // 2. Scroll UP over the left rail: switches to previous plans and scrolls the rail window up.
    let (rail_x, rail_y) = find_text_position(&initial_buf, "Plan Item 06").expect("rail row");
    for _ in 0..15 {
        handle_mouse_scroll_up_by(Position::new(rail_x, rail_y), size, 3, &mut state);
    }
    let rail_top_buf = render_to_buffer(&state, size.width, size.height);
    let rail_top_text = render_to_text(&state, size.width, size.height);
    assert!(
        rail_top_text.contains("PLANS 1-11/16") && rail_top_text.contains("Plan Item 01"),
        "scrolling up over left rail should step selection to Plan Item 01:\n{rail_top_text}"
    );
    assert!(
        !rail_top_text.contains("Plan Item 15"),
        "bottom rail plans should scroll out when at top of rail:\n{rail_top_text}"
    );

    // Scroll DOWN over the left rail twice -> selects Plan Item 03.
    handle_mouse_scroll_down_by(Position::new(rail_x, rail_y), size, 3, &mut state);
    handle_mouse_scroll_down_by(Position::new(rail_x, rail_y), size, 3, &mut state);
    let after_down = render_to_text(&state, size.width, size.height);
    assert!(
        after_down.contains("Plan · Plan Item 03"),
        "scrolling down twice over left rail should select Plan Item 03:\n{after_down}"
    );

    // Clicking a visible rail item also selects it directly.
    let (item5_x, item5_y) =
        find_text_position(&rail_top_buf, "Plan Item 05").expect("Plan Item 05 in rail");
    handle_mouse_input(
        MouseInput::Down(Position::new(item5_x, item5_y)),
        size,
        &mut state,
    );
    let after_click = render_to_text(&state, size.width, size.height);
    assert!(
        after_click.contains("Plan · Plan Item 05"),
        "clicking rail row should open exact plan:\n{after_click}"
    );
}

fn state_with_pending_plan() -> (TuiState, TuiProjector) {
    let mut state = test_state();
    let mut projector = TuiProjector::default();
    let plan = plan_doc(
        "plan-review",
        "Focus Separation Plan",
        "001-focus-separation.md",
        "# Focus Separation\n\n- Keep actions and feedback composer clearly separated.",
    );
    projector.apply(
        RuntimeEvent::PlanApprovalRequested {
            plan,
            source: source(),
        },
        &mut state,
    );
    (state, projector)
}

#[test]
fn plan_view_opens_in_actions_focus_approves_on_enter_and_ignores_stray_typing() {
    let (mut state, _) = state_with_pending_plan();

    // Opening PlanView starts in Actions focus with ApproveHandoff selected; typing "OK" must NOT
    // leak into the feedback composer or turn Enter into ChangesRequested.
    for ch in "OK".chars() {
        assert_eq!(
            handle_key_event(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut state,
            ),
            ControllerEffect::None
        );
    }
    if let Some(Overlay::PlanView(view)) = state.overlay() {
        assert_eq!(view.focus(), super::PlanViewFocus::Actions);
        assert_eq!(
            view.selected_action(),
            super::PlanReviewAction::ApproveHandoff
        );
        assert!(
            view.child_state()
                .plain_input_text()
                .is_none_or(str::is_empty)
        );
    } else {
        panic!("expected PlanView overlay");
    }

    match handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    ) {
        ControllerEffect::Plan(PlanEffect::Approve {
            plan_id,
            note,
            handoff,
            launch_mode,
        }) => {
            assert_eq!(plan_id.as_str(), "plan-review");
            assert_eq!(note, None);
            assert!(handoff, "default Enter must trigger Approve & Handoff");
            assert_eq!(
                launch_mode,
                crate::tui::handoff_launch::HandoffLaunchMode::Orchestrate
            );
        }
        other => panic!("expected Approve on Enter in Actions focus, got {other:?}"),
    }
    assert!(state.overlay().is_none());

    // Pressing 'm' in Actions focus toggles PlanView handoff mode to Direct!
    let (mut state, _) = state_with_pending_plan();
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    match handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    ) {
        ControllerEffect::Plan(PlanEffect::Approve {
            handoff,
            launch_mode,
            ..
        }) => {
            assert!(handoff);
            assert_eq!(
                launch_mode,
                crate::tui::handoff_launch::HandoffLaunchMode::Direct
            );
        }
        other => panic!("expected Direct handoff Approve after pressing 'm', got {other:?}"),
    }

    // Cycling across ApproveHandoff -> ApproveInPlace -> Revise -> Abandon wraps cleanly.
    let (mut state, _) = state_with_pending_plan();
    handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &mut state);
    handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    if let Some(Overlay::PlanView(view)) = state.overlay() {
        assert_eq!(view.selected_action(), super::PlanReviewAction::Abandon);
    } else {
        panic!("expected PlanView overlay");
    }
    match handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    ) {
        ControllerEffect::Plan(PlanEffect::Abandon(plan_id)) => {
            assert_eq!(plan_id.as_str(), "plan-review");
        }
        other => panic!("expected Abandon on Enter, got {other:?}"),
    }
}

#[test]
fn plan_view_r_enters_feedback_focus_esc_returns_to_actions_and_enter_requests_changes() {
    let (mut state, _) = state_with_pending_plan();

    // Press 'r' in Actions focus -> switches to Feedback focus with Revision feedback header.
    let (_actions_buf, actions_cursor) = render_to_buffer_and_cursor(&state, 100, 24);
    assert_eq!(
        actions_cursor,
        Position::new(0, 0),
        "Actions focus must not place a cursor anywhere (including hidden main composer)"
    );

    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut state,
        ),
        ControllerEffect::None
    );
    let (feedback_buf, feedback_cursor) = render_to_buffer_and_cursor(&state, 100, 24);
    let rendered = render_to_text(&state, 100, 24);
    assert!(
        rendered.contains("Revision feedback"),
        "Feedback focus should show Revision feedback header:\n{rendered}"
    );
    let (_, feedback_prompt_row) =
        find_text_position(&feedback_buf, "❯").expect("plan composer prompt row");
    assert_eq!(
        feedback_cursor.y, feedback_prompt_row,
        "Feedback focus must position terminal cursor inside the Revision feedback composer"
    );
    if let Some(Overlay::PlanView(view)) = state.overlay() {
        assert_eq!(view.focus(), super::PlanViewFocus::Feedback);
    } else {
        panic!("expected PlanView overlay");
    }

    // First Esc returns to Actions focus WITHOUT closing the modal; second Esc closes it.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    match state.overlay() {
        Some(Overlay::PlanView(view)) => assert_eq!(view.focus(), super::PlanViewFocus::Actions),
        other => panic!("first Esc from Feedback must keep PlanView open, got {other:?}"),
    }

    // Clicking [Revise (r)] with empty draft switches to Feedback focus with a clear hint.
    let size = Size::new(100, 24);
    let buf = render_to_buffer(&state, size.width, size.height);
    let (revise_x, revise_y) = find_text_position(&buf, "[Revise (r)]").expect("Revise chip");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(revise_x + 1, revise_y)),
            size,
            &mut state
        ),
        ControllerEffect::None
    );
    match state.overlay() {
        Some(Overlay::PlanView(view)) => {
            assert_eq!(view.focus(), super::PlanViewFocus::Feedback);
            assert!(
                view.hint().is_some(),
                "clicking Revise with empty draft should display a clear hint"
            );
        }
        other => panic!("expected PlanView in Feedback focus, got {other:?}"),
    }
    // Return to Actions focus before testing Tab + Enter on Revise.
    handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);

    // Re-enter Feedback via Tab, Tab (ApproveHandoff -> ApproveInPlace -> Revise) + Enter (no draft yet -> focuses Feedback).
    handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &mut state);
    handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &mut state);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    for ch in "Split migration into two steps".chars() {
        handle_key_event(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut state,
        );
    }
    match handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    ) {
        ControllerEffect::Plan(PlanEffect::RequestChanges { plan_id, feedback }) => {
            assert_eq!(plan_id.as_str(), "plan-review");
            assert_eq!(feedback, "Split migration into two steps");
        }
        other => panic!("expected RequestChanges from Feedback Enter, got {other:?}"),
    }
    assert!(state.overlay().is_none());
}

#[test]
fn closing_pending_plan_shows_alt_p_banner_and_draft_revert_clears_it_silently() {
    let (mut state, mut projector) = state_with_pending_plan();

    // Closing PlanView via Esc leaves the plan awaiting approval and shows the Alt+P banner.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    assert!(state.overlay().is_none());
    let size = Size::new(100, 24);
    let rendered = render_to_text(&state, size.width, size.height);
    assert!(
        rendered.contains("Plan ready for review") && rendered.contains("Alt+P Open plan"),
        "pending approval banner should render above composer:\n{rendered}"
    );

    // Pressing Alt+P reopens PlanView and requests a disk refresh.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT),
            &mut state,
        ),
        ControllerEffect::Plan(PlanEffect::RefreshPlans)
    );
    assert!(matches!(state.overlay(), Some(Overlay::PlanView(_))));

    // Close again, then click the banner to verify click-to-open + disk refresh.
    handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    let buf = render_to_buffer(&state, size.width, size.height);
    let (bx, by) = find_text_position(&buf, "Plan ready for review").expect("banner position");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(bx, by)), size, &mut state),
        ControllerEffect::Plan(PlanEffect::RefreshPlans)
    );
    assert!(matches!(state.overlay(), Some(Overlay::PlanView(_))));

    // Close overlay and simulate normal chat message reverting plan AwaitingApproval -> Draft (v1).
    handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    let timeline_len_before = state.timeline().len();
    let mut reverted = plan_doc(
        "plan-review",
        "Focus Separation Plan",
        "001-focus-separation.md",
        "# Focus Separation\n\n- Keep actions and feedback composer clearly separated.",
    );
    reverted.summary.status = PlanDocumentStatus::Draft;
    projector.apply(
        RuntimeEvent::PlanSaved {
            plan: reverted,
            source: source(),
        },
        &mut state,
    );
    assert!(!state.plan().is_awaiting_approval());
    assert_eq!(
        state.timeline().len(),
        timeline_len_before,
        "reverting AwaitingApproval -> Draft at same revision must not spam 'Plan saved'"
    );
    let after_revert = render_to_text(&state, size.width, size.height);
    assert!(
        !after_revert.contains("Plan ready for review"),
        "banner should hide once awaiting approval is cleared:\n{after_revert}"
    );
}

#[test]
fn ctrl_c_in_feedback_with_pending_quote_clears_quote_and_returns_to_actions() {
    let (mut state, _) = state_with_pending_plan();
    let size = Size::new(100, 24);
    let buf = render_to_buffer(&state, size.width, size.height);

    // Drag-select text inside the plan body to open a pending quote in Feedback focus.
    let (start_x, start_y) = find_text_position(&buf, "Keep actions").expect("quote start");
    let end_x = start_x + 11;
    handle_mouse_input(
        MouseInput::Down(Position::new(start_x, start_y)),
        size,
        &mut state,
    );
    handle_mouse_input(
        MouseInput::Drag(Position::new(end_x, start_y)),
        size,
        &mut state,
    );
    handle_mouse_input(
        MouseInput::Up(Position::new(end_x, start_y)),
        size,
        &mut state,
    );

    if let Some(Overlay::PlanView(view)) = state.overlay() {
        assert_eq!(view.focus(), super::PlanViewFocus::Feedback);
        assert!(view.child_state().pending_comment_quote().is_some());
    } else {
        panic!("expected PlanView in Feedback focus with pending quote");
    }

    // Ctrl+C with empty input must clear the pending quote and return to Actions focus.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut state,
        ),
        ControllerEffect::None
    );
    if let Some(Overlay::PlanView(view)) = state.overlay() {
        assert_eq!(view.focus(), super::PlanViewFocus::Actions);
        assert!(
            view.child_state().pending_comment_quote().is_none(),
            "Ctrl+C must not leave a pending comment quote dangling in Actions focus"
        );
    } else {
        panic!("expected PlanView to remain open in Actions focus");
    }
}

#[test]
fn archived_plan_composer_click_does_not_focus_feedback_and_hydrate_respects_snapshot_approval() {
    // 1. Clicking composer or dragging text on an archived (Approved) plan keeps Actions focus
    //    and places no cursor.
    let mut state = test_state();
    let mut archived = plan_doc(
        "plan-archived",
        "Approved Plan",
        "001-approved.md",
        "# Approved Plan\n\nAlready approved and immutable.",
    );
    archived.summary.status = PlanDocumentStatus::Approved;
    state.plan_mut().upsert_plan(archived);
    state.open_plan_view(None);

    let size = Size::new(100, 24);
    let (buf, initial_cursor) = render_to_buffer_and_cursor(&state, size.width, size.height);
    assert_eq!(initial_cursor, Position::new(0, 0));

    let (comp_x, comp_y) = find_text_position(&buf, "Archived plan").expect("composer row");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(comp_x, comp_y)),
            size,
            &mut state,
        ),
        ControllerEffect::None
    );
    if let Some(Overlay::PlanView(view)) = state.overlay() {
        assert_eq!(
            view.focus(),
            super::PlanViewFocus::Actions,
            "clicking composer on read-only archived plan must not enter Feedback focus"
        );
    } else {
        panic!("expected PlanView overlay");
    }
    let (_, after_click_cursor) = render_to_buffer_and_cursor(&state, size.width, size.height);
    assert_eq!(after_click_cursor, Position::new(0, 0));

    // 2. PlanUiState::hydrate respects snapshot.awaiting_approval_plan_id == None even if a plan
    //    document still carries status AwaitingApproval (e.g. after exiting Plan Mode via /plan).
    let mut hydrated = test_state();
    let stale_doc = plan_doc(
        "plan-exited",
        "Exited Plan Mode",
        "001-exited.md",
        "# Exited\n\nUser left plan mode.",
    );
    let snapshot = merry::events::PlanSessionSnapshot {
        mode: PlanModeState::Inactive,
        active_plan_id: None,
        awaiting_approval_plan_id: None,
        plans: vec![stale_doc.summary.clone()],
    };
    hydrated.plan_mut().hydrate(snapshot, vec![stale_doc]);
    assert!(
        !hydrated.plan().is_awaiting_approval(),
        "hydrate must trust snapshot.awaiting_approval_plan_id rather than resurrecting banner"
    );
    let rendered = render_to_text(&hydrated, size.width, size.height);
    assert!(!rendered.contains("Plan ready for review"), "{rendered}");
}
