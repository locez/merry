use super::{pending_batch, pending_call_with_args, source, test_state};
use crate::tui::{
    command_details::{CommandNavigation, inspect_command},
    controller::ControllerEffect,
    overlay::Overlay,
    projector::TuiProjector,
    render::render_to_text,
    state::{CommandView, TimelineItem, ToolBatchChildStatus, TuiState},
};
use merry::events::{
    ErrorInfo, RuntimeEvent, SessionTranscriptItem, SubagentId, SubagentTaskId,
    TOOL_CANCELLED_BY_USER_CODE, ToolCallId, ToolCallResult, ToolOutput,
};
use serde_json::json;

fn read_call(id: &str, path: &str) -> merry::events::PendingToolCall {
    pending_call_with_args(id, "read_file", json!({ "path": path }))
}

fn patch_call(id: &str, path: &str) -> merry::events::PendingToolCall {
    let patch =
        format!("*** Begin Patch\n*** Update File: {path}\n@@\n-old\n+new\n*** End Patch\n");
    pending_call_with_args(id, "apply_patch", json!({ "patch": patch }))
}

fn run_call(id: &str, command: &str) -> merry::events::PendingToolCall {
    pending_call_with_args(id, "run_process", json!({ "command": command, "cwd": "." }))
}

fn patch_success_json(path: &str) -> String {
    json!({
        "ok": true,
        "tool": "apply_patch",
        "changes": [{
            "path": path,
            "op": "update",
            "hunks": 1,
            "lines_before": 10,
            "lines_after": 12,
            "bytes_before": 100,
            "bytes_after": 120,
            "lines": []
        }]
    })
    .to_string()
}

fn finish_ok(projector: &mut TuiProjector, state: &mut TuiState, id: &str, text: &str) {
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::succeeded(ToolCallId::new(id).unwrap()),
            output: Some(ToolOutput::Text {
                text: text.to_owned(),
            }),
            source: source(),
        },
        state,
    );
}

fn finish_err(projector: &mut TuiProjector, state: &mut TuiState, id: &str, msg: &str) {
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::failed(
                ToolCallId::new(id).unwrap(),
                ErrorInfo::new("tool_error", msg).unwrap(),
            ),
            output: None,
            source: source(),
        },
        state,
    );
}

#[test]
fn single_call_batch_passes_through_as_standalone_and_mixed_batch_partitions_subagent_calls() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch("b-single", vec![read_call("r-only", "src/lib.rs")]),
            source: source(),
        },
        &mut state,
    );
    assert_eq!(state.timeline().len(), 1);
    assert!(matches!(
        state.timeline()[0],
        TimelineItem::ToolRunning { .. }
    ));

    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-mixed-1",
                vec![
                    pending_call_with_args(
                        "sp-1",
                        "spawn_subagents",
                        json!({ "tasks": [{ "task": "audit", "display_name": "auditor" }] }),
                    ),
                    read_call("r-1", "src/main.rs"),
                ],
            ),
            source: source(),
        },
        &mut state,
    );
    assert!(matches!(state.timeline()[1], TimelineItem::SubagentCrew(_)));
    assert!(matches!(
        state.timeline()[2],
        TimelineItem::ToolRunning { .. }
    ));

    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-mixed-2",
                vec![
                    pending_call_with_args(
                        "sp-2",
                        "spawn_subagents",
                        json!({ "tasks": [{ "task": "review", "display_name": "reviewer" }] }),
                    ),
                    read_call("r-2", "a.rs"),
                    read_call("r-3", "b.rs"),
                ],
            ),
            source: source(),
        },
        &mut state,
    );
    assert!(matches!(state.timeline()[3], TimelineItem::SubagentCrew(_)));
    let TimelineItem::ToolBatch(batch) = &state.timeline()[4] else {
        panic!("expected ToolBatch for remaining 2 calls");
    };
    assert_eq!(batch.children.len(), 2);
}

