use super::*;
use merry_core::{PendingToolCall, RuntimeEventSource, ToolCallArguments, ToolCallId, ToolName};
use serde_json::Map;
use std::sync::{Arc, Barrier};

fn agent_id(value: &str) -> SubagentId {
    SubagentId::new(value).expect("valid subagent id")
}

fn task_id(value: &str) -> SubagentTaskId {
    SubagentTaskId::new(value).expect("valid task id")
}

fn source() -> RuntimeEventSource {
    RuntimeEventSource::new(
        merry_core::SessionId::new("child-session").expect("valid session id"),
        1,
    )
}

fn snapshot_with_epoch(
    id: &str,
    run_epoch: u64,
    phase: SubagentActivityPhase,
    updated_at_ms: u64,
) -> SubagentActivitySnapshot {
    SubagentActivitySnapshot {
        subagent_id: agent_id(id),
        task_id: task_id("task-1"),
        run_epoch,
        phase,
        summary: "working".to_owned(),
        updated_at_ms,
    }
}

fn snapshot(
    id: &str,
    phase: SubagentActivityPhase,
    updated_at_ms: u64,
) -> SubagentActivitySnapshot {
    snapshot_with_epoch(id, 1, phase, updated_at_ms)
}

fn tool_call(name: &str) -> PendingToolCall {
    PendingToolCall::new(
        ToolCallId::new("call-1").expect("valid call id"),
        ToolName::new(name).expect("valid tool name"),
        ToolCallArguments::new(Map::new()),
    )
}

fn tool_call_with_args(id: &str, name: &str, args: serde_json::Value) -> PendingToolCall {
    PendingToolCall::new(
        ToolCallId::new(id).expect("valid call id"),
        ToolName::new(name).expect("valid tool name"),
        ToolCallArguments::try_from(args).expect("object args"),
    )
}

#[test]
fn reducer_maps_structured_events_and_ignores_assistant_text() {
    let mut reducer = SubagentActivityReducer::new(agent_id("agent-1"), task_id("task-1"), 1);

    let started = reducer
        .reduce(&RuntimeEvent::StepStarted { source: source() }, 10)
        .expect("step start projects activity");
    assert_eq!(started.phase, SubagentActivityPhase::Running);
    assert_eq!(started.summary, "working");

    let tool = reducer
        .reduce(
            &RuntimeEvent::ToolCallStarted {
                call: tool_call("apply_patch"),
                source: source(),
            },
            20,
        )
        .expect("tool start projects activity");
    assert_eq!(tool.phase, SubagentActivityPhase::Running);
    assert_eq!(tool.summary, "tool: apply_patch");

    assert!(
        reducer
            .reduce(
                &RuntimeEvent::AssistantMessageDelta {
                    delta: "unstructured assistant prose".to_owned(),
                    source: source(),
                },
                30,
            )
            .is_none()
    );

    let plan_saved = reducer
        .reduce(
            &RuntimeEvent::PlanSaved {
                plan: merry_core::PlanDocument {
                    summary: merry_core::PlanDocumentSummary {
                        id: merry_core::PlanId::new("plan-1").expect("valid plan id"),
                        title: "Refactor auth".to_owned(),
                        file_name: "001-refactor-auth.md".to_owned(),
                        workspace_path: None,
                        status: merry_core::PlanDocumentStatus::Draft,
                        revision: 1,
                        created_at_ms: 10,
                        updated_at_ms: 35,
                    },
                    content: "# Refactor auth\n".to_owned(),
                },
                source: source(),
            },
            35,
        )
        .expect("plan save projects activity");
    assert_eq!(plan_saved.phase, SubagentActivityPhase::Running);
    assert_eq!(plan_saved.summary, "plan saved");

    let waiting = reducer
        .reduce(
            &RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            },
            40,
        )
        .expect("waiting state projects activity");
    assert_eq!(waiting.phase, SubagentActivityPhase::Waiting);
}

#[test]
fn summaries_sanitize_controls_and_cap_without_splitting_utf8() {
    let sanitized = bounded_summary("before\n\tafter");
    assert_eq!(sanitized, "before  after");

    let capped = bounded_summary(&"界".repeat(50));
    assert_eq!(capped.len(), 120);
    assert_eq!(capped.chars().count(), 40);
}

