use super::{find_text_position, pending_call_with_args, source, test_state};
use crate::tui::{
    controller::{ControllerEffect, handle_key_event, handle_mouse_input},
    overlay::Overlay,
    projector::TuiProjector,
    render::{
        prepare_viewport, render_to_buffer, render_to_text, timeline_task_dock_rect,
        timeline_text_area,
    },
    state::{TimelineItem, TuiState},
    subagent_view::SubagentPhase,
    text_interaction::MouseInput,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::events::{
    ContextWindowSource, ModelOutputRate, ModelUsage, OutputTokenSource, RuntimeEvent,
    SessionTranscriptItem, SessionUsage, SubagentActivityPhase, SubagentActivitySnapshot,
    SubagentId, SubagentStatusView, SubagentTaskId, ToolCallId, ToolCallResult, ToolOutput,
    UsageContextWindow,
};
use ratatui::layout::{Position, Size};
use serde_json::{Value, json};

pub(super) struct AgentSpec<'a> {
    id: &'a str,
    name: &'a str,
    role: &'a str,
    status: &'a str,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    window: Option<u64>,
    turns: u32,
    tools: u32,
    elapsed_ms: u64,
    input_tokens: u64,
    output_rate: Option<ModelOutputRate>,
}

impl<'a> AgentSpec<'a> {
    pub(super) fn new(id: &'a str, name: &'a str, role: &'a str, status: &'a str) -> Self {
        Self {
            id,
            name,
            role,
            status,
            model: Some("claude-haiku-4.5"),
            effort: None,
            window: Some(200_000),
            turns: 1,
            tools: 3,
            elapsed_ms: 5_000,
            input_tokens: 5_000,
            output_rate: None,
        }
    }

    fn output_rate(mut self, output_tokens: u64, elapsed_ms: u64) -> Self {
        self.output_rate = Some(ModelOutputRate::new(
            output_tokens,
            std::time::Duration::from_millis(elapsed_ms),
            OutputTokenSource::ProviderUsage,
        ));
        self
    }

    fn model(mut self, model: &'a str, effort: Option<&'a str>, window: Option<u64>) -> Self {
        self.model = Some(model);
        self.effort = effort;
        self.window = window;
        self
    }

    fn stats(mut self, turns: u32, tools: u32, elapsed_ms: u64, input_tokens: u64) -> Self {
        self.turns = turns;
        self.tools = tools;
        self.elapsed_ms = elapsed_ms;
        self.input_tokens = input_tokens;
        self
    }

    pub(super) fn build(self) -> SubagentStatusView {
        let mut payload = json!({
            "agent_id": self.id,
            "task_id": format!("task-{}", self.id),
            "display_name": self.name,
            "role": self.role,
            "status": self.status,
            "summary": self.status,
            "result": if self.status == "completed" {
                json!({ "conclusion": format!("{} finished cleanly", self.name) })
            } else {
                Value::Null
            },
            "changed_paths": [],
            "diagnostics": Value::Null,
            "turns_used": self.turns,
            "tool_calls": self.tools,
            "elapsed_ms": self.elapsed_ms,
            "usage": {
                "input_tokens": self.input_tokens,
                "output_tokens": 500,
                "total_tokens": self.input_tokens + 500
            },
        });
        if let Some(m) = self.model {
            payload["model"] = json!(m);
        }
        if let Some(e) = self.effort {
            payload["reasoning_effort"] = json!(e);
        }
        if let Some(w) = self.window {
            payload["context_window_tokens"] = json!(w);
        }
        if let Some(rate) = self.output_rate {
            payload["last_output_rate"] = serde_json::to_value(rate).expect("rate json");
        }
        serde_json::from_value(payload).expect("valid status view")
    }
}

fn activity(agent_id: &str, summary: &str, ts: u64) -> SubagentActivitySnapshot {
    SubagentActivitySnapshot {
        subagent_id: SubagentId::new(agent_id).unwrap(),
        task_id: SubagentTaskId::new(&format!("task-{agent_id}")).unwrap(),
        run_epoch: 1,
        phase: SubagentActivityPhase::Running,
        summary: summary.to_owned(),
        updated_at_ms: ts,
    }
}