#[test]
fn pure_exploration_batch_auto_folds_and_toggles_cleanly() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-explore",
                vec![
                    read_call("e-1", "crates/merry-tui/src/tui/layout.rs"),
                    read_call("e-2", "crates/merry-tui/src/tui/theme.rs"),
                    pending_call_with_args(
                        "e-3",
                        "mcp_call",
                        json!({ "server": "github", "tool": "search_code", "arguments": { "query": "foo" } }),
                    ),
                ],
            ),
            source: source(),
        },
        &mut state,
    );
    finish_ok(&mut projector, &mut state, "e-1", "fn layout() {}");
    finish_ok(&mut projector, &mut state, "e-2", "fn theme() {}");
    finish_ok(&mut projector, &mut state, "e-3", "matched 2 hits");

    let TimelineItem::ToolBatch(batch) = &state.timeline()[0] else {
        panic!("expected ToolBatch");
    };
    assert!(batch.collapsed, "pure exploration batch must auto-fold");
    let collapsed_text = render_to_text(&state, 100, 20);
    assert!(
        collapsed_text.contains("Explored 3 files (layout.rs, theme.rs, +1 more)"),
        "{collapsed_text}"
    );
    assert!(collapsed_text.contains("▸"), "{collapsed_text}");

    state.toggle_command_expanded(0);
    let expanded_text = render_to_text(&state, 100, 20);
    assert!(expanded_text.contains("▾"), "{expanded_text}");
    assert!(expanded_text.contains("layout.rs"), "{expanded_text}");
    assert!(expanded_text.contains("theme.rs"), "{expanded_text}");
}

#[test]
fn mixed_mutation_batch_folds_reads_and_keeps_patch_and_run_visible() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-mix",
                vec![
                    read_call("m-read", "src/lib.rs"),
                    patch_call("m-patch", "src/theme.rs"),
                    run_call("m-run", "cargo check -p merry-tui"),
                ],
            ),
            source: source(),
        },
        &mut state,
    );
    finish_ok(&mut projector, &mut state, "m-read", "pub fn ok() {}");
    finish_ok(
        &mut projector,
        &mut state,
        "m-patch",
        &patch_success_json("src/theme.rs"),
    );
    finish_ok(
        &mut projector,
        &mut state,
        "m-run",
        r#"{"exit_code":0,"stdout":"Finished","stderr":"","truncated":false}"#,
    );

    let TimelineItem::ToolBatch(batch) = &state.timeline()[0] else {
        panic!("expected ToolBatch");
    };
    assert!(batch.collapsed);
    let rendered = render_to_text(&state, 110, 24);
    assert!(rendered.contains("Explored 1 file (lib.rs)"), "{rendered}");
    assert!(rendered.contains("src/theme.rs"), "{rendered}");
    assert!(rendered.contains("cargo check -p merry-tui"), "{rendered}");
}

