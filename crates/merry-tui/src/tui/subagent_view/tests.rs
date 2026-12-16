//! Unit tests for subagent timeline cards and fullscreen takeover drill-in.

use crate::tui::{
    controller::{
        ControllerEffect, handle_key_event, handle_mouse_input, handle_mouse_scroll_down,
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
    SubagentId, SubagentTaskId,
};
use ratatui::layout::{Position, Size};

fn source() -> RuntimeEventSource {
    RuntimeEventSource::new(SessionId::new("test-session").expect("session id"), 1)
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

#[test]
fn subagent_card_and_status_chip_open_fullscreen_takeover_and_switch_agents() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    let agent_a = SubagentId::new("agent-alpha").expect("agent id");
    let task_a = SubagentTaskId::new("task-1").expect("task id");
    let agent_b = SubagentId::new("agent-beta").expect("agent id");
    let task_b = SubagentTaskId::new("task-2").expect("task id");

    projector.apply(
        RuntimeEvent::SubagentStarted {
            agent_id: agent_a.clone(),
            task_id: task_a.clone(),
            source: source(),
        },
        &mut state,
    );
    state.update_subagent_activity(&[SubagentActivitySnapshot {
        subagent_id: agent_a.clone(),
        task_id: task_a.clone(),
        run_epoch: 1,
        phase: SubagentActivityPhase::Running,
        summary: "Inspecting layout engine".to_owned(),
        updated_at_ms: 100,
    }]);
    projector.apply(
        RuntimeEvent::SubagentCompleted {
            agent_id: agent_b.clone(),
            task_id: task_b.clone(),
            summary: "Audit finished".to_owned(),
            output_paths: vec!["report.md".to_owned()],
            changed_paths: vec!["src/lib.rs".to_owned()],
            usage: None,
            source: source(),
        },
        &mut state,
    );

    let size = Size::new(100, 26);
    let buffer = render_to_buffer(&state, size.width, size.height);
    let text = rendered_buffer_text(&buffer);
    assert!(text.contains("agent-alpha"), "{text}");
    assert!(text.contains("[Inspect ▸]"), "{text}");
    assert!(text.contains("[2 agents]"), "{text}");

    let (ax, ay) = find_text_position(&buffer, "Subagent agent-alpha").expect("subagent card");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(ax, ay)), size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert!(matches!(state.overlay(), Some(Overlay::SubagentInspect(_))));

    let takeover = render_to_buffer(&state, size.width, size.height);
    let takeover_text = rendered_buffer_text(&takeover);
    assert!(
        takeover_text.contains("Subagent · agent-alpha"),
        "{takeover_text}"
    );
    assert!(
        takeover_text.contains("Inspecting layout engine"),
        "{takeover_text}"
    );
    assert!(takeover_text.contains("AGENTS"), "{takeover_text}");
    assert!(
        takeover_text.contains("Guide agent-alpha"),
        "{takeover_text}"
    );
    assert!(takeover_text.contains("[Stop agent]"), "{takeover_text}");

    let (stop_x, stop_y) = find_text_position(&takeover, "[Stop agent]").expect("stop button");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(stop_x + 1, stop_y)),
            size,
            &mut state
        ),
        ControllerEffect::CancelSubagent("agent-alpha".to_owned())
    );

    let (bx, by) = find_text_position(&takeover, "agent-beta").expect("agent-beta in rail");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(bx, by)), size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    let beta_text = render_to_text(&state, size.width, size.height);
    assert!(beta_text.contains("Subagent · agent-beta"), "{beta_text}");
    assert!(beta_text.contains("src/lib.rs"), "{beta_text}");
    assert!(beta_text.contains("report.md"), "{beta_text}");
    assert!(
        beta_text.contains("Follow up with agent-beta"),
        "{beta_text}"
    );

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
    let after_send = render_to_text(&state, size.width, size.height);
    assert!(after_send.contains("check tests too"), "{after_send}");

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
    let (chip_x, chip_y) = find_text_position(&parent, "[2 agents]").expect("agents chip");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(chip_x + 1, chip_y)),
            size,
            &mut state,
        ),
        ControllerEffect::RefreshSubagents
    );
    assert!(matches!(state.overlay(), Some(Overlay::SubagentInspect(_))));
}