fn filler_lines(prefix: &str, count: usize) -> String {
    (0..count)
        .map(|i| format!("{prefix}-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn spawn_crew(
    projector: &mut TuiProjector,
    state: &mut TuiState,
    agents: &[(&str, &str, &str)],
) {
    let tasks: Vec<Value> = agents
        .iter()
        .map(|(_, name, role)| json!({ "task": format!("work on {name}"), "display_name": name, "role": role }))
        .collect();
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args("spawn-1", "spawn_subagents", json!({ "tasks": tasks })),
            source: source(),
        },
        state,
    );
    let spawned: Vec<Value> = agents
        .iter()
        .map(|(id, name, role)| {
            json!({
                "agent_id": id,
                "task_id": format!("task-{id}"),
                "display_name": name,
                "role": role,
                "status": "running"
            })
        })
        .collect();
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("spawn-1").unwrap()),
            output: Some(ToolOutput::Text {
                text: json!({ "spawned": spawned, "rejected": [] }).to_string(),
            }),
            source: source(),
        },
        state,
    );
}

#[test]
fn main_crew_card_shows_human_readable_progress_and_absorbs_normal_wait() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    spawn_crew(
        &mut projector,
        &mut state,
        &[
            ("agent-1", "explorer-1", "explore"),
            ("agent-2", "reviewer-2", "review"),
        ],
    );
    state.apply_subagent_status_views(&[
        AgentSpec::new("agent-1", "explorer-1", "explore", "running")
            .model("claude-haiku-4.5", Some("medium"), Some(200_000))
            .stats(4, 11, 18_400, 14_200)
            .build(),
        AgentSpec::new("agent-2", "reviewer-2", "review", "running")
            .model("claude-sonnet-4.5", None, Some(200_000))
            .stats(2, 6, 12_000, 8_000)
            .build(),
    ]);
    state.update_subagent_activity(&[
        activity("agent-1", "tool: read_file …/src/tui/modal_frame.rs", 100),
        activity("agent-2", "batch: 3 tools", 110),
    ]);

    // Normal wait_subagents is silently absorbed (no extra timeline row).
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args("wait-ok", "wait_subagents", json!({ "mode": "all" })),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("wait-ok").unwrap()),
            output: Some(ToolOutput::Text {
                text: json!({ "timed_out": false, "agents": [] }).to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    assert_eq!(state.timeline().len(), 1);

    let size = Size::new(110, 24);
    let buf = render_to_buffer(&state, size.width, size.height);
    let text = render_to_text(&state, size.width, size.height);
    for expected in [
        "2 Subagents · 2 running",
        "explorer-1",
        "haiku-4.5",
        "Reading modal_frame.rs",
        "11 tools",
        "3 parallel tools",
        "[Open▸]",
    ] {
        assert!(text.contains(expected), "{text}");
    }

    // Clicking an agent row inside the Crew Card opens Takeover for that agent.
    let (x, y) = find_text_position(&buf, "reviewer-2").expect("reviewer row");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(x, y)), size, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-2"));
    state.close_overlay();

    // Timeout wait_subagents surfaces an explicit notice.
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args("wait-to", "wait_subagents", json!({ "mode": "all" })),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("wait-to").unwrap()),
            output: Some(ToolOutput::Text {
                text: json!({ "timed_out": true, "pending_agent_ids": ["agent-1"] }).to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    assert!(render_to_text(&state, 110, 24).contains("Subagents still running"));
}

#[test]
fn spawn_wait_all_preserves_completed_phase_and_concurrent_spawns_never_duplicate_agents() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    // Real runtime sequence for `spawn_subagents(wait="all")`:
    // ToolCallStarted -> SubagentSpawned -> SubagentCompleted -> ToolCallFinished(status="running").
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "sp-wait-all",
                "spawn_subagents",
                json!({ "tasks": [{ "task": "audit", "display_name": "auditor" }], "wait": "all" }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::SubagentSpawned {
            agent_id: SubagentId::new("agent-fast").unwrap(),
            task_id: SubagentTaskId::new("task-fast").unwrap(),
            task_anchor: "audit".to_owned(),
            display_name: Some("auditor".to_owned()),
            role: Some("explore".to_owned()),
            source: source(),
        },
        &mut state,
    );
    state.apply_subagent_status_views(&[AgentSpec::new(
        "agent-fast",
        "auditor",
        "explore",
        "completed",
    )
    .build()]);
    assert_eq!(
        state.subagent_by_id("agent-fast").unwrap().phase,
        SubagentPhase::Completed
    );

    // ToolCallFinished arrives AFTER child completion with spawn-time status="running".
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("sp-wait-all").unwrap()),
            output: Some(ToolOutput::Text {
                text: json!({
                    "spawned": [{
                        "agent_id": "agent-fast",
                        "task_id": "task-fast",
                        "display_name": "auditor",
                        "role": "explore",
                        "status": "running"
                    }],
                    "rejected": []
                })
                .to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    let entry = state.subagent_by_id("agent-fast").expect("tracked");
    assert_eq!(
        entry.phase,
        SubagentPhase::Completed,
        "finish_spawn_subagents must never regress a completed subagent back to Running"
    );
    assert_eq!(
        entry.conclusion.as_deref(),
        Some("auditor finished cleanly"),
        "existing conclusion must survive finish_spawn_subagents"
    );

    // Concurrent dual `spawn_subagents` in one batch: even if SubagentSpawned transiently
    // attaches to the second crew card, finishing both calls deduplicates across cards.
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "sp-a",
                "spawn_subagents",
                json!({ "tasks": [{ "task": "a", "display_name": "alpha" }] }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "sp-b",
                "spawn_subagents",
                json!({ "tasks": [{ "task": "b", "display_name": "beta" }] }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::SubagentSpawned {
            agent_id: SubagentId::new("agent-a").unwrap(),
            task_id: SubagentTaskId::new("task-a").unwrap(),
            task_anchor: "a".to_owned(),
            display_name: Some("alpha".to_owned()),
            role: None,
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("sp-a").unwrap()),
            output: Some(ToolOutput::Text {
                text: json!({ "spawned": [{ "agent_id": "agent-a", "task_id": "task-a", "status": "running" }], "rejected": [] }).to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new("sp-b").unwrap()),
            output: Some(ToolOutput::Text {
                text: json!({ "spawned": [{ "agent_id": "agent-b", "task_id": "task-b", "status": "running" }], "rejected": [] }).to_string(),
            }),
            source: source(),
        },
        &mut state,
    );
    let TimelineItem::SubagentCrew(crew_a) = &state.timeline()[1] else {
        panic!("expected crew_a");
    };
    let TimelineItem::SubagentCrew(crew_b) = &state.timeline()[2] else {
        panic!("expected crew_b");
    };
    assert_eq!(crew_a.agent_ids, vec!["agent-a"]);
    assert_eq!(crew_b.agent_ids, vec!["agent-b"]);
}

#[test]
fn session_resume_binds_spawned_agents_in_place_without_duplicate_cards() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    projector.apply_transcript_item(
        SessionTranscriptItem::UserMessage {
            text: "Audit layout".to_owned(),
            images: Vec::new(),
        },
        &mut state,
    );
    projector.apply_transcript_item(
        SessionTranscriptItem::ToolCall {
            call: pending_call_with_args(
                "resume-spawn",
                "spawn_subagents",
                json!({ "tasks": [{ "task": "check layout", "display_name": "layout-bot" }] }),
            ),
        },
        &mut state,
    );
    projector.apply_transcript_item(
        SessionTranscriptItem::ToolResult {
            call_id: ToolCallId::new("resume-spawn").unwrap(),
            result: ToolCallResult::succeeded(ToolCallId::new("resume-spawn").unwrap()),
            output: Some(ToolOutput::Text {
                text: json!({
                    "spawned": [{
                        "agent_id": "agent-9",
                        "task_id": "task-9",
                        "display_name": "layout-bot",
                        "role": "explore",
                        "status": "completed"
                    }],
                    "rejected": []
                })
                .to_string(),
            }),
        },
        &mut state,
    );
    projector.apply_transcript_item(
        SessionTranscriptItem::AssistantText {
            text: "All done.".to_owned(),
        },
        &mut state,
    );

    let len_before = state.timeline().len();
    assert_eq!(len_before, 3);
    assert!(matches!(state.timeline()[1], TimelineItem::SubagentCrew(_)));

    state.apply_subagent_status_views(&[AgentSpec::new(
        "agent-9",
        "layout-bot",
        "explore",
        "completed",
    )
    .model("claude-haiku-4.5", Some("low"), Some(200_000))
    .stats(3, 7, 9_200, 6_000)
    .build()]);

    assert_eq!(
        state.timeline().len(),
        len_before,
        "apply_subagent_status_views must enrich in place without appending duplicate cards"
    );
    let entry = state.subagent_by_id("agent-9").expect("bound in place");
    assert_eq!(entry.timeline_index, Some(1));
    assert_eq!(entry.model.as_deref(), Some("claude-haiku-4.5"));
    assert_eq!(entry.context_window_tokens, Some(200_000));
    assert_eq!(entry.tool_calls, 7);
}

#[test]
fn completed_historical_crew_card_never_triggers_task_dock_when_scrolled_off_screen() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    state.push_timeline_item(TimelineItem::Assistant {
        text: filler_lines("above", 35),
    });
    spawn_crew(
        &mut projector,
        &mut state,
        &[("agent-done", "done-1", "explore")],
    );
    state.apply_subagent_status_views(&[AgentSpec::new(
        "agent-done",
        "done-1",
        "explore",
        "completed",
    )
    .build()]);
    state.push_timeline_item(TimelineItem::Assistant {
        text: filler_lines("below", 35),
    });

    let size = Size::new(100, 24);
    prepare_viewport(&mut state, size);
    assert!(!render_to_text(&state, size.width, size.height).contains("[Tasks "));

    state.scroll_timeline_up_by(usize::MAX);
    prepare_viewport(&mut state, size);
    assert!(!render_to_text(&state, size.width, size.height).contains("[Tasks "));
}