#[test]
fn hub_publishes_sorted_latest_values_and_coalesces_nonterminal_updates() {
    let hub = SubagentActivityHub::new();
    let mut receiver = hub.subscribe();

    hub.publish(snapshot("agent-b", SubagentActivityPhase::Starting, 100));
    assert!(receiver.has_changed().expect("receiver remains open"));
    let _ = receiver.borrow_and_update();

    hub.publish(snapshot("agent-b", SubagentActivityPhase::Running, 200));
    assert!(!receiver.has_changed().expect("receiver remains open"));
    assert_eq!(receiver.borrow()[0].updated_at_ms, 200);

    hub.publish(snapshot("agent-a", SubagentActivityPhase::Starting, 350));
    assert!(receiver.has_changed().expect("receiver remains open"));
    let values = receiver.borrow_and_update().clone();
    assert_eq!(values[0].subagent_id, agent_id("agent-a"));
    assert_eq!(values[1].subagent_id, agent_id("agent-b"));
    assert_eq!(values[1].updated_at_ms, 200);

    hub.publish(snapshot("agent-b", SubagentActivityPhase::Completed, 201));
    assert!(
        receiver
            .has_changed()
            .expect("terminal update is immediate")
    );
    assert_eq!(hub.current()[1].phase, SubagentActivityPhase::Completed);
}

#[test]
fn dropping_a_receiver_does_not_cancel_activity_production() {
    let hub = SubagentActivityHub::new();
    let receiver = hub.subscribe();
    drop(receiver);

    hub.publish(snapshot("agent-1", SubagentActivityPhase::Running, 1));
    assert_eq!(hub.current().len(), 1);
}

#[test]
fn concurrent_publish_keeps_watch_value_equal_to_final_sorted_state() {
    let hub = Arc::new(SubagentActivityHub::new());
    let receiver = hub.subscribe();
    let barrier = Arc::new(Barrier::new(3));

    let first_hub = Arc::clone(&hub);
    let first_barrier = Arc::clone(&barrier);
    let first = std::thread::spawn(move || {
        first_barrier.wait();
        first_hub.publish(snapshot("agent-a", SubagentActivityPhase::Running, 1));
    });
    let second_hub = Arc::clone(&hub);
    let second_barrier = Arc::clone(&barrier);
    let second = std::thread::spawn(move || {
        second_barrier.wait();
        second_hub.publish(snapshot("agent-b", SubagentActivityPhase::Running, 1));
    });

    barrier.wait();
    first.join().expect("first publisher should finish");
    second.join().expect("second publisher should finish");

    let current = hub.current();
    assert_eq!(&*receiver.borrow(), &current);
    assert_eq!(
        current
            .iter()
            .map(|snapshot| snapshot.subagent_id.as_str())
            .collect::<Vec<_>>(),
        vec!["agent-a", "agent-b"]
    );
}

#[test]
fn publish_tolerates_poisoned_state_and_closed_receiver() {
    let hub = SubagentActivityHub::new();
    let state = Arc::clone(&hub.state);
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = state
            .lock()
            .expect("state lock should initially be healthy");
        panic!("poison activity state for the test");
    }));
    assert!(panic_result.is_err());

    let publication_lock = Arc::clone(&hub.publication_lock);
    let publication_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = publication_lock
            .lock()
            .expect("publication lock should initially be healthy");
        panic!("poison activity publication lock for the test");
    }));
    assert!(publication_panic.is_err());

    hub.publish(snapshot("agent-1", SubagentActivityPhase::Failed, 1));
    let receiver = hub.subscribe();
    drop(receiver);
    hub.publish(snapshot("agent-1", SubagentActivityPhase::Completed, 2));

    assert_eq!(hub.current()[0].phase, SubagentActivityPhase::Completed);
}

#[test]
fn hub_advances_on_new_run_epoch_after_terminal_and_drops_stale_epoch() {
    let hub = SubagentActivityHub::new();
    let mut receiver = hub.subscribe();

    hub.publish(snapshot_with_epoch(
        "agent-1",
        1,
        SubagentActivityPhase::Starting,
        100,
    ));
    let _ = receiver.borrow_and_update();
    hub.publish(snapshot_with_epoch(
        "agent-1",
        1,
        SubagentActivityPhase::Completed,
        200,
    ));
    assert!(receiver.has_changed().expect("terminal published"));
    let _ = receiver.borrow_and_update();

    hub.publish(snapshot_with_epoch(
        "agent-1",
        1,
        SubagentActivityPhase::Running,
        210,
    ));
    assert_eq!(hub.current()[0].phase, SubagentActivityPhase::Completed);

    hub.publish(snapshot_with_epoch(
        "agent-1",
        2,
        SubagentActivityPhase::Starting,
        220,
    ));
    assert!(
        receiver
            .has_changed()
            .expect("epoch 2 wake publishes immediately")
    );
    let snap = receiver.borrow_and_update().clone();
    assert_eq!(snap[0].run_epoch, 2);
    assert_eq!(snap[0].phase, SubagentActivityPhase::Starting);

    hub.publish(snapshot_with_epoch(
        "agent-1",
        1,
        SubagentActivityPhase::Failed,
        999,
    ));
    assert_eq!(hub.current()[0].run_epoch, 2);
    assert_eq!(hub.current()[0].phase, SubagentActivityPhase::Starting);

    hub.publish(snapshot_with_epoch(
        "agent-1",
        2,
        SubagentActivityPhase::Completed,
        500,
    ));
    assert_eq!(hub.current()[0].run_epoch, 2);
    assert_eq!(hub.current()[0].phase, SubagentActivityPhase::Completed);
}