#[test]
fn subagent_display_name_renders_across_task_dock_timeline_and_takeover_while_routing_by_id() {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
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
            agent_id: agent_id.clone(),
            task_id: task_id.clone(),
            source: source(),
        },
        &mut state,
    );

    let size = Size::new(110, 26);
    // Collapsed dock preview + timeline card show display_name instead of raw agent-1.
    let collapsed = render_to_text(&state, size.width, size.height);
    assert!(collapsed.contains("Layout Audit: running"), "{collapsed}");
    assert!(collapsed.contains("Subagent Layout Audit"), "{collapsed}");

    // Expanded Tasks dock shows display_name and routes clicks by agent_id.
    state.task_dock_mut().toggle_expanded();
    let expanded_buf = render_to_buffer(&state, size.width, size.height);
    let expanded = rendered_buffer_text(&expanded_buf);
    assert!(expanded.contains("Layout Audit"), "{expanded}");

    let (dx, dy) = find_text_position(&expanded_buf, "Layout Audit").expect("dock row");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(dx, dy)), size, &mut state),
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
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let agent_id = SubagentId::new("agent-wake").expect("agent id");
    let task_id = SubagentTaskId::new("task-wake").expect("task id");

    state.update_subagent_activity(&[SubagentActivitySnapshot {
        subagent_id: agent_id.clone(),
        task_id: task_id.clone(),
        run_epoch: 1,
        phase: SubagentActivityPhase::Running,
        summary: "epoch-1 step".to_owned(),
        updated_at_ms: 100,
    }]);
    state.update_subagent_activity(&[SubagentActivitySnapshot {
        subagent_id: agent_id.clone(),
        task_id: task_id.clone(),
        run_epoch: 1,
        phase: SubagentActivityPhase::Completed,
        summary: "epoch-1 done".to_owned(),
        updated_at_ms: 200,
    }]);

    // Wake epoch 2 resets activity log and advances epoch.
    state.update_subagent_activity(&[SubagentActivitySnapshot {
        subagent_id: agent_id.clone(),
        task_id: task_id.clone(),
        run_epoch: 2,
        phase: SubagentActivityPhase::Starting,
        summary: "epoch-2 starting".to_owned(),
        updated_at_ms: 250,
    }]);
    // Stale epoch 1 snapshot must be ignored.
    state.update_subagent_activity(&[SubagentActivitySnapshot {
        subagent_id: agent_id.clone(),
        task_id,
        run_epoch: 1,
        phase: SubagentActivityPhase::Failed,
        summary: "stale epoch-1 failure".to_owned(),
        updated_at_ms: 999,
    }]);

    let entry = state.subagent_by_id("agent-wake").expect("entry exists");
    assert_eq!(entry.run_epoch, 2);
    assert_eq!(entry.summary, "epoch-2 starting");
    assert_eq!(entry.activity_log.len(), 1);
    assert_eq!(entry.activity_log[0].summary, "epoch-2 starting");
}

#[test]
fn subagent_view_clears_restored_status_conclusion_and_diagnostic_on_wake_snapshot() {
    use merry::events::SubagentStatusView;

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let agent_id = SubagentId::new("agent-restored").expect("agent id");
    let task_id = SubagentTaskId::new("task-restored").expect("task id");

    let view: SubagentStatusView = serde_json::from_value(serde_json::json!({
        "agent_id": agent_id.as_str(),
        "task_id": task_id.as_str(),
        "status": "completed",
        "summary": "Old completed run",
        "result": { "conclusion": "Stale conclusion from epoch 1" },
        "output_paths": [],
        "changed_paths": [],
        "diagnostics": { "code": "subagent_timeout", "message": "old timeout diagnostic" }
    }))
    .expect("valid status view");

    // Restoring from status view leaves entry.run_epoch == 0 with terminal phase + old conclusion/diagnostic.
    state.apply_subagent_status_views(&[view]);
    let before = state
        .subagent_by_id("agent-restored")
        .expect("restored entry");
    assert_eq!(before.run_epoch, 0);
    assert!(before.conclusion.is_some());
    assert!(before.diagnostic.is_some());

    // Waking with run_epoch = 2 must clear stale conclusion, diagnostic, and previous activity log.
    state.update_subagent_activity(&[SubagentActivitySnapshot {
        subagent_id: agent_id,
        task_id,
        run_epoch: 2,
        phase: SubagentActivityPhase::Starting,
        summary: "starting wake run".to_owned(),
        updated_at_ms: 500,
    }]);

    let after = state.subagent_by_id("agent-restored").expect("woken entry");
    assert_eq!(after.run_epoch, 2);
    assert_eq!(after.conclusion, None);
    assert_eq!(after.diagnostic, None);
    assert_eq!(after.activity_log.len(), 1);
    assert_eq!(after.activity_log[0].summary, "starting wake run");
}

