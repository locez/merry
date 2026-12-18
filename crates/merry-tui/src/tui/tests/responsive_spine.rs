//! PR-2 responsive viewport matrix, centered spine, document modal chrome gating,
//! compact merged Activity Strip, and responsive overlay push-navigation tests.

use super::{find_text_position, pending_call_with_args, rendered_buffer_text, source};
use crate::tui::{
    command_details::{CapturedOutput, apply_output},
    controller::{ControllerEffect, handle_key_event, handle_mouse_input, handle_mouse_scroll_up},
    keymap::Keymap,
    layout::{HeightClass, WidthClass},
    overlay::Overlay,
    plan_view::{PlanViewFocus, plan_view_timeline_rect},
    projector::TuiProjector,
    provider_overlay::{ProviderListItem, ProviderWorkbenchFocus},
    render::{
        TimelineMouseDown, cockpit_rects, prepare_viewport, render_to_buffer,
        render_to_buffer_and_cursor, timeline_mouse_down, timeline_task_dock_rect,
        timeline_todo_dock_rect,
    },
    session_picker::{SessionPickerEntry, SessionPickerOverlay},
    state::{TimelineItem, TuiState},
    terminal::{TerminalEvent, TerminalSession},
    text_interaction::MouseInput,
    theme::TuiTheme,
    virtual_terminal::{VirtualOutputSink, VirtualTerminalConfig},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::{
    HandoffDistillOutcome,
    events::{
        PlanDocument, PlanDocumentStatus, PlanDocumentSummary, PlanId, RuntimeEvent, SessionId,
        SkillMetadata, TodoItem, TodoStatus, ToolCallId, ToolCallResult, ToolOutput,
    },
    process::{BackgroundProcessId, BackgroundProcessState, BackgroundProcessSummary},
    providers::OpenAiProtocol,
};
use merry_app::session_list::TuiSessionMetadata;
use ratatui::layout::{Position, Rect, Size};
use serde_json::json;
use std::path::PathBuf;

pub(super) fn base_state() -> TuiState {
    TuiState::new(
        PathBuf::from("/repo"),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
    .with_animations(false)
}

pub(super) fn key(state: &mut TuiState, code: KeyCode) -> ControllerEffect {
    handle_key_event(KeyEvent::new(code, KeyModifiers::NONE), state)
}

pub(super) fn draw(state: &mut TuiState, size: Size) -> ratatui::buffer::Buffer {
    prepare_viewport(state, size);
    render_to_buffer(state, size.width, size.height)
}

fn seed_plan(state: &mut TuiState, markdown: &str) {
    let plan = PlanDocument {
        summary: PlanDocumentSummary {
            id: PlanId::new("plan-pr2").unwrap(),
            title: "Responsive Spine".to_owned(),
            file_name: "plan-pr2.md".to_owned(),
            workspace_path: None,
            status: PlanDocumentStatus::AwaitingApproval,
            revision: 1,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        },
        content: markdown.to_owned(),
    };
    TuiProjector::default().apply(
        RuntimeEvent::PlanApprovalRequested {
            plan,
            source: source(),
        },
        state,
    );
}

pub(super) fn seed_finished_command(
    state: &mut TuiState,
    id: &str,
    cmd: &str,
    stdout: &str,
) -> ToolCallId {
    let call_id = ToolCallId::new(id).unwrap();
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(id, "run_process", json!({"command": cmd, "cwd": "."})),
            source: source(),
        },
        state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(call_id.clone()),
            output: Some(ToolOutput::Json {
                json: json!({
                    "kind": "process_action",
                    "status": {"kind": "exited", "code": 0},
                    "stdout": {"text": stdout},
                    "stderr": {"text": ""},
                })
                .to_string(),
            }),
            source: source(),
        },
        state,
    );
    call_id
}

