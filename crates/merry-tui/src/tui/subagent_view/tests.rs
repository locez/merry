//! Unit tests for subagent timeline cards and fullscreen takeover drill-in.

use crate::tui::{
    controller::{
        ControllerEffect, handle_key_event, handle_mouse_input, handle_mouse_scroll_down,
        handle_mouse_scroll_up,
    },
    keymap::Keymap,
    overlay::Overlay,
    projector::TuiProjector,
    render::{render_to_buffer, render_to_text},
    state::TuiState,
    text_interaction::MouseInput,
    theme::TuiTheme,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{
    RuntimeEvent, RuntimeEventSource, SessionId, SubagentActivityPhase, SubagentActivitySnapshot,
    SubagentId, SubagentStatusView, SubagentTaskId,
};
use ratatui::layout::{Position, Size};
use serde_json::{Value, json};

fn source() -> RuntimeEventSource {
    RuntimeEventSource::new(SessionId::new("test-session").expect("session id"), 1)
}

fn test_tui_state() -> TuiState {
    TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
}

fn activity_snapshot(
    agent_id: &str,
    task_id: &str,
    run_epoch: u64,
    phase: SubagentActivityPhase,
    summary: &str,
    updated_at_ms: u64,
) -> SubagentActivitySnapshot {
    SubagentActivitySnapshot {
        subagent_id: SubagentId::new(agent_id).expect("agent id"),
        task_id: SubagentTaskId::new(task_id).expect("task id"),
        run_epoch,
        phase,
        summary: summary.to_owned(),
        updated_at_ms,
    }
}

fn status_view(
    agent_id: &str,
    task_id: &str,
    status: &str,
    summary: &str,
    result: Value,
    diagnostics: Value,
) -> SubagentStatusView {
    serde_json::from_value(json!({
        "agent_id": agent_id,
        "task_id": task_id,
        "status": status,
        "summary": summary,
        "result": result,
        "changed_paths": [],
        "diagnostics": diagnostics
    }))
    .expect("valid status view")
}

fn rendered_buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
    let mut out = String::new();
    for y in buffer.area.y..buffer.area.bottom() {
        for x in buffer.area.x..buffer.area.right() {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn find_text_position(buffer: &ratatui::buffer::Buffer, needle: &str) -> Option<(u16, u16)> {
    for y in buffer.area.y..buffer.area.bottom() {
        let mut row = String::new();
        let mut cols = Vec::new();
        for x in buffer.area.x..buffer.area.right() {
            let sym = buffer[(x, y)].symbol();
            let start = row.len();
            row.push_str(sym);
            cols.push((start, x));
        }
        if let Some(byte_idx) = row.find(needle)
            && let Some((_, col)) = cols.into_iter().find(|(start, _)| *start == byte_idx)
        {
            return Some((col, y));
        }
    }
    None
}

fn click_text(
    buffer: &ratatui::buffer::Buffer,
    needle: &str,
    dx: u16,
    size: Size,
    state: &mut TuiState,
) -> ControllerEffect {
    let (x, y) = find_text_position(buffer, needle).expect(needle);
    handle_mouse_input(MouseInput::Down(Position::new(x + dx, y)), size, state)
}

#[test]
fn subagent_card_and_status_chip_open_fullscreen_takeover_and_switch_agents() {
    let mut state = test_tui_state();
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::SubagentStarted {
            agent_id: SubagentId::new("agent-alpha").expect("agent id"),
            task_id: SubagentTaskId::new("task-1").expect("task id"),
            source: source(),
        },
        &mut state,
    );
    state.update_subagent_activity(&[activity_snapshot(
        "agent-alpha",
        "task-1",
        1,
        SubagentActivityPhase::Running,
        "Inspecting layout engine",
        100,
    )]);
    projector.apply(
        RuntimeEvent::SubagentCompleted {
            agent_id: SubagentId::new("agent-beta").expect("agent id"),
            task_id: SubagentTaskId::new("task-2").expect("task id"),
            summary: "Audit finished".to_owned(),
            changed_paths: vec!["src/lib.rs".to_owned()],
            usage: None,
            source: source(),
        },
        &mut state,
    );

    let size = Size::new(100, 26);
    let buffer = render_to_buffer(&state, size.width, size.height);
    let text = rendered_buffer_text(&buffer);
    for expected in ["agent-alpha", "[Inspect ▸]", "[2 agents]"] {
        assert!(text.contains(expected), "{text}");
    }

    assert_eq!(
        click_text(&buffer, "Subagent agent-alpha", 0, size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert!(matches!(state.overlay(), Some(Overlay::SubagentInspect(_))));

    let takeover = render_to_buffer(&state, size.width, size.height);
    let takeover_text = rendered_buffer_text(&takeover);
    for expected in [
        "Subagent · agent-alpha",
        "Inspecting layout engine",
        "AGENTS",
        "│",
        "▌ ",
        "agent-beta",
        "Guide agent-alpha",
        "[Stop agent]",
    ] {
        assert!(takeover_text.contains(expected), "{takeover_text}");
    }
    assert!(
        !takeover_text.contains("[Close]"),
        "redundant Close button must be removed:\n{takeover_text}"
    );

    // Narrow viewport (< 76 inner cols) automatically degrades to top horizontal tabs.
    let narrow_text = render_to_text(&state, 60, 26);
    assert!(!narrow_text.contains("AGENTS"), "{narrow_text}");
    assert!(narrow_text.contains("[▌ "), "{narrow_text}");

    assert_eq!(
        click_text(&takeover, "[Stop agent]", 1, size, &mut state),
        ControllerEffect::CancelSubagent("agent-alpha".to_owned())
    );
    assert_eq!(
        click_text(&takeover, "agent-beta", 0, size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    let beta_text = render_to_text(&state, size.width, size.height);
    for expected in [
        "Subagent · agent-beta",
        "src/lib.rs",
        "Follow up with agent-beta",
    ] {
        assert!(beta_text.contains(expected), "{beta_text}");
    }

    // Mouse wheel over the left AGENTS rail switches agents; right pane scrolls timeline.
    let (rail_x, rail_y) = find_text_position(&takeover, "agent-beta").expect("rail row");
    assert_eq!(
        handle_mouse_scroll_up(Position::new(rail_x, rail_y), size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(
        state.inspected_subagent_id().as_deref(),
        Some("agent-alpha")
    );
    assert_eq!(
        handle_mouse_scroll_down(Position::new(rail_x, rail_y), size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-beta"));

    if let Some(Overlay::SubagentInspect(view)) = state.overlay_mut() {
        view.child_state_mut()
            .push_timeline_item(super::TimelineItem::Assistant {
                text: (0..30)
                    .map(|i| format!("child-line-{i:02}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            });
    }
    let tl_rect = super::subagent_view_timeline_rect(
        &state,
        ratatui::layout::Rect::new(0, 0, size.width, size.height),
    );
    let tl_pos = Position::new(tl_rect.x + 4, tl_rect.y + 2);
    let _ = render_to_buffer(&state, size.width, size.height);
    assert_eq!(
        handle_mouse_scroll_up(tl_pos, size, &mut state),
        ControllerEffect::None
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-beta"));
    let scrolled_up = match state.overlay() {
        Some(Overlay::SubagentInspect(v)) => v.child_state().timeline_scroll_offset(),
        _ => 0,
    };
    assert!(
        scrolled_up > 0,
        "wheel over right pane must scroll child timeline"
    );
    assert_eq!(
        handle_mouse_scroll_down(tl_pos, size, &mut state),
        ControllerEffect::None
    );
    let scrolled_down = match state.overlay() {
        Some(Overlay::SubagentInspect(v)) => v.child_state().timeline_scroll_offset(),
        _ => usize::MAX,
    };
    assert!(scrolled_down < scrolled_up);

    // Type a follow-up message directly inside the takeover composer and submit.
    for ch in "check tests too".chars() {
        assert_eq!(
            handle_key_event(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut state
            ),
            ControllerEffect::None
        );
    }
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::SendSubagentMessage {
            agent_id: "agent-beta".to_owned(),
            message: "check tests too".to_owned(),
        }
    );
    assert!(render_to_text(&state, size.width, size.height).contains("check tests too"));

    assert_eq!(
        handle_mouse_scroll_down(Position::new(40, 10), size, &mut state),
        ControllerEffect::None
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    assert!(state.overlay().is_none());

    let parent = render_to_buffer(&state, size.width, size.height);
    assert_eq!(
        click_text(&parent, "[2 agents]", 1, size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert!(matches!(state.overlay(), Some(Overlay::SubagentInspect(_))));

    // Scrolled AGENTS rail (subagents.len() > visible, rail_offset > 0): click resolves offset row.
    for i in 0..8 {
        state.apply_subagent_status_views(&[status_view(
            &format!("agent-extra-{i}"),
            &format!("task-extra-{i}"),
            "completed",
            "done",
            Value::Null,
            Value::Null,
        )]);
    }
    state.select_subagent_inspect("agent-extra-7".to_owned());
    let short = Size::new(100, 12);
    let scrolled_rail = render_to_buffer(&state, short.width, short.height);
    assert_eq!(
        click_text(&scrolled_rail, "agent-extra-6", 0, short, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(
        state.inspected_subagent_id().as_deref(),
        Some("agent-extra-6")
    );
}

#[test]
fn subagent_display_name_renders_across_task_dock_timeline_and_takeover_while_routing_by_id() {
    let mut state = test_tui_state();
    let mut projector = TuiProjector::default();
    let agent_id = SubagentId::new("agent-1").expect("agent id");
    let task_id = SubagentTaskId::new("task-1").expect("task id");

    projector.apply(
        RuntimeEvent::SubagentSpawned {
            agent_id: agent_id.clone(),
            task_id: task_id.clone(),
            task_anchor: "Audit workspace".to_owned(),
            display_name: Some("Layout Audit".to_owned()),
            role: Some("explore".to_owned()),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::SubagentStarted {
            agent_id,
            task_id,
            source: source(),
        },
        &mut state,
    );

    let size = Size::new(110, 26);
    // While the active subagent card is visible inside the viewport, TaskDock stays
    // hidden (no duplication); the timeline card renders display_name directly.
    let visible = render_to_text(&state, size.width, size.height);
    assert!(visible.contains("Subagent Layout Audit"), "{visible}");
    assert!(!visible.contains("[Tasks "), "{visible}");

    // Push enough output below so the active subagent card scrolls out of viewport,
    // triggering the sticky TaskDock with display_name and ID-based click routing.
    let filler = (0..40)
        .map(|idx| format!("progress-line-{idx:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    state.push_timeline_item(super::TimelineItem::Assistant { text: filler });

    let collapsed = render_to_text(&state, size.width, size.height);
    assert!(collapsed.contains("Layout Audit: running"), "{collapsed}");

    // Expanded Tasks dock shows display_name and routes clicks by agent_id.
    state.task_dock_mut().toggle_expanded();
    let expanded_buf = render_to_buffer(&state, size.width, size.height);
    assert!(rendered_buffer_text(&expanded_buf).contains("Layout Audit"));
    assert_eq!(
        click_text(&expanded_buf, "Layout Audit", 0, size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-1"));

    let takeover = render_to_text(&state, size.width, size.height);
    assert!(
        takeover.contains("Subagent · Layout Audit (agent-1)"),
        "{takeover}"
    );
    assert!(takeover.contains("Guide Layout Audit"), "{takeover}");
}

#[test]
fn subagent_view_resets_activity_log_on_newer_run_epoch_and_ignores_stale_epoch() {
    use SubagentActivityPhase::{Completed, Failed, Running, Starting};

    let mut state = test_tui_state();
    for (epoch, phase, summary, ts) in [
        (1, Running, "epoch-1 step", 100),
        (1, Completed, "epoch-1 done", 200),
        // Wake epoch 2 resets activity log and advances epoch; stale epoch 1 must be ignored.
        (2, Starting, "epoch-2 starting", 250),
        (1, Failed, "stale epoch-1 failure", 999),
    ] {
        state.update_subagent_activity(&[activity_snapshot(
            "agent-wake",
            "task-wake",
            epoch,
            phase,
            summary,
            ts,
        )]);
    }

    let entry = state.subagent_by_id("agent-wake").expect("entry exists");
    assert_eq!(entry.run_epoch, 2);
    assert_eq!(entry.summary, "epoch-2 starting");
    assert_eq!(entry.activity_log.len(), 1);
    assert_eq!(entry.activity_log[0].summary, "epoch-2 starting");
}

#[test]
fn subagent_view_clears_restored_status_conclusion_and_diagnostic_on_wake_snapshot() {
    let mut state = test_tui_state();

    // Restoring from status view leaves entry.run_epoch == 0 with terminal phase + old conclusion/diagnostic.
    state.apply_subagent_status_views(&[status_view(
        "agent-restored",
        "task-restored",
        "completed",
        "Old completed run",
        json!({ "conclusion": "Stale conclusion from epoch 1" }),
        json!({ "code": "subagent_timeout", "message": "old timeout diagnostic" }),
    )]);
    let before = state.subagent_by_id("agent-restored").expect("restored");
    assert_eq!(before.run_epoch, 0);
    assert!(before.conclusion.is_some() && before.diagnostic.is_some());

    // Waking with run_epoch = 2 must clear stale conclusion, diagnostic, and previous activity log.
    state.update_subagent_activity(&[activity_snapshot(
        "agent-restored",
        "task-restored",
        2,
        SubagentActivityPhase::Starting,
        "starting wake run",
        500,
    )]);

    let after = state.subagent_by_id("agent-restored").expect("woken");
    assert_eq!(after.run_epoch, 2);
    assert_eq!(
        (after.conclusion.as_deref(), after.diagnostic.as_deref()),
        (None, None)
    );
    assert_eq!(after.activity_log.len(), 1);
    assert_eq!(after.activity_log[0].summary, "starting wake run");
}

#[test]
fn subagent_view_renders_structured_output() {
    let mut state = test_tui_state();
    let structured = json!({ "verdict": "approved", "count": 3 });
    let apply = |s: &mut TuiState, res: Value| {
        s.apply_subagent_status_views(&[status_view(
            "agent-json",
            "task-json",
            "completed",
            "child completed",
            res,
            Value::Null,
        )]);
    };

    apply(
        &mut state,
        json!({ "conclusion": "", "structured_output": structured }),
    );
    let entry = state.subagent_by_id("agent-json").expect("entry exists");
    let conclusion = entry
        .conclusion
        .as_deref()
        .expect("structured output populates conclusion");
    assert!(
        conclusion.contains("\"verdict\": \"approved\""),
        "{conclusion}"
    );
    assert!(conclusion.contains("\"count\": 3"), "{conclusion}");

    let mut fallback = test_tui_state();
    super::append_fallback_summary(&mut fallback, entry);
    let assistant_texts: Vec<&str> = fallback
        .timeline()
        .iter()
        .filter_map(|item| match item {
            super::TimelineItem::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_texts.len(), 1);
    assert!(!assistant_texts[0].trim().is_empty());
    assert!(assistant_texts[0].contains("\"verdict\": \"approved\""));

    // Both text conclusion and structured_output render together without dropping either.
    apply(
        &mut state,
        json!({ "conclusion": "Checked all files.", "structured_output": structured }),
    );
    let mixed = state
        .subagent_by_id("agent-json")
        .expect("entry")
        .conclusion
        .as_deref()
        .expect("mixed");
    assert!(mixed.contains("Checked all files."), "{mixed}");
    assert!(mixed.contains("\"verdict\": \"approved\""), "{mixed}");
}

#[test]
fn subagent_view_clears_stale_result_and_diagnostic_across_transitions() {
    let mut state = test_tui_state();
    let apply = |s: &mut TuiState, status: &str, summary: &str, res: Value, diag: Value| {
        s.apply_subagent_status_views(&[status_view(
            "agent-json",
            "task-json",
            status,
            summary,
            res,
            diag,
        )]);
    };
    let pair = |s: &TuiState| {
        let e = s.subagent_by_id("agent-json").expect("entry");
        (e.conclusion.clone(), e.diagnostic.clone())
    };

    let seed_res = json!({ "conclusion": "Checked all files.", "structured_output": { "verdict": "approved" } });
    apply(
        &mut state,
        "completed",
        "child completed",
        seed_res,
        Value::Null,
    );
    assert!(pair(&state).0.is_some());

    // Transitioning back to Running via status view must clear stale conclusion & diagnostic.
    apply(
        &mut state,
        "running",
        "handling follow-up",
        Value::Null,
        Value::Null,
    );
    assert_eq!(pair(&state), (None, None));

    // Blocked(with diagnostic) -> Completed(diagnostics: None) clears stale diagnostic,
    // and Completed(with result) -> Completed(result: None) clears stale conclusion.
    let missing_diag =
        json!({ "code": "subagent_final_output_missing", "message": "missing tool call" });
    apply(
        &mut state,
        "blocked",
        "blocked",
        json!({ "conclusion": "ignored" }),
        missing_diag,
    );
    assert_eq!(state.subagent_by_id("agent-json").unwrap().conclusion, None);
    assert!(
        state
            .subagent_by_id("agent-json")
            .unwrap()
            .diagnostic
            .is_some()
    );

    apply(
        &mut state,
        "completed",
        "recovered",
        json!({ "conclusion": "Recovered output" }),
        Value::Null,
    );
    assert_eq!(pair(&state), (Some("Recovered output".to_owned()), None));

    apply(
        &mut state,
        "completed",
        "completed without result",
        Value::Null,
        Value::Null,
    );
    assert_eq!(state.subagent_by_id("agent-json").unwrap().conclusion, None);

    // Live upsert_subagent transitions must clear stale conclusion/diagnostic across phases.
    let upsert = |s: &mut TuiState, phase, diag: Option<&str>| {
        s.upsert_subagent(crate::tui::state::SubagentUpdate {
            agent_id: "agent-json".to_owned(),
            task_id: "task-json".to_owned(),
            display_name: None,
            role: None,
            crew_timeline_index: None,
            phase,
            summary: "live event".to_owned(),
            changed_paths: None,
            diagnostic: diag.map(str::to_owned),
        });
    };
    apply(
        &mut state,
        "completed",
        "done",
        json!({ "conclusion": "Epoch 1 conclusion" }),
        Value::Null,
    );
    upsert(&mut state, super::SubagentPhase::Failed, Some("boom"));
    assert_eq!(pair(&state), (None, Some("boom".to_owned())));

    upsert(&mut state, super::SubagentPhase::Completed, None);
    assert_eq!(state.subagent_by_id("agent-json").unwrap().diagnostic, None);

    upsert(&mut state, super::SubagentPhase::Running, None);
    assert_eq!(pair(&state), (None, None));
}

#[test]
fn polling_placeholder_child_running_never_clobbers_live_activity_and_task_dock_formats_summary() {
    let mut state = test_tui_state();
    state.update_subagent_activity(&[activity_snapshot(
        "agent-poll",
        "task-poll",
        1,
        SubagentActivityPhase::Running,
        "tool: run_process sleep 120 && echo done",
        100,
    )]);

    // 1Hz snapshot polling sends placeholder summaries; none may overwrite active tool activity.
    for placeholder in [
        "child running",
        "child queued",
        "child starting",
        "child waiting",
        "child running: worker",
        "handling follow-up",
        "waking persisted subagent",
        "running",
        "starting",
        "waiting",
        "working",
    ] {
        state.apply_subagent_status_views(&[status_view(
            "agent-poll",
            "task-poll",
            "running",
            placeholder,
            Value::Null,
            Value::Null,
        )]);
        assert_eq!(
            state.subagent_by_id("agent-poll").unwrap().summary,
            "tool: run_process sleep 120 && echo done",
            "placeholder {placeholder:?} must not overwrite live activity"
        );
    }

    // Push filler so TaskDock activates and verify formatted activity in both collapsed & expanded views.
    state.push_timeline_item(super::TimelineItem::Assistant {
        text: (0..35)
            .map(|i| format!("filler-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
    });
    let collapsed = render_to_text(&state, 110, 24);
    assert!(
        collapsed.contains("Running sleep 120 && echo done"),
        "collapsed TaskDock must show formatted activity:\n{collapsed}"
    );
    assert!(!collapsed.contains("child running"), "{collapsed}");
    assert!(!collapsed.contains("tool: run_process"), "{collapsed}");

    state.task_dock_mut().toggle_expanded();
    let expanded = render_to_text(&state, 110, 24);
    assert!(
        expanded.contains("Running sleep 120 && echo done"),
        "expanded TaskDock must show formatted activity:\n{expanded}"
    );

    // Terminal status view updates summary cleanly once no longer active, and waking back
    // to Running refreshes the stale terminal summary instead of retaining "child completed".
    for (wake_status, wake_summary) in [
        ("running", "handling follow-up"),
        ("running", "child running"),
    ] {
        state.apply_subagent_status_views(&[status_view(
            "agent-poll",
            "task-poll",
            "completed",
            "child completed",
            Value::Null,
            Value::Null,
        )]);
        assert_eq!(
            state.subagent_by_id("agent-poll").unwrap().summary,
            "child completed"
        );
        state.apply_subagent_status_views(&[status_view(
            "agent-poll",
            "task-poll",
            wake_status,
            wake_summary,
            Value::Null,
            Value::Null,
        )]);
        assert_eq!(
            state.subagent_by_id("agent-poll").unwrap().summary,
            wake_summary,
            "terminal->active wake must replace stale terminal summary"
        );
    }
}