#[test]
fn two_sided_sticky_task_dock_boundary_sweep_has_zero_oscillation() {
    let mut state = test_state().with_animations(false);
    let mut projector = TuiProjector::default();

    state.push_timeline_item(TimelineItem::User {
        text: "Start task".to_owned(),
    });
    state.push_timeline_item(TimelineItem::Assistant {
        text: filler_lines("before", 28),
    });
    spawn_crew(
        &mut projector,
        &mut state,
        &[("agent-live", "worker-1", "coder")],
    );
    state.apply_subagent_status_views(&[AgentSpec::new(
        "agent-live",
        "worker-1",
        "coder",
        "running",
    )
    .model("claude-sonnet-4.5", None, Some(200_000))
    .build()]);
    state.push_timeline_item(TimelineItem::Assistant {
        text: filler_lines("after", 28),
    });

    let size = Size::new(100, 24);
    let rects = crate::tui::render::cockpit_rects(size, &state);
    let (region, profile) = (rects.timeline, rects.profile);

    state.scroll_timeline_up_by(usize::MAX);
    let (mut saw_below, mut saw_hidden, mut saw_above) = (false, false, false);
    let strip_spinners = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if ('\u{2800}'..='\u{28FF}').contains(&c) {
                    '◈'
                } else {
                    c
                }
            })
            .collect()
    };

    for _ in 0..75 {
        prepare_viewport(&mut state, size);
        let dock_1 = timeline_task_dock_rect(&state, region, profile);
        let body_1 = timeline_text_area(&state, region, profile);
        let frame_1 = render_to_text(&state, size.width, size.height);
        let dock_2 = timeline_task_dock_rect(&state, region, profile);
        let body_2 = timeline_text_area(&state, region, profile);
        let frame_2 = render_to_text(&state, size.width, size.height);
        assert_eq!(dock_1, dock_2, "TaskDock rect oscillated");
        assert_eq!(body_1, body_2, "Timeline body rect oscillated");
        assert_eq!(strip_spinners(&frame_1), strip_spinners(&frame_2));
        assert_eq!(frame_1.contains("[Tasks "), !dock_1.is_empty(), "{frame_1}");

        let dock_shown = !dock_1.is_empty();
        if dock_shown && !saw_hidden {
            saw_below = true;
        } else if !dock_shown {
            saw_hidden = true;
        } else if dock_shown && saw_hidden {
            saw_above = true;
        }
        state.scroll_timeline_down_by(1);
    }
    assert!(saw_below && saw_hidden && saw_above);
}