#[test]
fn reducer_projects_batches_preserves_active_tool_and_truncates_paths_vs_commands() {
    let mut reducer = SubagentActivityReducer::new(agent_id("agent-1"), task_id("task-1"), 1);

    // Long single-token file path preserves trailing filename before MAX_SUMMARY_BYTES truncation.
    let deep_path = format!(
        "{}/crates/merry-tui/src/tui/modal_frame.rs",
        "nested-directory".repeat(8)
    );
    let read = reducer
        .reduce(
            &RuntimeEvent::ToolCallStarted {
                call: tool_call_with_args(
                    "call-read",
                    "read_file",
                    serde_json::json!({ "path": deep_path }),
                ),
                source: source(),
            },
            100,
        )
        .expect("tool call emits neutral summary");
    assert!(read.summary.len() <= MAX_SUMMARY_BYTES, "{}", read.summary);
    assert!(
        read.summary.starts_with("tool: read_file "),
        "{}",
        read.summary
    );
    assert!(
        read.summary.ends_with("/modal_frame.rs"),
        "must preserve trailing filename: {}",
        read.summary
    );
    assert!(
        !read.summary.contains("Reading"),
        "runtime activity must remain UI-neutral: {}",
        read.summary
    );

    // Multi-word shell command containing `/` preserves the command prefix (not tail-chopped).
    let long_cmd = format!(
        "cargo test --manifest-path crates/merry-tui/Cargo.toml -- {} --nocapture",
        "subagent_overhaul_long_filter_name_".repeat(4)
    );
    let proc_snap = reducer
        .reduce(
            &RuntimeEvent::ToolCallStarted {
                call: tool_call_with_args(
                    "call-proc",
                    "run_process",
                    serde_json::json!({ "command": long_cmd }),
                ),
                source: source(),
            },
            110,
        )
        .expect("run_process emits neutral summary");
    assert!(proc_snap.summary.len() <= MAX_SUMMARY_BYTES);
    assert!(
        proc_snap
            .summary
            .starts_with("tool: run_process cargo test --manifest-path"),
        "long command must keep its command prefix: {}",
        proc_snap.summary
    );

    // RunningTool state transition must NOT clobber active tool activity or consume coalesce budget.
    assert!(
        reducer
            .reduce(
                &RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::RunningTool,
                },
                120,
            )
            .is_none()
    );

    let batch = merry_core::PendingToolCallBatch::new(
        merry_core::ToolCallBatchId::new("batch-1").expect("batch id"),
        vec![
            tool_call_with_args(
                "call-b1",
                "read_file",
                serde_json::json!({ "path": "a.rs" }),
            ),
            tool_call_with_args(
                "call-b2",
                "read_file",
                serde_json::json!({ "path": "b.rs" }),
            ),
            tool_call_with_args(
                "call-b3",
                "run_process",
                serde_json::json!({ "command": "cargo clippy" }),
            ),
        ],
    )
    .expect("batch");
    let batch_snap = reducer
        .reduce(
            &RuntimeEvent::ToolCallBatchStarted {
                batch,
                source: source(),
            },
            360,
        )
        .expect("batch projects neutral summary");
    assert_eq!(batch_snap.summary, "batch: 3 tools");

    assert!(
        reducer
            .reduce(
                &RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::RunningTool,
                },
                370,
            )
            .is_none()
    );
    let back_to_model = reducer
        .reduce(
            &RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::RunningModel,
            },
            620,
        )
        .expect("model turn resets activity");
    assert_eq!(back_to_model.summary, "working");
}