#[test]
fn subagent_view_renders_pure_json_structured_output_and_clears_stale_result_when_active() {
    use merry::events::SubagentStatusView;

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let pure_json_view: SubagentStatusView = serde_json::from_value(serde_json::json!({
        "agent_id": "agent-json",
        "task_id": "task-json",
        "status": "completed",
        "summary": "child completed",
        "result": {
            "conclusion": "",
            "structured_output": { "verdict": "approved", "count": 3 }
        },
        "output_paths": [],
        "changed_paths": [],
        "diagnostics": null
    }))
    .expect("valid pure-json status view");

    state.apply_subagent_status_views(&[pure_json_view]);
    let entry = state.subagent_by_id("agent-json").expect("entry exists");
    let conclusion = entry
        .conclusion
        .as_deref()
        .expect("structured output must populate rendered conclusion");
    assert!(
        conclusion.contains("\"verdict\": \"approved\""),
        "{conclusion}"
    );
    assert!(conclusion.contains("\"count\": 3"), "{conclusion}");

    let mut fallback = TuiState::new(
        "/repo".into(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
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
    let mixed_view: SubagentStatusView = serde_json::from_value(serde_json::json!({
        "agent_id": "agent-json",
        "task_id": "task-json",
        "status": "completed",
        "summary": "child completed",
        "result": {
            "conclusion": "Checked all files.",
            "structured_output": { "verdict": "approved", "count": 3 }
        },
        "output_paths": [],
        "changed_paths": [],
        "diagnostics": null
    }))
    .expect("valid mixed status view");
    state.apply_subagent_status_views(&[mixed_view]);
    let mixed = state
        .subagent_by_id("agent-json")
        .expect("entry exists")
        .conclusion
        .as_deref()
        .expect("mixed conclusion present");
    assert!(mixed.contains("Checked all files."), "{mixed}");
    assert!(mixed.contains("\"verdict\": \"approved\""), "{mixed}");

    // Transitioning back to Running via status view must clear stale conclusion & diagnostic.
    let woken_running_view: SubagentStatusView = serde_json::from_value(serde_json::json!({
        "agent_id": "agent-json",
        "task_id": "task-json",
        "status": "running",
        "summary": "handling follow-up",
        "result": null,
        "output_paths": [],
        "changed_paths": [],
        "diagnostics": null
    }))
    .expect("valid running status view");
    state.apply_subagent_status_views(&[woken_running_view]);
    let running = state.subagent_by_id("agent-json").expect("entry exists");
    assert_eq!(running.conclusion, None);
    assert_eq!(running.diagnostic, None);

    // Blocked(with diagnostic) -> Completed(diagnostics: None) clears stale diagnostic,
    // and Completed(with result) -> Completed(result: None) clears stale conclusion.
    let blocked_view: SubagentStatusView = serde_json::from_value(serde_json::json!({
        "agent_id": "agent-json",
        "task_id": "task-json",
        "status": "blocked",
        "summary": "blocked on missing output",
        "result": { "conclusion": "must be ignored on non-completed" },
        "output_paths": [],
        "changed_paths": [],
        "diagnostics": { "code": "subagent_final_output_missing", "message": "missing tool call" }
    }))
    .expect("valid blocked view");
    state.apply_subagent_status_views(&[blocked_view]);
    let blocked = state.subagent_by_id("agent-json").expect("entry exists");
    assert_eq!(blocked.conclusion, None);
    assert!(blocked.diagnostic.is_some());

    let recovered_view: SubagentStatusView = serde_json::from_value(serde_json::json!({
        "agent_id": "agent-json",
        "task_id": "task-json",
        "status": "completed",
        "summary": "recovered",
        "result": { "conclusion": "Recovered output" },
        "output_paths": [],
        "changed_paths": [],
        "diagnostics": null
    }))
    .expect("valid recovered view");
    state.apply_subagent_status_views(&[recovered_view]);
    let recovered = state.subagent_by_id("agent-json").expect("entry exists");
    assert_eq!(recovered.diagnostic, None);
    assert_eq!(recovered.conclusion.as_deref(), Some("Recovered output"));

    let empty_completed_view: SubagentStatusView = serde_json::from_value(serde_json::json!({
        "agent_id": "agent-json",
        "task_id": "task-json",
        "status": "completed",
        "summary": "completed without result",
        "result": null,
        "output_paths": [],
        "changed_paths": [],
        "diagnostics": null
    }))
    .expect("valid empty completed view");
    state.apply_subagent_status_views(&[empty_completed_view]);
    assert_eq!(
        state
            .subagent_by_id("agent-json")
            .expect("entry exists")
            .conclusion,
        None
    );

    // Live upsert_subagent transitions must clear stale conclusion/diagnostic across phases.
    let make_update = |phase, diag: Option<&str>| crate::tui::state::SubagentUpdate {
        agent_id: "agent-json".to_owned(),
        task_id: "task-json".to_owned(),
        display_name: None,
        phase,
        summary: "live event".to_owned(),
        changed_paths: None,
        output_paths: None,
        diagnostic: diag.map(str::to_owned),
    };
    state.apply_subagent_status_views(&[serde_json::from_value(serde_json::json!({
        "agent_id": "agent-json",
        "task_id": "task-json",
        "status": "completed",
        "summary": "done",
        "result": { "conclusion": "Epoch 1 conclusion" },
        "output_paths": [],
        "changed_paths": [],
        "diagnostics": null
    }))
    .expect("completed view")]);
    state.upsert_subagent(make_update(super::SubagentPhase::Failed, Some("boom")));
    let failed = state.subagent_by_id("agent-json").expect("entry");
    assert_eq!(failed.conclusion, None);
    assert_eq!(failed.diagnostic.as_deref(), Some("boom"));

    state.upsert_subagent(make_update(super::SubagentPhase::Completed, None));
    assert_eq!(
        state
            .subagent_by_id("agent-json")
            .expect("entry")
            .diagnostic,
        None
    );

    state.upsert_subagent(make_update(super::SubagentPhase::Running, None));
    let active = state.subagent_by_id("agent-json").expect("entry");
    assert_eq!(active.conclusion, None);
    assert_eq!(active.diagnostic, None);
}