#[test]
fn tabbed_takeover_renders_accurate_context_usage_and_switches_tabs() {
    let mut state = test_state();
    state.apply_subagent_status_views(&[
        // Single-turn agent: entry.usage.input_tokens (14.2k) / 200k -> 7%.
        AgentSpec::new("agent-1", "explorer-1", "explore", "running")
            .model("claude-haiku-4.5", Some("medium"), Some(200_000))
            .stats(1, 3, 18_400, 14_200)
            .build(),
        // Multi-turn agent with no context window -> absolute cumulative total without fake %.
        AgentSpec::new("agent-2", "reviewer-2", "review", "running")
            .model("gpt-5-mini", None, None)
            .stats(2, 6, 12_000, 9_500)
            .build(),
        // Multi-turn completed background agent with persisted last_output_rate (100.0 tok/s)
        // must surface tok/s even if Takeover was never opened while running.
        AgentSpec::new("agent-3", "tests-3", "coder", "completed")
            .model("claude-sonnet-4.5", Some("high"), Some(200_000))
            .stats(5, 14, 24_000, 259_500)
            .output_rate(250, 2_500)
            .build(),
    ]);
    state.update_subagent_activity(&[activity(
        "agent-1",
        "tool: read_file crates/merry-tui/src/tui/modal_frame.rs",
        100,
    )]);
    state.open_subagent_inspect(Some("agent-1"));

    // 1. Desktop 120x38: wide two-pane AGENTS rail + vertical divider + single-turn input usage.
    let desktop = Size::new(120, 38);
    let desktop_buf = render_to_buffer(&state, desktop.width, desktop.height);
    let desktop_text = render_to_text(&state, desktop.width, desktop.height);
    for expected in [
        "AGENTS",
        "│",
        "explorer-1",
        "reviewer-2",
        "tests-3",
        "claude-haiku-4.5 (medium)",
        "14.2k / 200k (7%)",
        "18.4s",
        "role: explore · 1 turn · 3 tools · Now: Reading modal_frame.rs",
    ] {
        assert!(desktop_text.contains(expected), "{desktop_text}");
    }
    assert!(!desktop_text.contains("[Close]"), "{desktop_text}");

    // Live ModelOutputRateUpdated updates tok/s immediately; fresher 1Hz snapshot overrides stale
    // child_state rate (lag/reconnect safety) and persists across agent switches & reopen.
    state.apply_subagent_live_event(
        "agent-1",
        RuntimeEvent::ModelOutputRateUpdated {
            rate: Some(ModelOutputRate::new(
                180,
                std::time::Duration::from_secs(3),
                OutputTokenSource::ProviderUsage,
            )),
            source: source(),
        },
    );
    assert!(
        render_to_text(&state, desktop.width, desktop.height).contains("60.0 tok/s"),
        "live subagent output rate must render in telemetry header"
    );
    state.apply_subagent_status_views(&[AgentSpec::new(
        "agent-1",
        "explorer-1",
        "explore",
        "running",
    )
    .model("claude-haiku-4.5", Some("medium"), Some(200_000))
    .stats(1, 3, 18_400, 14_200)
    .output_rate(360, 3_000)
    .build()]);
    assert!(
        render_to_text(&state, desktop.width, desktop.height).contains("120.0 tok/s"),
        "fresher entry.output_rate must override stale child.output_rate after stream lag"
    );

    // 2. Live multi-turn child.usage() MUST use `last.input_tokens()` (50k / 200k = 25%),
    // never cumulative `total.total_tokens()` (260k -> bogus 100%).
    if let Some(Overlay::SubagentInspect(view)) = state.overlay_mut() {
        view.child_state_mut().set_usage(SessionUsage {
            last: ModelUsage::new(50_000, 1_200),
            total: ModelUsage::new(250_000, 10_000),
            context: Some(UsageContextWindow {
                effective_window_tokens: 200_000,
                resolved_model_window_tokens: 200_000,
                source: ContextWindowSource::ExplicitConfig,
            }),
            compaction: None,
            subagent_total: None,
        });
    }
    let live_multi_text = render_to_text(&state, desktop.width, desktop.height);
    assert!(
        live_multi_text.contains("50k / 200k (25%)"),
        "{live_multi_text}"
    );
    assert!(!live_multi_text.contains("(100%)"), "{live_multi_text}");

    // 3. Click tab 2 -> multi-turn without window shows `total 10k`.
    let (tab2_x, tab2_y) = find_text_position(&desktop_buf, "reviewer-2").expect("tab 2");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(tab2_x, tab2_y)),
            desktop,
            &mut state
        ),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-2"));
    let agent2_text = render_to_text(&state, desktop.width, desktop.height);
    assert!(agent2_text.contains("gpt-5-mini"), "{agent2_text}");
    assert!(agent2_text.contains("total 10k"), "{agent2_text}");

    // 4. Compact 48x38: automatically degrades to top horizontal tab bar without AGENTS rail;
    // with agent-2 selected, `‹` overflows left (-> agent-1), then `›` overflows right (-> agent-2).
    let compact = Size::new(48, 38);
    let compact_buf = render_to_buffer(&state, compact.width, compact.height);
    let compact_text = render_to_text(&state, compact.width, compact.height);
    assert!(!compact_text.contains("AGENTS"), "{compact_text}");
    let (lx, ly) = find_text_position(&compact_buf, "‹").expect("prev overflow arrow ‹");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(lx, ly)), compact, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-1"));
    assert!(
        render_to_text(&state, desktop.width, desktop.height).contains("120.0 tok/s"),
        "switching back to agent-1 must preserve persisted tok/s"
    );
    state.close_overlay();
    state.open_subagent_inspect(Some("agent-1"));
    assert!(
        render_to_text(&state, desktop.width, desktop.height).contains("120.0 tok/s"),
        "reopening Takeover on agent-1 must preserve persisted tok/s"
    );

    let compact_buf_1 = render_to_buffer(&state, compact.width, compact.height);
    let (rx, ry) = find_text_position(&compact_buf_1, "›").expect("next overflow arrow ›");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(Position::new(rx, ry)), compact, &mut state),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-2"));

    // Click rail row 3 on desktop to inspect completed background agent's tok/s & cumulative fallback.
    let (tab3_x, tab3_y) = find_text_position(&desktop_buf, "tests-3").expect("rail row 3");
    assert_eq!(
        handle_mouse_input(
            MouseInput::Down(Position::new(tab3_x, tab3_y)),
            desktop,
            &mut state
        ),
        ControllerEffect::RefreshSubagents
    );
    assert_eq!(state.inspected_subagent_id().as_deref(), Some("agent-3"));
    let agent3_text = render_to_text(&state, desktop.width, desktop.height);
    assert!(
        agent3_text.contains("100.0 tok/s"),
        "completed background subagent must render tok/s from SubagentStatusView.last_output_rate:\n{agent3_text}"
    );
    assert!(
        agent3_text.contains("total 260k · ctx 200k"),
        "{agent3_text}"
    );
    assert!(!agent3_text.contains("(100%)"), "{agent3_text}");

    // 5. Long display names at 80 & 120 cols never clip title badges or footer shortcuts,
    // including the tightest running footer with 3 chips ([← Back], [Stop agent], [Refresh]).
    state.apply_subagent_status_views(&[
        AgentSpec::new(
            "agent-1",
            "Very long active subagent display name that must truncate before title badges",
            "explore",
            "running",
        )
        .build(),
        AgentSpec::new(
            "agent-3",
            "Very long completed subagent display name that would otherwise push right badges",
            "coder",
            "completed",
        )
        .build(),
    ]);
    for (agent_id, badge, counter, expect_stop) in [
        ("agent-1", "[RUNNING]", "1/3", true),
        ("agent-3", "[COMPLETED]", "3/3", false),
    ] {
        state.select_subagent_inspect(agent_id.to_owned());
        for width in [80u16, 120u16] {
            let sz = Size::new(width, 28);
            let buf = render_to_buffer(&state, sz.width, sz.height);
            let text = render_to_text(&state, sz.width, sz.height);
            assert!(
                text.contains(badge) && text.contains(counter) && text.contains("[×]"),
                "right title badges must never clip ({agent_id} @ {width}):\n{text}"
            );
            assert_eq!(text.contains("[Stop agent]"), expect_stop, "{text}");
            assert!(
                text.contains("←→ Switch · Enter Send · Esc Back"),
                "footer shortcut hint must fit without clipping ({agent_id} @ {width}):\n{text}"
            );
            let (x, y) = find_text_position(&buf, "[×]").expect("close badge");
            assert!(x + 2 < width, "close badge overflowed width {width}");
            assert_eq!(y, 0);
        }
    }

    // 6. Esc returns to main timeline.
    assert!(matches!(state.overlay(), Some(Overlay::SubagentInspect(_))));
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    assert!(state.overlay().is_none());
}