pub(super) fn seed_tasks_and_todos(state: &mut TuiState) {
    state.sync_background_processes(vec![
        BackgroundProcessSummary::new(
            BackgroundProcessId::new("bg-dev").unwrap(),
            "cargo watch -x test",
            None,
            BackgroundProcessState::Running { pid: 101 },
        )
        .with_display_name(Some("watcher".to_owned())),
    ]);
    state.todo_dock_mut().set_items(vec![
        TodoItem {
            id: "t1".to_owned(),
            content: "Implement viewport profile".to_owned(),
            status: TodoStatus::Completed,
        },
        TodoItem {
            id: "t2".to_owned(),
            content: "Merge compact activity strip".to_owned(),
            status: TodoStatus::InProgress,
        },
    ]);
}

#[test]
fn four_viewport_matrix_syncs_spine_composer_margins_sticky_and_tooltip() {
    let matrix = [
        (
            Size::new(48, 38),
            WidthClass::Compact,
            HeightClass::Tall,
            0u16,
            48u16,
        ),
        (
            Size::new(48, 19),
            WidthClass::Compact,
            HeightClass::Cramped,
            0u16,
            48u16,
        ),
        (
            Size::new(96, 32),
            WidthClass::Medium,
            HeightClass::Regular,
            0u16,
            96u16,
        ),
        (
            Size::new(156, 42),
            WidthClass::UltraWide,
            HeightClass::Tall,
            26u16,
            104u16,
        ),
    ];

    for (size, expected_w, expected_h, spine_x, spine_w) in matrix {
        let mut state = base_state();
        state.push_timeline_item(TimelineItem::User {
            text: "sticky-1\nsticky-2\nsticky-3\nsticky-4".to_owned(),
        });
        state.push_timeline_item(TimelineItem::Assistant {
            text: format!(
                "{}\nRead [Guide](https://example.com/responsive-guide) now.",
                (0..45)
                    .map(|i| format!("body-row-{i:02}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        });
        state.insert_input_str("alpha\nbeta\ngamma\ndelta\nepsilon");

        let buf = draw(&mut state, size);
        let rects = cockpit_rects(size, &state);
        assert_eq!(rects.profile.width, expected_w);
        assert_eq!(rects.profile.height, expected_h);
        assert_eq!(rects.header, Rect::new(0, 0, size.width, 1));
        assert_eq!(rects.status, Rect::new(0, size.height - 1, size.width, 1));
        assert_eq!((rects.timeline.x, rects.timeline.width), (spine_x, spine_w));
        assert_eq!((rects.input.x, rects.input.width), (spine_x, spine_w));
        assert_eq!(
            (rects.completion.x, rects.completion.width),
            (spine_x, spine_w)
        );

        let text = rendered_buffer_text(&buf);
        if expected_h == HeightClass::Cramped {
            assert_eq!(
                rects.input.height, 3,
                "Cramped viewport must cap Composer to 3 rows total"
            );
            assert!(
                text.contains("sticky-1") && !text.contains("sticky-2"),
                "{text}"
            );
        } else if expected_w == WidthClass::Compact {
            assert_eq!(
                rects.input.height, 6,
                "Compact Tall caps Composer at 4 input rows + 2"
            );
            assert!(
                text.contains("sticky-1")
                    && text.contains("sticky-2")
                    && !text.contains("sticky-3"),
                "Compact sticky caps at 2 rows:\n{text}"
            );
        } else {
            assert!(
                text.contains("sticky-1")
                    && text.contains("sticky-2")
                    && text.contains("sticky-3")
                    && !text.contains("sticky-4"),
                "Medium/UltraWide sticky caps at 3 rows:\n{text}"
            );
        }
    }

    // UltraWide (156x42): verify outer margin clicks are ignored, composer width & cursor align
    // to spine, and hovered link tooltip anchors to spine-offset columns clamped to full frame.
    let size = Size::new(156, 42);
    let mut state = base_state();
    state.push_timeline_item(TimelineItem::Assistant {
        text: "Check [WideGuide](https://example.com/wide-spine-tooltip-check) here.".to_owned(),
    });
    state.insert_input_str(&"word ".repeat(30));
    prepare_viewport(&mut state, size);
    let rects = cockpit_rects(size, &state);
    assert!(
        rects.input.height >= 4,
        "long draft must wrap against 104-col spine, not 156 cols"
    );
    let (_, cursor_before) = render_to_buffer_and_cursor(&state, size.width, size.height);
    assert!(cursor_before.x >= rects.input.x && cursor_before.x < rects.input.right());
    assert!(
        state.move_input_line(false),
        "Up must move across spine-wrapped composer lines"
    );

    let buf = draw(&mut state, size);
    for margin_x in [2u16, 152u16] {
        let click = Position::new(margin_x, rects.timeline.y + 3);
        assert_eq!(
            handle_mouse_input(MouseInput::Down(click), size, &mut state),
            ControllerEffect::None
        );
        assert!(
            state.text_selection().is_none(),
            "clicking spine outer margin x={margin_x} must not start text selection"
        );
    }

    let (link_x, link_y) = find_text_position(&buf, "WideGuide").expect("link inside spine");
    assert!(
        link_x >= rects.timeline.x,
        "link must render inside centered spine (x={link_x}, spine.x={})",
        rects.timeline.x
    );
    handle_mouse_input(
        MouseInput::Move(Position::new(link_x, link_y)),
        size,
        &mut state,
    );
    assert_eq!(
        state.hovered_link().map(|l| l.url.as_str()),
        Some("https://example.com/wide-spine-tooltip-check")
    );
    let with_tooltip = render_to_buffer(&state, size.width, size.height);
    let (tip_x, _) = find_text_position(&with_tooltip, "example.com/wide-spine-tooltip-check")
        .expect("hover tooltip should render");
    assert!(
        tip_x >= rects.timeline.x && tip_x < size.width,
        "tooltip should anchor at spine-offset link column and clamp within full frame (tip_x={tip_x})"
    );
}

#[tokio::test]
async fn virtual_terminal_sgr_mouse_click_and_scroll_hit_centered_spine() {
    let size = Size::new(156, 42);
    let (mut session, handle) = TerminalSession::enter_virtual(
        VirtualTerminalConfig::new(size.width, size.height),
        VirtualOutputSink::from_callback(|_| {}),
    )
    .expect("enter virtual terminal");

    let mut state = base_state();
    state.push_timeline_item(TimelineItem::Assistant {
        text: (0..60)
            .map(|i| format!("vt-spine-line-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
    });
    state.insert_input_str("hello centered composer");
    let _ = draw(&mut state, size);
    let rects = cockpit_rects(size, &state);
    let (_, cursor_at_end) = render_to_buffer_and_cursor(&state, size.width, size.height);

    // 1. SGR left-click in left outer margin (1-based col=3, row=5) -> ignored.
    // 2. SGR click inside centered spine composer -> positions cursor inside spine.
    // 3. SGR wheel up over centered spine -> scrolls timeline up.
    let comp_x = rects.input.x + 8; // 0-based
    let comp_y = rects.input.y + 1;
    let sgr_bytes = format!(
        "\x1b[<0;3;5M\x1b[<0;3;5m\x1b[<0;{};{}M\x1b[<0;{};{}m\x1b[<64;{};{}M",
        comp_x + 1,
        comp_y + 1,
        comp_x + 1,
        comp_y + 1,
        rects.timeline.x + 10,
        rects.timeline.y + 5,
    );
    handle
        .send_input(sgr_bytes.into_bytes())
        .expect("send SGR mouse bytes");

    let mut events = Vec::new();
    while events.len() < 5 {
        let ev = session
            .next_event()
            .await
            .expect("read vt event")
            .expect("event present");
        events.push(ev);
    }

    for (idx, ev) in events.into_iter().enumerate() {
        match ev {
            TerminalEvent::Mouse(mouse) => {
                let eff = handle_mouse_input(mouse, size, &mut state);
                assert_eq!(eff, ControllerEffect::None);
                if idx == 0 {
                    assert!(
                        state.text_selection().is_none(),
                        "SGR click in outer spine margin must not start selection"
                    );
                }
            }
            TerminalEvent::MouseScrollUp(position) => {
                handle_mouse_scroll_up(position, size, &mut state);
            }
            other => panic!("unexpected VT event: {other:?}"),
        }
    }

    let (_, cursor_after_click) = render_to_buffer_and_cursor(&state, size.width, size.height);
    assert_eq!(
        cursor_after_click.x, comp_x,
        "SGR click inside centered spine composer must move cursor to clicked column (was {}, clicked {comp_x})",
        cursor_at_end.x
    );
    assert!(
        state.timeline_scroll_offset() > 0,
        "SGR wheel up over centered spine must scroll timeline"
    );
    // Clicking centered spine's `⧉ Copy` control via SGR press copies the assistant reply.
    state.scroll_timeline_up_by(usize::MAX);
    let top_buf = draw(&mut state, size);
    let (copy_x, copy_y) = find_text_position(&top_buf, "⧉ Copy").expect("reply copy chip");
    assert!(copy_x >= rects.timeline.x);
    let copy_sgr = format!("\x1b[<0;{};{}M", copy_x + 1, copy_y + 1);
    handle
        .send_input(copy_sgr.into_bytes())
        .expect("send copy click");
    let TerminalEvent::Mouse(copy_mouse) = session
        .next_event()
        .await
        .expect("read copy click")
        .expect("mouse event")
    else {
        panic!("expected decoded SGR mouse event");
    };
    match handle_mouse_input(copy_mouse, size, &mut state) {
        ControllerEffect::CopyText(copied) => assert!(copied.contains("vt-spine-line-00")),
        other => panic!("expected CopyText from centered spine SGR click, got {other:?}"),
    }
    handle.shutdown();
}

#[test]
fn document_modals_disable_reply_chrome_and_preserve_annotations_copy_and_links() {
    let doc = "# Heading Line\n\nInspect [DocLink](https://example.com/plan-doc) carefully.\n\n```rust\nfn demo() {}\n```\n";

    // 1. PlanView on wide 156x42 (never double-centered) and 80x24 / 100x24 (single-row footer).
    let mut state = base_state();
    seed_plan(&mut state, doc);

    for width in [80u16, 100u16] {
        let size = Size::new(width, 24);
        let buf = draw(&mut state, size);
        let text = rendered_buffer_text(&buf);
        assert!(
            !text.contains("🎀 Merry"),
            "PlanView must not leak assistant reply chrome:\n{text}"
        );
        assert!(text.contains("[⧉]") && text.contains("[×]"), "{text}");
        // All footer chips stay on a single row at 80–100 cols.
        let (_, handoff_y) = find_text_position(&buf, "Handoff").expect("Handoff chip");
        let (_, comment_y) = find_text_position(&buf, "Comment").expect("Comment chip");
        assert_eq!(
            handoff_y, comment_y,
            "PlanView footer must remain single-row at width {width}:\n{text}"
        );
    }

    let wide = Size::new(156, 42);
    let buf = draw(&mut state, wide);
    let tl_rect = plan_view_timeline_rect(&state, Rect::new(0, 0, wide.width, wide.height));
    assert!(
        tl_rect.x <= 4 && tl_rect.width > 120,
        "PlanView child timeline must use modal rect and never double-center: {tl_rect:?}"
    );

    // Row 0 top-right inside PlanView document body returns TimelineMouseDown::Select (NOT Copy!).
    let child = match state.overlay() {
        Some(Overlay::PlanView(v)) => v.child_state(),
        _ => panic!("expected PlanView"),
    };
    let row0_right = Position::new(tl_rect.right().saturating_sub(4), tl_rect.y + 1);
    assert!(
        matches!(
            timeline_mouse_down(child, tl_rect, wide, row0_right),
            TimelineMouseDown::Select(_)
        ),
        "row-0 top-right click in PlanView must start selection, not invisible reply copy"
    );

    // Code block Copy still works, header [⧉] copies full plan, and URL hover tooltip + click work.
    let (code_copy_x, code_copy_y) =
        find_text_position(&buf, "⧉ Copy").expect("fenced code block copy");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(code_copy_x, code_copy_y)),
            wide,
            &mut state
        ),
        ControllerEffect::CopyText("fn demo() {}\n".to_owned())
    );
    let (hdr_copy_x, hdr_copy_y) = find_text_position(&buf, "[⧉]").expect("header copy");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(hdr_copy_x + 1, hdr_copy_y)),
            wide,
            &mut state
        ),
        ControllerEffect::CopyText(doc.to_owned())
    );
    let (link_x, link_y) = find_text_position(&buf, "DocLink").expect("plan link");
    handle_mouse_input(
        MouseInput::Move(Position::new(link_x, link_y)),
        wide,
        &mut state,
    );
    assert_eq!(
        state
            .overlay()
            .and_then(Overlay::child_timeline_state)
            .and_then(TuiState::hovered_link)
            .map(|l| l.url.as_str()),
        Some("https://example.com/plan-doc")
    );
    let plan_tip = render_to_buffer(&state, wide.width, wide.height);
    assert!(
        rendered_buffer_text(&plan_tip).contains("example.com/plan-doc"),
        "PlanView hovered URL tooltip must render"
    );

    // Alt+C quote annotation & drag-copy still work in PlanView, and embedded composer auto-grows 1..=4 rows.
    let (head_x, head_y) = find_text_position(&buf, "Heading").expect("heading");
    handle_mouse_input(
        MouseInput::Down(Position::new(head_x, head_y)),
        wide,
        &mut state,
    );
    handle_mouse_input(
        MouseInput::Drag(Position::new(head_x + 6, head_y)),
        wide,
        &mut state,
    );
    handle_mouse_input(
        MouseInput::Up(Position::new(head_x + 6, head_y)),
        wide,
        &mut state,
    );
    assert!(
        matches!(state.overlay(), Some(Overlay::PlanView(v)) if v.child_state().pending_comment_quote().is_some() && v.focus() == PlanViewFocus::Feedback),
        "drag annotation in PlanView comment mode must capture quote and focus feedback"
    );
    // Toggle comment mode off via Alt+C -> drag selection now copies text directly.
    handle_key_event(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT),
        &mut state,
    );
    handle_mouse_input(
        MouseInput::Down(Position::new(head_x, head_y)),
        wide,
        &mut state,
    );
    handle_mouse_input(
        MouseInput::Drag(Position::new(head_x + 6, head_y)),
        wide,
        &mut state,
    );
    let drag_copy = handle_mouse_input(
        MouseInput::Up(Position::new(head_x + 6, head_y)),
        wide,
        &mut state,
    );
    assert!(
        matches!(drag_copy, ControllerEffect::CopyText(ref s) if s.contains("Heading")),
        "drag selection with comment mode off must copy text, got {drag_copy:?}"
    );
    if let Some(Overlay::PlanView(v)) = state.overlay_mut() {
        v.focus_feedback();
        v.child_state_mut().insert_input_str("l1\nl2\nl3\nl4\nl5");
    }
    let grown_tl = plan_view_timeline_rect(&state, Rect::new(0, 0, wide.width, wide.height));
    assert_eq!(
        tl_rect.height - grown_tl.height,
        3,
        "embedded composer should auto-grow from 1 to 4 visible lines (+3 rows)"
    );

    // 2. HandoffPreview also disables reply chrome & row-0 top-right returns Select.
    let mut handoff_state = base_state();
    handoff_state.open_handoff_preview(HandoffDistillOutcome {
        source_session_id: SessionId::new("s-handoff").unwrap(),
        relative_path: ".merry/handoffs/test.md".to_owned(),
        title: "Handoff Test".to_owned(),
        content: doc.to_owned(),
    });
    let h_buf = draw(&mut handoff_state, wide);
    assert!(!rendered_buffer_text(&h_buf).contains("🎀 Merry"));
    let h_rect = crate::tui::handoff_view::handoff_preview_timeline_rect(
        &handoff_state,
        Rect::new(0, 0, wide.width, wide.height),
    );
    let h_child = handoff_state
        .overlay()
        .and_then(Overlay::child_timeline_state)
        .expect("handoff child");
    assert!(matches!(
        timeline_mouse_down(
            h_child,
            h_rect,
            wide,
            Position::new(h_rect.right().saturating_sub(4), h_rect.y + 1),
        ),
        TimelineMouseDown::Select(_)
    ));
}

