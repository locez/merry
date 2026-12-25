use super::{
    find_text_position, pending_call_with_args, source,
    subagent_overhaul::{AgentSpec, spawn_crew},
    test_state,
};
use crate::tui::{
    projector::TuiProjector,
    render::{prepare_viewport, render_to_buffer, render_to_text},
    state::{SubagentCrewNotice, TimelineItem, TuiState},
    theme::SemanticColor,
};
use merry::events::{
    ErrorInfo, RuntimeEvent, SubagentActivityPhase, SubagentActivitySnapshot, SubagentId,
    SubagentTaskId, TOOL_CANCELLED_BY_USER_CODE, ToolCallId, ToolCallResult, ToolCallResultStatus,
    ToolOutput,
};
use ratatui::layout::Size;
use serde_json::json;

fn project_wait_result(
    projector: &mut TuiProjector,
    state: &mut TuiState,
    call_id: &str,
    result: ToolCallResult,
    output: Option<ToolOutput>,
) {
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(call_id, "wait_subagents", json!({ "mode": "all" })),
            source: source(),
        },
        state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result,
            output,
            source: source(),
        },
        state,
    );
}

#[test]
fn wait_subagents_timeout_and_steer_yield_render_calm_hint_and_auto_clear_on_settlement() {
    let mut state = test_state().with_animations(false);
    let mut projector = TuiProjector::default();

    spawn_crew(
        &mut projector,
        &mut state,
        &[
            ("agent-1", "explorer-1", "explore"),
            ("agent-2", "reviewer-2", "review"),
        ],
    );

    let llm_handoff = "Pending subagents were NOT cancelled and are still running in the background. Do not spawn them again; wait or rely on automatic completion notification.";
    project_wait_result(
        &mut projector,
        &mut state,
        "wait-timeout",
        ToolCallResult::succeeded(ToolCallId::new("wait-timeout").unwrap()),
        Some(ToolOutput::Text {
            text: json!({
                "terminal": false,
                "timed_out": true,
                "agents": [],
                "pending_agent_ids": ["agent-1", "agent-2"],
                "handoff_note": llm_handoff
            })
            .to_string(),
        }),
    );

    let TimelineItem::SubagentCrew(crew) = &state.timeline()[0] else {
        panic!("expected SubagentCrew");
    };
    assert_eq!(
        crew.notice,
        SubagentCrewNotice::info("Continuing in background (2 running)")
    );

    let size = Size::new(110, 24);
    prepare_viewport(&mut state, size);
    let buf = render_to_buffer(&state, size.width, size.height);
    let text = render_to_text(&state, size.width, size.height);
    assert!(
        text.contains("Continuing in background (2 running)"),
        "{text}"
    );
    assert!(!text.contains("Do not spawn them again"), "{text}");
    assert!(!text.contains("NOT cancelled"), "{text}");
    assert!(!text.contains("! Continuing"), "{text}");

    let muted_fg = state.theme().color(SemanticColor::Muted).expect("muted fg");
    let warning_fg = state
        .theme()
        .color(SemanticColor::Warning)
        .expect("warning fg");
    assert_ne!(muted_fg, warning_fg);
    let (nx, ny) =
        find_text_position(&buf, "Continuing in background (2 running)").expect("crew notice row");
    assert_eq!(
        buf[(nx, ny)].fg,
        muted_fg,
        "background-wait hint must use calm muted color, not warning yellow"
    );

    // Yielding for steering updates the transient hint without leaking raw LLM handoff text.
    project_wait_result(
        &mut projector,
        &mut state,
        "wait-steer",
        ToolCallResult::succeeded(ToolCallId::new("wait-steer").unwrap()),
        Some(ToolOutput::Text {
            text: json!({
                "terminal": false,
                "timed_out": false,
                "yielded_for_steer": true,
                "agents": [],
                "pending_agent_ids": ["agent-2"],
                "handoff_note": "Wait yielded early for a steering message. Pending subagents were NOT cancelled and are still running in the background."
            })
            .to_string(),
        }),
    );
    let TimelineItem::SubagentCrew(crew) = &state.timeline()[0] else {
        panic!("expected SubagentCrew");
    };
    assert_eq!(
        crew.notice,
        SubagentCrewNotice::info("Wait yielded for steering (1 running)")
    );
    assert!(
        !render_to_text(&state, size.width, size.height).contains("NOT cancelled"),
        "steer yield must not leak LLM handoff_note"
    );

    // Completing only one agent keeps the transient hint alive while agent-2 is still running.
    projector.apply(
        RuntimeEvent::SubagentCompleted {
            agent_id: SubagentId::new("agent-1").unwrap(),
            task_id: SubagentTaskId::new("task-agent-1").unwrap(),
            summary: "done".to_owned(),
            changed_paths: Vec::new(),
            usage: None,
            source: source(),
        },
        &mut state,
    );
    let TimelineItem::SubagentCrew(crew) = &state.timeline()[0] else {
        panic!("expected SubagentCrew");
    };
    assert!(crew.has_transient_notice());

    // Once the last agent in the crew settles, the transient hint auto-clears and refreshes layout.
    let version_before = state.timeline_item_version(0);
    state.apply_subagent_status_views(&[AgentSpec::new(
        "agent-2",
        "reviewer-2",
        "review",
        "completed",
    )
    .build()]);
    let TimelineItem::SubagentCrew(crew) = &state.timeline()[0] else {
        panic!("expected SubagentCrew");
    };
    assert_eq!(crew.notice, None);
    assert!(state.timeline_item_version(0) > version_before);
    prepare_viewport(&mut state, size);
    let settled_text = render_to_text(&state, size.width, size.height);
    let crew_card_rows: Vec<&str> = settled_text
        .lines()
        .skip_while(|line| !line.trim_start().starts_with('╭'))
        .take_while(|line| !line.trim_start().starts_with('╰'))
        .collect();
    assert_eq!(
        crew_card_rows.len(),
        3,
        "settled 2-agent crew card should have header + 2 agent rows (no notice row):\n{settled_text}"
    );
    assert!(
        !crew_card_rows.iter().any(|line| {
            line.contains("Wait yielded for steering") || line.contains("Continuing in background")
        }),
        "settled crew card must drop transient background-wait hint:\n{settled_text}"
    );

    // A late timed-out wait result against an already-settled crew never re-attaches a stale hint.
    project_wait_result(
        &mut projector,
        &mut state,
        "wait-late",
        ToolCallResult::succeeded(ToolCallId::new("wait-late").unwrap()),
        Some(ToolOutput::Text {
            text: json!({
                "terminal": false,
                "timed_out": true,
                "pending_agent_ids": ["agent-2"],
                "handoff_note": llm_handoff
            })
            .to_string(),
        }),
    );
    let TimelineItem::SubagentCrew(crew) = &state.timeline()[0] else {
        panic!("expected SubagentCrew");
    };
    assert_eq!(crew.notice, None);
}

