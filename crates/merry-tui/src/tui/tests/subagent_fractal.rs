//! Unit and rendered-widget tests for Slice 2b:
//! - Unified descendant filtering & rollup badges across all 3 insertion points
//!   (`upsert_subagent`, `update_subagent_activity`, `apply_subagent_status_views`).
//! - `SubagentTakeoverOverlay` `nav_stack` push/pop, breadcrumbs, clickable `Back`,
//!   `Esc`, forced `RefreshSubagents`, `Enter` steer, and `Ctrl+C` cancel at depth >= 2.

use super::{find_text_position, rendered_buffer_text, test_state};
use crate::tui::{
    controller::{ControllerEffect, handle_key_event, handle_mouse_input},
    overlay::Overlay,
    projector::TuiProjector,
    render::{render_to_buffer, render_to_text},
    state::{SubagentCrewView, SubagentUpdate, TimelineItem, TuiState},
    subagent_view::SubagentPhase,
    text_interaction::MouseInput,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{
    PendingToolCall, SessionTranscriptItem, SubagentActivityPhase, SubagentActivitySnapshot,
    SubagentId, SubagentStatusView, SubagentTaskId, ToolCallArguments, ToolCallId, ToolCallResult,
    ToolCallResultStatus, ToolName, ToolOutput,
};
use ratatui::layout::{Position, Size};
use serde_json::{Value, json};

fn activity_snap(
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

fn status_view(value: Value) -> SubagentStatusView {
    serde_json::from_value(value).expect("valid SubagentStatusView JSON")
}

fn click_text(
    buffer: &ratatui::buffer::Buffer,
    needle: &str,
    dx: u16,
    size: Size,
    state: &mut TuiState,
) -> ControllerEffect {
    let (x, y) = find_text_position(buffer, needle)
        .unwrap_or_else(|| panic!("expected {needle:?} in:\n{}", rendered_buffer_text(buffer)));
    handle_mouse_input(MouseInput::Down(Position::new(x + dx, y)), size, state)
}

fn spawn_transcript_items(call_id: &str, spawned_json: Value) -> Vec<SessionTranscriptItem> {
    let call = PendingToolCall::new(
        ToolCallId::new(call_id).expect("call id"),
        ToolName::new("spawn_subagents").expect("tool name"),
        ToolCallArguments::try_from(json!({
            "tasks": [{ "task": "nested work", "name": "worker" }]
        }))
        .expect("args"),
    );
    let result = ToolCallResult::new(
        ToolCallId::new(call_id).expect("call id"),
        ToolCallResultStatus::Succeeded,
        None,
    )
    .expect("valid tool result");
    let output = ToolOutput::text(spawned_json.to_string());
    vec![
        SessionTranscriptItem::ToolCall { call },
        SessionTranscriptItem::ToolResult {
            call_id: ToolCallId::new(call_id).expect("call id"),
            result,
            output: Some(output),
        },
    ]
}

fn assert_root_has_only_top_level_agent(state: &TuiState, expected_id: &str) {
    assert_eq!(state.subagents().len(), 1);
    assert_eq!(state.subagents()[0].agent_id, expected_id);
    for item in state.timeline() {
        if let TimelineItem::Subagent { agent_id, .. } = item {
            assert!(
                !agent_id.contains('.'),
                "dotted descendant {agent_id} must never insert an orphan TimelineItem::Subagent into Root"
            );
        }
    }
    let dock_counts = state.task_dock().counts(state.subagents());
    assert_eq!(dock_counts.subagents_total, 1);
    let dock_entries = state.task_dock().entries(state.subagents());
    assert_eq!(dock_entries.len(), 1);
}

#[test]
fn all_three_insertion_points_filter_dotted_descendants_and_roll_up_badges_onto_depth_one() {
    let mut state = test_state();

    // 1. Insertion point #1: `upsert_subagent`
    let mut root_agent = SubagentUpdate::new("agent-1", "task-1", SubagentPhase::Running, "lead");
    root_agent.display_name = Some("Domain Lead".to_owned());
    state.upsert_subagent(root_agent);

    state.upsert_subagent(SubagentUpdate::new(
        "agent-1.1",
        "task-1.1",
        SubagentPhase::Running,
        "child running",
    ));
    let mut failed_grandchild = SubagentUpdate::new(
        "agent-1.1.2",
        "task-1.1.2",
        SubagentPhase::Failed,
        "tool crashed",
    );
    failed_grandchild.diagnostic = Some("tool_failed: boom".to_owned());
    state.upsert_subagent(failed_grandchild);

    assert_root_has_only_top_level_agent(&state, "agent-1");
    let d1 = state.subagent_by_id("agent-1").expect("top-level agent-1");
    assert_eq!(d1.descendants.total, 2);
    assert_eq!(d1.descendants.active, 1);
    assert_eq!(d1.descendants.failed, 1);
    assert_eq!(
        d1.descendants.badge_label().as_deref(),
        Some("[+1 active · ! 1 failed]")
    );
    let rendered = render_to_text(&state, 110, 24);
    assert!(
        rendered.contains("[+1 active · ! 1 failed]") && rendered.contains("[1 agent]"),
        "Root timeline & status bar must show rolled-up badge without inflating agent count:\n{rendered}"
    );
    assert!(!rendered.contains("agent-1.1"), "{rendered}");

    // 2. Insertion point #2: `update_subagent_activity`
    state.update_subagent_activity(&[
        activity_snap(
            "agent-1.1",
            "task-1.1",
            1,
            SubagentActivityPhase::Completed,
            "finished",
            100,
        ),
        activity_snap(
            "agent-1.2",
            "task-1.2",
            1,
            SubagentActivityPhase::Blocked,
            "model_quota_exceeded: limit hit",
            110,
        ),
    ]);
    assert_root_has_only_top_level_agent(&state, "agent-1");
    let d1 = state.subagent_by_id("agent-1").expect("agent-1");
    assert_eq!(d1.descendants.active, 0);
    assert_eq!(d1.descendants.blocked, 1);
    assert_eq!(d1.descendants.quota_blocked, 1);
    assert_eq!(d1.descendants.failed, 1);
    assert_eq!(
        d1.descendants.badge_label().as_deref(),
        Some("[! quota · ! 1 failed]")
    );

    // 3. Insertion point #3: `apply_subagent_status_views` (both nested `children` AND flat dotted view)
    state.apply_subagent_status_views(&[
        status_view(json!({
            "agent_id": "agent-1",
            "task_id": "task-1",
            "display_name": "Domain Lead",
            "status": "blocked",
            "summary": "parent paused on quota",
            "result": null,
            "changed_paths": [],
            "diagnostics": { "code": "model_quota_exceeded", "message": "parent quota" },
            "active_children": 2,
            "children": [
                {
                    "agent_id": "agent-1.1",
                    "task_id": "task-1.1",
                    "status": "completed",
                    "summary": "done",
                    "result": null,
                    "changed_paths": [],
                    "diagnostics": null,
                    "children": [
                        {
                            "agent_id": "agent-1.1.2",
                            "task_id": "task-1.1.2",
                            "status": "completed",
                            "summary": "recovered",
                            "result": null,
                            "changed_paths": [],
                            "diagnostics": null
                        }
                    ]
                },
                {
                    "agent_id": "agent-1.2",
                    "task_id": "task-1.2",
                    "status": "blocked",
                    "summary": "quota hit",
                    "result": null,
                    "changed_paths": [],
                    "diagnostics": { "code": "model_quota_exceeded", "message": "exhausted" }
                },
                {
                    "agent_id": "agent-1.3",
                    "task_id": "task-1.3",
                    "role": "coder",
                    "model": "gpt-5",
                    "status": "running",
                    "summary": "healthy heterogeneous branch",
                    "result": null,
                    "changed_paths": [],
                    "diagnostics": null,
                    "active_children": 1,
                    "children": [
                        {
                            "agent_id": "agent-1.3.1",
                            "task_id": "task-1.3.1",
                            "role": "review",
                            "model": "claude-sonnet",
                            "status": "running",
                            "summary": "deep review running",
                            "result": null,
                            "changed_paths": [],
                            "diagnostics": null
                        }
                    ]
                }
            ]
        })),
        // Flat dotted status view passed directly must also be filtered & rolled up.
        status_view(json!({
            "agent_id": "agent-1.4",
            "task_id": "task-1.4",
            "status": "failed",
            "summary": "compile error",
            "result": null,
            "changed_paths": [],
            "diagnostics": { "code": "tool_failed", "message": "exit 1" }
        })),
    ]);

    assert_root_has_only_top_level_agent(&state, "agent-1");
    let d1 = state.subagent_by_id("agent-1").expect("agent-1");
    assert_eq!(d1.phase, SubagentPhase::Blocked);
    assert_eq!(d1.descendants.active, 2);
    assert_eq!(d1.descendants.blocked, 1);
    assert_eq!(d1.descendants.quota_blocked, 1);
    assert_eq!(d1.descendants.failed, 1);
    assert!(
        state.has_active_subagents(),
        "active heterogeneous descendants must keep Root's active-subagent tracking alive even when agent-1 is Blocked"
    );

    // Retained descendant metadata remains intact for drilldown inspection.
    let deep = state
        .subagent_entry_any("agent-1.3.1")
        .expect("deep descendant retained");
    assert_eq!(deep.role.as_deref(), Some("review"));
    assert_eq!(deep.model.as_deref(), Some("claude-sonnet"));
    let mid = state
        .subagent_entry_any("agent-1.3")
        .expect("mid descendant retained");
    assert_eq!(mid.descendants.active, 1);

    // Expanded Tasks dock reflects ONLY top-level agent-1 with its rolled-up badge.
    let filler = (0..35)
        .map(|i| format!("filler-line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    state.push_timeline_item(TimelineItem::Assistant { text: filler });
    state.task_dock_mut().toggle_expanded();
    let dock_text = render_to_text(&state, 120, 24);
    assert!(
        dock_text.contains("[+2 active · ! quota · ! 1 failed]"),
        "expanded Tasks dock must display rolled-up descendant badge:\n{dock_text}"
    );
    assert!(
        !dock_text.contains("agent-1.3"),
        "dotted descendants must not appear as flat rows in Tasks dock:\n{dock_text}"
    );
}

#[test]
fn takeover_nav_stack_drilldown_breadcrumbs_back_esc_steer_and_cancel() {
    let mut state = test_state();
    // Root SubagentCrew card with top-level agent-1.
    let crew_idx = state.timeline().len();
    state.push_timeline_item(TimelineItem::SubagentCrew(SubagentCrewView {
        agent_ids: vec!["agent-1".to_owned()],
        pending_labels: Vec::new(),
        notice: None,
        collapsed: false,
    }));
    state.bind_or_insert_crew_subagent(
        crew_idx,
        SubagentUpdate::new("agent-1", "task-1", SubagentPhase::Running, "coordinating"),
    );
    state.apply_subagent_status_views(&[status_view(json!({
        "agent_id": "agent-1",
        "task_id": "task-1",
        "status": "running",
        "summary": "waiting on nested workers",
        "result": null,
        "changed_paths": [],
        "diagnostics": null,
        "active_children": 2,
        "children": [
            {
                "agent_id": "agent-1.1",
                "task_id": "task-1.1",
                "status": "running",
                "summary": "delegating depth-3",
                "result": null,
                "changed_paths": [],
                "diagnostics": null,
                "active_children": 1,
                "children": [
                    {
                        "agent_id": "agent-1.1.2",
                        "task_id": "task-1.1.2",
                        "status": "running",
                        "summary": "editing parser",
                        "result": null,
                        "changed_paths": [],
                        "diagnostics": null
                    }
                ]
            }
        ]
    }))]);

    let size = Size::new(112, 30);
    let root_buf = render_to_buffer(&state, size.width, size.height);
    let root_text = rendered_buffer_text(&root_buf);
    assert!(
        root_text.contains("[+2 active]"),
        "Root SubagentCrew card must show rolled-up active descendant badge:\n{root_text}"
    );

    // Open Takeover on agent-1.
    assert_eq!(
        click_text(&root_buf, "agent-1", 0, size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-1"));

    // Load agent-1 transcript containing nested SubagentCrew spawning agent-1.1.
    let d1_transcript = spawn_transcript_items(
        "call-d1",
        json!({
            "spawned": [{
                "agent_id": "agent-1.1",
                "task_id": "task-1.1",
                "role": "coder",
                "status": "running"
            }],
            "rejected": []
        }),
    );
    state.load_subagent_inspect_transcript("agent-1", "coordinate domain", &d1_transcript);

    let d1_buf = render_to_buffer(&state, size.width, size.height);
    let d1_text = rendered_buffer_text(&d1_buf);
    assert!(
        d1_text.contains("Root › agent-1"),
        "depth-1 takeover must render breadcrumb:\n{d1_text}"
    );
    assert!(
        d1_text.contains("agent-1.1") && d1_text.contains("[+1 active]"),
        "agent-1 nested SubagentCrew must show agent-1.1 with its own rolled-up child badge:\n{d1_text}"
    );

    // Click nested child SubagentCrew row `agent-1.1` -> pushes onto nav_stack & emits RefreshSubagents!
    assert_eq!(
        click_text(&d1_buf, "agent-1.1", 0, size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-1.1"));
    let Overlay::SubagentInspect(view) = state.overlay().expect("overlay open") else {
        panic!("expected SubagentInspect");
    };
    assert_eq!(view.nav_stack().len(), 2);

    // Load agent-1.1 transcript containing nested SubagentCrew spawning agent-1.1.2.
    let d2_transcript = spawn_transcript_items(
        "call-d2",
        json!({
            "spawned": [{
                "agent_id": "agent-1.1.2",
                "task_id": "task-1.1.2",
                "role": "coder",
                "status": "running"
            }],
            "rejected": []
        }),
    );
    state.load_subagent_inspect_transcript("agent-1.1", "sub-domain", &d2_transcript);

    let d2_buf = render_to_buffer(&state, size.width, size.height);
    let d2_text = rendered_buffer_text(&d2_buf);
    for expected in [
        "[← Back]",
        "Root › agent-1 › agent-1.1",
        "depth 2",
        "Guide agent-1.1",
        "agent-1.1.2",
    ] {
        assert!(d2_text.contains(expected), "missing {expected}:\n{d2_text}");
    }

    // Drill into depth-3 `agent-1.1.2`.
    assert_eq!(
        click_text(&d2_buf, "agent-1.1.2", 0, size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(
        state.inspected_subagent_id().as_deref(),
        Some("agent-1.1.2")
    );
    let d3_buf = render_to_buffer(&state, size.width, size.height);
    let d3_text = rendered_buffer_text(&d3_buf);
    assert!(
        d3_text.contains("Root › agent-1 › agent-1.1 › agent-1.1.2"),
        "{d3_text}"
    );

    // Enter steer at depth 3 routes to `agent-1.1.2`.
    for ch in "check edge cases".chars() {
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
            agent_id: "agent-1.1.2".to_owned(),
            message: "check edge cases".to_owned(),
        }
    );

    // Ctrl+C with empty input at depth 3 cancels `agent-1.1.2`.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut state
        ),
        ControllerEffect::CancelSubagent("agent-1.1.2".to_owned())
    );

    // Esc at depth 3 pops to depth 2 (stays open!) and emits RefreshSubagents.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-1.1"));

    // Clicking `[← Back]` in the breadcrumb header pops to depth 1 and emits RefreshSubagents.
    let d2_again = render_to_buffer(&state, size.width, size.height);
    assert_eq!(
        click_text(&d2_again, "[← Back]", 1, size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-1"));

    // Drill back to depth 3 and jump directly to `agent-1` via breadcrumb click.
    state.drill_into_subagent_inspect("agent-1.1");
    state.drill_into_subagent_inspect("agent-1.1.2");
    let d3_jump = render_to_buffer(&state, size.width, size.height);
    let (bc_x, bc_y) = find_text_position(&d3_jump, "Root › agent-1 › ").expect("breadcrumb row");
    let agent1_offset = "Root › ".chars().count() as u16;
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(bc_x + agent1_offset + 1, bc_y)),
            size,
            &mut state
        ),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-1"));

    // Final Esc at depth 1 empties nav_stack and closes overlay with ControllerEffect::None.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    assert!(state.overlay().is_none());
}

#[test]
fn in_flight_spawn_subagents_attaches_running_descendant_to_pending_crew_card() {
    let mut state = test_state();
    state.apply_subagent_status_views(&[status_view(json!({
        "agent_id": "agent-1",
        "task_id": "task-1",
        "status": "running",
        "summary": "waiting for child",
        "result": null,
        "changed_paths": [],
        "diagnostics": null,
        "active_children": 1,
        "children": [{
            "agent_id": "agent-1.1",
            "task_id": "task-1.1",
            "status": "running",
            "summary": "actively editing",
            "result": null,
            "changed_paths": [],
            "diagnostics": null
        }]
    }))]);
    state.open_subagent_inspect(Some("agent-1"));

    // Transcript has only the started `spawn_subagents` ToolCall (no ToolResult yet because `wait: "all"`).
    let pending_call = PendingToolCall::new(
        ToolCallId::new("call-wait-all").expect("call id"),
        ToolName::new("spawn_subagents").expect("tool name"),
        ToolCallArguments::try_from(json!({
            "tasks": [{ "task": "subtask", "name": "worker" }],
            "wait": "all"
        }))
        .expect("args"),
    );
    state.load_subagent_inspect_transcript(
        "agent-1",
        "lead",
        &[SessionTranscriptItem::ToolCall { call: pending_call }],
    );

    let size = Size::new(110, 28);
    let buf = render_to_buffer(&state, size.width, size.height);
    let text = rendered_buffer_text(&buf);
    assert!(
        text.contains("agent-1.1") && text.contains("actively editing"),
        "in-flight child must attach to pending SubagentCrew card:\n{text}"
    );
    assert_eq!(
        click_text(&buf, "agent-1.1", 0, size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-1.1"));
}

#[test]
fn projector_never_attaches_dotted_descendant_to_root_crew_card() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();
    let source = merry::events::RuntimeEventSource::new(
        merry::events::SessionId::new("root-sess").expect("session id"),
        1,
    );
    let spawn_call = PendingToolCall::new(
        ToolCallId::new("call-root").expect("call id"),
        ToolName::new("spawn_subagents").expect("tool name"),
        ToolCallArguments::try_from(json!({
            "tasks": [{ "task": "top", "name": "lead" }]
        }))
        .expect("args"),
    );
    projector.apply(
        merry::events::RuntimeEvent::ToolCallStarted {
            call: spawn_call,
            source: source.clone(),
        },
        &mut state,
    );
    projector.apply(
        merry::events::RuntimeEvent::SubagentSpawned {
            agent_id: SubagentId::new("agent-1").expect("id"),
            task_id: SubagentTaskId::new("task-1").expect("task"),
            task_anchor: "top".to_owned(),
            display_name: Some("Lead".to_owned()),
            role: Some("coder".to_owned()),
            source: source.clone(),
        },
        &mut state,
    );
    // Even if a dotted event hits Root's projector, it must roll up onto agent-1 and never attach to Root's crew.
    projector.apply(
        merry::events::RuntimeEvent::SubagentSpawned {
            agent_id: SubagentId::new("agent-1.1").expect("id"),
            task_id: SubagentTaskId::new("task-1.1").expect("task"),
            task_anchor: "nested".to_owned(),
            display_name: None,
            role: Some("coder".to_owned()),
            source,
        },
        &mut state,
    );

    assert_root_has_only_top_level_agent(&state, "agent-1");
    let TimelineItem::SubagentCrew(crew) = &state.timeline()[0] else {
        panic!("expected SubagentCrew");
    };
    assert_eq!(crew.agent_ids, vec!["agent-1".to_owned()]);
    assert_eq!(
        state.subagent_by_id("agent-1").unwrap().descendants.active,
        1
    );
}