#[test]
fn reducer_projects_model_retry_scheduled_and_clears_on_subsequent_events() {
    let mut reducer = SubagentActivityReducer::new(agent_id("agent-1"), task_id("task-1"), 1);

    // Attempt 1 start does not emit redundant noise after StepStarted.
    assert!(
        reducer
            .reduce(
                &RuntimeEvent::ModelRetryAttemptStarted {
                    attempt: 1,
                    max_attempts: 4,
                    source: source(),
                },
                10,
            )
            .is_none()
    );

    let retry = reducer
        .reduce(
            &RuntimeEvent::ModelRetryScheduled {
                attempt: 1,
                next_attempt: 2,
                max_attempts: 4,
                delay_ms: 12_000,
                error_kind: "rate_limited".to_owned(),
                source: source(),
            },
            20,
        )
        .expect("retry schedule projects live activity");
    assert_eq!(retry.phase, SubagentActivityPhase::Waiting);
    assert_eq!(retry.summary, "retrying (rate_limited, 12s)");

    // Sub-second, fractional-second, minute-scale, and blank-reason delays stay compact.
    let fast_retry = reducer
        .reduce(
            &RuntimeEvent::ModelRetryScheduled {
                attempt: 1,
                next_attempt: 2,
                max_attempts: 4,
                delay_ms: 500,
                error_kind: "unavailable".to_owned(),
                source: source(),
            },
            25,
        )
        .expect("sub-second retry");
    assert_eq!(fast_retry.summary, "retrying (unavailable, 500ms)");

    let long_retry = reducer
        .reduce(
            &RuntimeEvent::ModelRetryScheduled {
                attempt: 2,
                next_attempt: 3,
                max_attempts: 4,
                delay_ms: 95_000,
                error_kind: "  \x1b ".to_owned(),
                source: source(),
            },
            30,
        )
        .expect("blank-reason retry");
    assert_eq!(long_retry.summary, "retrying (1m35s)");

    // Retry attempt >= 2 clears the stale retry banner back to active work.
    let resumed = reducer
        .reduce(
            &RuntimeEvent::ModelRetryAttemptStarted {
                attempt: 2,
                max_attempts: 4,
                source: source(),
            },
            40,
        )
        .expect("retry attempt 2 resets to working");
    assert_eq!(resumed.phase, SubagentActivityPhase::Running);
    assert_eq!(resumed.summary, "working");

    // Subsequent tool call replaces retry activity cleanly.
    let _ = reducer
        .reduce(
            &RuntimeEvent::ModelRetryScheduled {
                attempt: 2,
                next_attempt: 3,
                max_attempts: 4,
                delay_ms: 1_500,
                error_kind: "unavailable".to_owned(),
                source: source(),
            },
            50,
        )
        .expect("second retry");
    let tool = reducer
        .reduce(
            &RuntimeEvent::ToolCallStarted {
                call: tool_call("read_file"),
                source: source(),
            },
            60,
        )
        .expect("tool call replaces retry");
    assert_eq!(tool.phase, SubagentActivityPhase::Running);
    assert_eq!(tool.summary, "tool: read_file");
}

#[test]
fn hub_publishes_waiting_transitions_immediately_without_coalesce_blindness() {
    let hub = SubagentActivityHub::new();
    let mut receiver = hub.subscribe();
    let mut reducer = SubagentActivityReducer::new(agent_id("agent-1"), task_id("task-1"), 1);

    let working = reducer
        .reduce(&RuntimeEvent::StepStarted { source: source() }, 100)
        .expect("working");
    hub.publish(working);
    assert!(receiver.has_changed().expect("initial publish"));
    let _ = receiver.borrow_and_update();

    // Fast 429 within 250ms of StepStarted must still wake observers immediately.
    let retrying = reducer
        .reduce(
            &RuntimeEvent::ModelRetryScheduled {
                attempt: 1,
                next_attempt: 2,
                max_attempts: 4,
                delay_ms: 12_000,
                error_kind: "rate_limited".to_owned(),
                source: source(),
            },
            150,
        )
        .expect("retrying");
    hub.publish(retrying);
    assert!(
        receiver
            .has_changed()
            .expect("entering waiting publishes immediately")
    );
    let snap = receiver.borrow_and_update().clone();
    assert_eq!(snap[0].phase, SubagentActivityPhase::Waiting);
    assert_eq!(snap[0].summary, "retrying (rate_limited, 12s)");

    // Leaving waiting after a short backoff also wakes observers immediately.
    let resumed = reducer
        .reduce(
            &RuntimeEvent::ModelRetryAttemptStarted {
                attempt: 2,
                max_attempts: 4,
                source: source(),
            },
            220,
        )
        .expect("resumed");
    hub.publish(resumed);
    assert!(
        receiver
            .has_changed()
            .expect("leaving waiting publishes immediately")
    );
    let snap = receiver.borrow_and_update().clone();
    assert_eq!(snap[0].phase, SubagentActivityPhase::Running);
    assert_eq!(snap[0].summary, "working");
}