#[test]
fn real_crew_warnings_keep_warning_style_and_persist_after_settlement() {
    let mut state = test_state().with_animations(false);
    let mut projector = TuiProjector::default();
    let warning_fg = state
        .theme()
        .color(SemanticColor::Warning)
        .expect("warning fg");

    // 1. Rejected spawn warning stays yellow `! ` even after timeout wait and full settlement.
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "spawn-partial",
                "spawn_subagents",
                json!({ "tasks": [{ "task": "a", "name": "alpha" }, { "task": "b", "name": "beta" }] }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("spawn-partial").unwrap()),
            output: Some(ToolOutput::Text {
                text: json!({
                    "spawned": [{
                        "agent_id": "agent-1",
                        "task_id": "task-agent-1",
                        "display_name": "alpha",
                        "role": "explore",
                        "status": "running"
                    }],
                    "rejected": [{ "task_index": 1, "reason": "max concurrency reached" }]
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    // Transient timeout wait must never overwrite a real warning notice.
    project_wait_result(
        &mut projector,
        &mut state,
        "wait-after-reject",
        ToolCallResult::succeeded(ToolCallId::new("wait-after-reject").unwrap()),
        Some(ToolOutput::Text {
            text: json!({ "timed_out": true, "pending_agent_ids": ["agent-1"] }).to_string(),
        }),
    );
    // Settling agent-1 preserves the rejected-spawn warning.
    projector.apply(
        RuntimeEvent::SubagentCompleted {
            agent_id: SubagentId::new("agent-1").unwrap(),
            task_id: SubagentTaskId::new("task-agent-1").unwrap(),
            summary: "done".to_owned(),
            changed_paths: Vec::new(),
            usage: None,
            source: source(),
        },
        &mut state,
    );
    let TimelineItem::SubagentCrew(crew) = &state.timeline()[0] else {
        panic!("expected SubagentCrew");
    };
    assert_eq!(
        crew.notice,
        SubagentCrewNotice::warning("1 rejected: max concurrency reached")
    );
    let buf = render_to_buffer(&state, 110, 24);
    let (wx, wy) = find_text_position(&buf, "! 1 rejected: max concurrency reached")
        .expect("warning text after settlement");
    assert_eq!(buf[(wx, wy)].fg, warning_fg);

    // 2. User-cancelled wait renders warning `! ` and persists after agent settles via activity.
    let mut state2 = test_state().with_animations(false);
    let mut projector2 = TuiProjector::default();
    spawn_crew(
        &mut projector2,
        &mut state2,
        &[("agent-9", "worker-9", "coder")],
    );
    project_wait_result(
        &mut projector2,
        &mut state2,
        "wait-cancel",
        ToolCallResult::new(
            ToolCallId::new("wait-cancel").unwrap(),
            ToolCallResultStatus::Failed,
            Some(ErrorInfo::new(TOOL_CANCELLED_BY_USER_CODE, "cancelled by user").unwrap()),
        )
        .unwrap(),
        None,
    );
    state2.update_subagent_activity(&[SubagentActivitySnapshot {
        subagent_id: SubagentId::new("agent-9").unwrap(),
        task_id: SubagentTaskId::new("task-agent-9").unwrap(),
        run_epoch: 1,
        phase: SubagentActivityPhase::Completed,
        summary: "done".to_owned(),
        updated_at_ms: 200,
    }]);
    let TimelineItem::SubagentCrew(crew2) = &state2.timeline()[0] else {
        panic!("expected SubagentCrew");
    };
    assert_eq!(
        crew2.notice,
        SubagentCrewNotice::warning("wait cancelled by user")
    );
    let buf2 = render_to_buffer(&state2, 110, 24);
    let (cx, cy) =
        find_text_position(&buf2, "! wait cancelled by user").expect("cancelled wait warning");
    assert_eq!(buf2[(cx, cy)].fg, warning_fg);
}