#[test]
fn manual_fold_stays_consistent_for_running_failed_other_and_patch_run_batches() {
    // 1. Running batch ignores fold toggle and renders no fold glyph.
    let mut state = test_state();
    let mut projector = TuiProjector::default();
    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-run",
                vec![read_call("r1", "a.rs"), read_call("r2", "b.rs")],
            ),
            source: source(),
        },
        &mut state,
    );
    state.toggle_command_expanded(0);
    let TimelineItem::ToolBatch(running) = &state.timeline()[0] else {
        panic!("expected running batch");
    };
    assert!(
        !running.collapsed,
        "running batch must not toggle into collapsed"
    );
    let running_text = render_to_text(&state, 100, 16);
    assert!(
        !running_text.contains('▸') && !running_text.contains('▾'),
        "{running_text}"
    );

    // 2. Failed batch stays open automatically, then manually collapses cleanly to 1 header line.
    finish_ok(&mut projector, &mut state, "r1", "ok");
    finish_err(&mut projector, &mut state, "r2", "permission denied");
    let failed_open = render_to_text(&state, 100, 16);
    assert!(failed_open.contains("Batch (1/2 failed)"), "{failed_open}");
    assert!(failed_open.contains("a.rs"), "{failed_open}");
    state.toggle_command_expanded(0);
    let failed_folded = render_to_text(&state, 100, 16);
    assert!(failed_folded.contains("▸"), "{failed_folded}");
    assert!(
        failed_folded.contains("Batch (1/2 failed)"),
        "{failed_folded}"
    );
    assert!(
        !failed_folded.contains("a.rs"),
        "folded failed batch must hide children:\n{failed_folded}"
    );

    // 3. Pure `Other` batch (e.g. two write MCP calls) manually collapses to 1 summary line.
    let mut s_other = test_state();
    let mut p_other = TuiProjector::default();
    p_other.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-other",
                vec![
                    pending_call_with_args(
                        "o1",
                        "mcp_call",
                        json!({ "server": "gh", "tool": "create_issue" }),
                    ),
                    pending_call_with_args(
                        "o2",
                        "mcp_call",
                        json!({ "server": "gh", "tool": "post_comment" }),
                    ),
                ],
            ),
            source: source(),
        },
        &mut s_other,
    );
    finish_ok(&mut p_other, &mut s_other, "o1", "created");
    finish_ok(&mut p_other, &mut s_other, "o2", "posted");
    s_other.toggle_command_expanded(0);
    let other_folded = render_to_text(&s_other, 100, 16);
    assert!(other_folded.contains("▸"), "{other_folded}");
    assert!(other_folded.contains("Batch (2 tools)"), "{other_folded}");
    assert!(!other_folded.contains("create_issue"), "{other_folded}");

    // 4. `[Patch, Run]` batch (no read-only children) manually collapses to 1 batch header line
    // without dropping the header or painting `▸` onto the Patch row.
    let mut s_pr = test_state();
    let mut p_pr = TuiProjector::default();
    p_pr.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-pr",
                vec![patch_call("p1", "src/a.rs"), run_call("c1", "cargo check")],
            ),
            source: source(),
        },
        &mut s_pr,
    );
    finish_ok(&mut p_pr, &mut s_pr, "p1", &patch_success_json("src/a.rs"));
    finish_ok(
        &mut p_pr,
        &mut s_pr,
        "c1",
        r#"{"exit_code":0,"stdout":"ok","stderr":"","truncated":false}"#,
    );
    s_pr.toggle_command_expanded(0);
    let pr_folded = render_to_text(&s_pr, 100, 16);
    assert!(pr_folded.contains("▸"), "{pr_folded}");
    assert!(pr_folded.contains("Batch (2 tools)"), "{pr_folded}");
    assert!(!pr_folded.contains("src/a.rs"), "{pr_folded}");
}

#[test]
fn alt_t_command_details_and_footer_hint_discover_run_process_inside_tool_batch() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-cmd",
                vec![
                    read_call("r-ctx", "src/lib.rs"),
                    run_call("cmd-in-batch", "cargo test --lib"),
                ],
            ),
            source: source(),
        },
        &mut state,
    );
    finish_ok(&mut projector, &mut state, "r-ctx", "fn lib() {}");
    finish_ok(
        &mut projector,
        &mut state,
        "cmd-in-batch",
        r#"{"exit_code":0,"stdout":"test result: ok","stderr":"","truncated":false}"#,
    );

    assert_eq!(state.finished_command_locations(), vec![(0, Some(1))]);
    let screen = render_to_text(&state, 100, 20);
    assert!(
        screen.contains("output"),
        "composer footer should advertise output hint:\n{screen}"
    );

    let effect = inspect_command(&mut state, CommandNavigation::Latest);
    assert_eq!(
        effect,
        ControllerEffect::LoadCommandOutput(ToolCallId::new("cmd-in-batch").unwrap())
    );
    assert!(matches!(state.overlay(), Some(Overlay::CommandDetails(_))));
}

#[test]
fn mid_batch_cancellation_marks_only_unfinished_child_and_preserves_completed_patch_and_run() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-cancel",
                vec![
                    patch_call("c-patch", "src/a.rs"),
                    run_call("c-run", "cargo test --lib"),
                    read_call("c-pending", "src/slow.rs"),
                ],
            ),
            source: source(),
        },
        &mut state,
    );
    finish_ok(
        &mut projector,
        &mut state,
        "c-patch",
        &patch_success_json("src/a.rs"),
    );
    finish_ok(
        &mut projector,
        &mut state,
        "c-run",
        r#"{"exit_code":0,"stdout":"ok","stderr":"","truncated":false}"#,
    );

    projector.apply(
        RuntimeEvent::RunCancelled {
            diagnostic: ErrorInfo::new("run_cancelled", "cancelled by user").unwrap(),
            source: source(),
        },
        &mut state,
    );

    let TimelineItem::ToolBatch(batch) = &state.timeline()[0] else {
        panic!("expected ToolBatch");
    };
    assert!(!batch.collapsed, "cancelled batch must never auto-fold");
    assert!(batch.auto_collapse_disabled);
    assert_eq!(batch.children[0].status, ToolBatchChildStatus::Succeeded);
    assert!(matches!(batch.children[0].item, TimelineItem::Patch { .. }));
    assert_eq!(batch.children[1].status, ToolBatchChildStatus::Succeeded);
    assert!(matches!(
        batch.children[1].item,
        TimelineItem::Command {
            view: CommandView::Finished { .. }
        }
    ));
    assert_eq!(batch.children[2].status, ToolBatchChildStatus::Cancelled);
}