#[test]
fn compact_and_cramped_activity_strip_merges_task_and_todo_docks() {
    let mut state = base_state();
    seed_tasks_and_todos(&mut state);
    state.push_timeline_item(TimelineItem::Assistant {
        text: "timeline body content".to_owned(),
    });

    // 1. Compact (48x38): merged 1-row capsule + mutually exclusive tabbed drawer.
    let compact = Size::new(48, 38);
    let buf = draw(&mut state, compact);
    let text = rendered_buffer_text(&buf);
    let rects = cockpit_rects(compact, &state);
    let task_rect = timeline_task_dock_rect(&state, rects.timeline, rects.profile);
    let todo_rect = timeline_todo_dock_rect(&state, rects.timeline, rects.profile);
    assert_eq!(
        task_rect.height, 1,
        "merged compact capsule must occupy 1 row"
    );
    assert!(
        todo_rect.is_empty(),
        "TodoDock merges into the single Activity Strip"
    );
    assert!(
        text.contains("[Tasks 1]") && text.contains("[Todos 1/2]"),
        "{text}"
    );

    // Clicking [Todos 1/2] opens the tabbed drawer on the Todos tab.
    let (todos_x, todos_y) = find_text_position(&buf, "[Todos 1/2]").expect("Todos tab chip");
    handle_mouse_input(
        MouseInput::Down(Position::new(todos_x + 1, todos_y)),
        compact,
        &mut state,
    );
    let todos_open = draw(&mut state, compact);
    let todos_text = rendered_buffer_text(&todos_open);
    assert!(todos_text.contains("[▌ Todos 1/2]"), "{todos_text}");
    assert!(
        todos_text.contains("Merge compact activity strip"),
        "{todos_text}"
    );

    // Clicking [Tasks 1] switches in-place to the Tasks tab.
    let (tasks_x, tasks_y) = find_text_position(&todos_open, "[Tasks 1]").expect("Tasks tab chip");
    handle_mouse_input(
        MouseInput::Down(Position::new(tasks_x + 1, tasks_y)),
        compact,
        &mut state,
    );
    let tasks_open = draw(&mut state, compact);
    let tasks_text = rendered_buffer_text(&tasks_open);
    assert!(
        tasks_text.contains("[▌ Tasks 1]") && tasks_text.contains("watcher"),
        "{tasks_text}"
    );
    assert!(
        !tasks_text.contains("Merge compact activity strip"),
        "{tasks_text}"
    );

    // 2. Cramped (48x19): forced 1-row capsule even while expanded flags are true!
    let cramped = Size::new(48, 19);
    let _ = draw(&mut state, cramped);
    let cramped_rects = cockpit_rects(cramped, &state);
    assert_eq!(
        timeline_task_dock_rect(&state, cramped_rects.timeline, cramped_rects.profile).height,
        1,
        "Cramped viewport must force the merged activity strip to 1 row"
    );

    // 3. Medium (96x32): docks stay separate (not merged).
    let medium = Size::new(96, 32);
    let _ = draw(&mut state, medium);
    let med_rects = cockpit_rects(medium, &state);
    assert!(!timeline_task_dock_rect(&state, med_rects.timeline, med_rects.profile).is_empty());
    assert!(!timeline_todo_dock_rect(&state, med_rects.timeline, med_rects.profile).is_empty());
}