#[test]
fn conservative_replay_breaks_on_error_and_keeps_patch_and_run_standalone() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    let replay_read = |p: &mut TuiProjector, s: &mut TuiState, id: &str, path: &str, ok: bool| {
        p.apply_transcript_item(
            SessionTranscriptItem::ToolCall {
                call: read_call(id, path),
            },
            s,
        );
        let result = if ok {
            ToolCallResult::succeeded(ToolCallId::new(id).unwrap())
        } else {
            ToolCallResult::failed(
                ToolCallId::new(id).unwrap(),
                ErrorInfo::new("not_found", "file not found").unwrap(),
            )
        };
        p.apply_transcript_item(
            SessionTranscriptItem::ToolResult {
                call_id: ToolCallId::new(id).unwrap(),
                result,
                output: ok.then(|| ToolOutput::Text {
                    text: "contents".to_owned(),
                }),
            },
            s,
        );
    };

    replay_read(&mut projector, &mut state, "r1", "src/one.rs", true);
    replay_read(&mut projector, &mut state, "r2", "src/two.rs", true);
    replay_read(&mut projector, &mut state, "r3", "src/missing.rs", false);
    replay_read(&mut projector, &mut state, "r4", "src/three.rs", true);
    replay_read(&mut projector, &mut state, "r5", "src/four.rs", true);

    projector.apply_transcript_item(
        SessionTranscriptItem::ToolCall {
            call: patch_call("p1", "src/one.rs"),
        },
        &mut state,
    );
    projector.apply_transcript_item(
        SessionTranscriptItem::ToolResult {
            call_id: ToolCallId::new("p1").unwrap(),
            result: ToolCallResult::succeeded(ToolCallId::new("p1").unwrap()),
            output: Some(ToolOutput::Text {
                text: patch_success_json("src/one.rs"),
            }),
        },
        &mut state,
    );
    projector.apply_transcript_item(
        SessionTranscriptItem::ToolCall {
            call: run_call("cmd1", "echo hi"),
        },
        &mut state,
    );
    projector.apply_transcript_item(
        SessionTranscriptItem::ToolResult {
            call_id: ToolCallId::new("cmd1").unwrap(),
            result: ToolCallResult::succeeded(ToolCallId::new("cmd1").unwrap()),
            output: Some(ToolOutput::Text {
                text: r#"{"exit_code":0,"stdout":"hi","stderr":"","truncated":false}"#.to_owned(),
            }),
        },
        &mut state,
    );

    assert_eq!(state.timeline().len(), 5, "{:?}", state.timeline());
    assert!(
        matches!(&state.timeline()[0], TimelineItem::ToolBatch(b) if b.collapsed && b.children.len() == 2)
    );
    assert!(matches!(
        &state.timeline()[1],
        TimelineItem::Diagnostic { .. }
    ));
    assert!(
        matches!(&state.timeline()[2], TimelineItem::ToolBatch(b) if b.collapsed && b.children.len() == 2)
    );
    assert!(matches!(&state.timeline()[3], TimelineItem::Patch { .. }));
    assert!(matches!(&state.timeline()[4], TimelineItem::Command { .. }));

    let mut s2 = test_state();
    let mut p2 = TuiProjector::default();
    replay_read(&mut p2, &mut s2, "a1", "a.rs", true);
    replay_read(&mut p2, &mut s2, "a2", "b.rs", false);
    replay_read(&mut p2, &mut s2, "a3", "c.rs", true);
    assert_eq!(s2.timeline().len(), 3);
    assert!(matches!(&s2.timeline()[0], TimelineItem::Read { .. }));
    assert!(matches!(&s2.timeline()[1], TimelineItem::Diagnostic { .. }));
    assert!(matches!(&s2.timeline()[2], TimelineItem::Read { .. }));
}

#[test]
fn archive_prepend_shifts_indices_and_remove_clears_matching_subagent_index() {
    let mut state = test_state();
    let mut projector = TuiProjector::default();

    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-live",
                vec![
                    read_call("live-r1", "a.rs"),
                    run_call("live-cmd", "echo ok"),
                ],
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::ToolCallStarted {
            call: pending_call_with_args(
                "live-spawn",
                "spawn_subagents",
                json!({ "tasks": [{ "task": "explore", "display_name": "scout" }] }),
            ),
            source: source(),
        },
        &mut state,
    );
    projector.apply(
        RuntimeEvent::SubagentSpawned {
            agent_id: SubagentId::new("agent-1").unwrap(),
            task_id: SubagentTaskId::new("task-1").unwrap(),
            task_anchor: "explore".to_owned(),
            display_name: Some("scout".to_owned()),
            role: Some("explore".to_owned()),
            source: source(),
        },
        &mut state,
    );

    state.set_unloaded_archive_segments(vec![0]);
    let shift = state.prepend_archived_segment_items(
        0,
        vec![
            TimelineItem::User {
                text: "old-1".to_owned(),
            },
            TimelineItem::Assistant {
                text: "old-2".to_owned(),
            },
            TimelineItem::Muted {
                title: "old-3".to_owned(),
                detail: String::new(),
            },
        ],
    );
    assert_eq!(shift, 3);
    projector.shift_timeline_indices(shift);
    assert_eq!(
        state.subagent_by_id("agent-1").unwrap().timeline_index,
        Some(4)
    );

    projector.apply(
        RuntimeEvent::ToolCallOutputDelta {
            call_id: ToolCallId::new("live-cmd").unwrap(),
            stream: merry::events::ToolOutputStream::Stdout,
            delta: "streaming line\n".to_owned(),
            source: source(),
        },
        &mut state,
    );
    finish_ok(&mut projector, &mut state, "live-r1", "fn a() {}");
    finish_ok(
        &mut projector,
        &mut state,
        "live-cmd",
        r#"{"exit_code":0,"stdout":"ok","stderr":"","truncated":false}"#,
    );
    finish_ok(
        &mut projector,
        &mut state,
        "live-spawn",
        r#"{"spawned":[{"agent_id":"agent-1","task_id":"task-1","display_name":"scout","status":"running"}],"rejected":[]}"#,
    );

    assert!(matches!(&state.timeline()[0], TimelineItem::User { text } if text == "old-1"));
    let TimelineItem::ToolBatch(batch) = &state.timeline()[3] else {
        panic!("shifted ToolBatch must remain at index 3");
    };
    assert!(!batch.has_running());
    let TimelineItem::SubagentCrew(crew) = &state.timeline()[4] else {
        panic!("shifted SubagentCrew must remain at index 4");
    };
    assert_eq!(crew.agent_ids, vec!["agent-1"]);

    // Removing the crew item at index 4 clears agent-1's timeline_index instead of dangling.
    assert!(state.remove_timeline_item(4).is_some());
    assert_eq!(
        state.subagent_by_id("agent-1").unwrap().timeline_index,
        None
    );

    // User-cancelled tool inside batch stays open.
    projector.apply(
        RuntimeEvent::ToolCallBatchStarted {
            batch: pending_batch(
                "b-uc",
                vec![read_call("u1", "x.rs"), read_call("u2", "y.rs")],
            ),
            source: source(),
        },
        &mut state,
    );
    finish_ok(&mut projector, &mut state, "u1", "ok");
    projector.apply(
        RuntimeEvent::ToolCallFinished {
            result: ToolCallResult::failed(
                ToolCallId::new("u2").unwrap(),
                ErrorInfo::new(TOOL_CANCELLED_BY_USER_CODE, "cancelled").unwrap(),
            ),
            output: None,
            source: source(),
        },
        &mut state,
    );
    let TimelineItem::ToolBatch(cancelled_batch) = state.timeline().last().unwrap() else {
        panic!("expected cancelled ToolBatch");
    };
    assert!(!cancelled_batch.collapsed);
}