#[test]
fn compact_push_navigation_command_details_shortcuts_and_dialog_backdrop() {
    let compact = Size::new(48, 38);
    let cramped = Size::new(48, 19);

    // 1. Skills push navigation (List <-> [← Back] Detail -> Insert).
    let mut state = base_state();
    state.set_completion_skills(vec![
        SkillMetadata::new(
            "code-review",
            "Review recent changes thoroughly",
            PathBuf::from("skills/code-review/SKILL.md"),
            PathBuf::from("/skills"),
        )
        .unwrap(),
    ]);
    prepare_viewport(&mut state, compact);
    assert!(state.open_skills_picker());
    let list_buf = draw(&mut state, compact);
    assert!(rendered_buffer_text(&list_buf).contains("$code-review"));
    key(&mut state, KeyCode::Enter);
    let detail_buf = draw(&mut state, compact);
    let detail_text = rendered_buffer_text(&detail_buf);
    assert!(
        detail_text.contains("[← Back]") && detail_text.contains("Review recent changes"),
        "{detail_text}"
    );
    let (back_x, back_y) = find_text_position(&detail_buf, "[← Back]").expect("Skills back bar");
    handle_mouse_input(
        MouseInput::Down(Position::new(back_x + 1, back_y)),
        compact,
        &mut state,
    );
    assert!(matches!(state.overlay(), Some(Overlay::Skills(p)) if !p.is_detail_open()));
    key(&mut state, KeyCode::Right);
    key(&mut state, KeyCode::Enter);
    assert!(state.overlay().is_none());
    assert_eq!(state.input_text(), "$code-review ");

    // 2. ProviderWorkbench Compact push navigation (List <-> [← Back] Detail).
    let mut state = base_state();
    prepare_viewport(&mut state, compact);
    state.open_provider_manager(vec![ProviderListItem::new(
        "acme",
        "Acme",
        crate::config::ConfiguredProviderKind::OpenAiCompatible,
        Some(OpenAiProtocol::Responses),
        Some("acme-1"),
    )]);
    let _ = draw(&mut state, compact);
    key(&mut state, KeyCode::Enter);
    assert!(matches!(
        state.overlay(),
        Some(Overlay::ProviderManager(m)) if m.focus() == ProviderWorkbenchFocus::Detail
    ));
    let prov_detail = draw(&mut state, compact);
    let (pb_x, pb_y) = find_text_position(&prov_detail, "[← Back]").expect("Provider back bar");
    handle_mouse_input(
        MouseInput::Down(Position::new(pb_x + 1, pb_y)),
        compact,
        &mut state,
    );
    assert!(matches!(
        state.overlay(),
        Some(Overlay::ProviderManager(m)) if m.focus() == ProviderWorkbenchFocus::List
    ));

    // 3. CommandDetails on modal_frame: Compact push nav + unified keys + Cramped safety.
    let mut state = base_state();
    let c1 = seed_finished_command(&mut state, "c1", "echo first", "out-1");
    let c2 = seed_finished_command(&mut state, "c2", "echo second", "out-2");
    prepare_viewport(&mut state, compact);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT),
            &mut state
        ),
        ControllerEffect::LoadCommandOutput(c2.clone())
    );
    apply_output(&mut state, &c2, Ok(CapturedOutput::Text("out-2".into())));
    let cd_detail = draw(&mut state, compact);
    let cd_text = rendered_buffer_text(&cd_detail);
    assert!(
        cd_text.contains("[← Back]") && cd_text.contains("[×]"),
        "{cd_text}"
    );
    // Esc on Compact Detail pushes to History List; Up + Enter opens c1 in Detail; Esc -> List -> Esc closes.
    key(&mut state, KeyCode::Esc);
    let cd_list = draw(&mut state, compact);
    assert!(
        rendered_buffer_text(&cd_list).contains("HISTORY"),
        "{cd_list:?}"
    );
    assert_eq!(
        key(&mut state, KeyCode::Up),
        ControllerEffect::LoadCommandOutput(c1.clone())
    );
    apply_output(&mut state, &c1, Ok(CapturedOutput::Text("out-1".into())));
    key(&mut state, KeyCode::Enter);
    let cd_cramped = draw(&mut state, cramped);
    assert!(rendered_buffer_text(&cd_cramped).contains("[← Back]"));
    // Clicking backdrop closes CommandDetails directly.
    handle_mouse_input(MouseInput::Down(Position::new(0, 0)), compact, &mut state);
    assert!(state.overlay().is_none());

    // 4. Settings & SessionPicker compact push navigation in Compact (48x38) and Cramped (48x19).
    let mut state = base_state();
    prepare_viewport(&mut state, compact);
    state.open_settings();
    let _ = draw(&mut state, compact);
    key(&mut state, KeyCode::Right);
    assert!(rendered_buffer_text(&draw(&mut state, cramped)).contains("Settings"));
    key(&mut state, KeyCode::Esc);
    assert!(matches!(state.overlay(), Some(Overlay::Settings(_))));

    let mut state = base_state();
    let mut metadata = TuiSessionMetadata::new(
        SessionId::new("sess-1").unwrap(),
        PathBuf::from("/repo"),
        1_700_000_000_000,
    );
    metadata.topic = Some("Compact session".to_owned());
    let entry = SessionPickerEntry {
        metadata,
        in_use: false,
    };
    state.open_session_picker(SessionPickerOverlay::new(
        PathBuf::from("/repo"),
        vec![entry],
        None,
        false,
    ));
    let sp_list = draw(&mut state, compact);
    assert!(rendered_buffer_text(&sp_list).contains("Compact session"));
    handle_key_event(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT),
        &mut state,
    );
    let sp_detail = draw(&mut state, cramped);
    assert!(
        rendered_buffer_text(&sp_detail).contains("Back"),
        "SessionPicker compact detail should show Back navigation"
    );
    key(&mut state, KeyCode::Esc);
    assert!(matches!(state.overlay(), Some(Overlay::SessionPicker(_))));

    // 5. Overlay::Dialog: inner blank stays open, [×] closes, backdrop dismisses cleanly.
    let dialog_size = Size::new(96, 32);
    let mut state = base_state();
    state.show_info_dialog("Notice", "Backdrop click should close me.".to_owned());
    let dialog_buf = draw(&mut state, dialog_size);
    let (body_x, body_y) = find_text_position(&dialog_buf, "Backdrop click").expect("dialog body");
    handle_mouse_input(
        MouseInput::Down(Position::new(body_x, body_y)),
        dialog_size,
        &mut state,
    );
    assert!(
        matches!(state.overlay(), Some(Overlay::Dialog(_))),
        "clicking inside Overlay::Dialog body must keep the dialog open"
    );
    let (close_x, close_y) = find_text_position(&dialog_buf, "[×]").expect("dialog close chip");
    handle_mouse_input(
        MouseInput::Down(Position::new(close_x + 1, close_y)),
        dialog_size,
        &mut state,
    );
    assert!(
        state.overlay().is_none(),
        "clicking [×] must close Overlay::Dialog"
    );

    state.show_info_dialog("Notice", "Backdrop click should close me.".to_owned());
    let _ = draw(&mut state, dialog_size);
    handle_mouse_input(
        MouseInput::Down(Position::new(0, 0)),
        dialog_size,
        &mut state,
    );
    assert!(
        state.overlay().is_none(),
        "clicking outside Overlay::Dialog must dismiss the dialog"
    );
}
