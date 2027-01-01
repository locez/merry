use crate::support::{
    models::{
        ScriptedModelProvider, completed_text_event, completed_tool_call_event,
        model_tool_call_with_arguments,
    },
    runtime::{run_turn, runtime_with_tool},
    tools::ScriptedToolExecutor,
};
use merry_core::ErrorInfo;
use merry_llm::{ModelInputItem, ModelRequest};
use merry_runtime::{
    AgentLoopConfig, AgentLoopStatus, StepContext, StepInput, ToolExecutionOutcome,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn failed_outcome(code: &str, message: &str) -> ToolExecutionOutcome {
    ToolExecutionOutcome::failed_text(
        message,
        ErrorInfo::new(code, message).expect("valid diagnostic"),
    )
}

fn volatile_loop_control_texts(request: &ModelRequest) -> Vec<String> {
    let start = request.turn_volatile_start();
    request.input()[start..]
        .iter()
        .filter_map(|item| match item {
            ModelInputItem::Message(msg) => {
                let text = msg.content().as_text();
                text.contains("<merry_loop_control>")
                    .then(|| text.to_owned())
            }
            _ => None,
        })
        .collect()
}

fn any_loop_control_in_prefix(request: &ModelRequest) -> bool {
    let start = request.turn_volatile_start();
    request.input()[..start].iter().any(|item| {
        matches!(item, ModelInputItem::Message(msg) if msg.content().as_text().contains("<merry_loop_control>"))
    })
}

#[tokio::test]
async fn doom_loop_nudges_after_three_identical_failures_and_resets_on_success() {
    let provider = ScriptedModelProvider::new(vec![
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c1", "search_notes", json!({"query": "missing"})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c2", "search_notes", json!({"query": "missing"})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c3", "search_notes", json!({"query": "missing"})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c4", "search_notes", json!({"query": "found"})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c5", "search_notes", json!({"query": "missing"})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c6", "search_notes", json!({"query": "missing"})),
        ))],
        vec![Ok(completed_text_event("recovered after nudge"))],
    ]);
    let executor = ScriptedToolExecutor::from_outcomes(vec![
        failed_outcome("not_found", "no matching note"),
        failed_outcome("not_found", "no matching note"),
        failed_outcome("not_found", "no matching note"),
        ToolExecutionOutcome::succeeded_text("note contents"),
        failed_outcome("not_found", "no matching note"),
        failed_outcome("not_found", "no matching note"),
    ]);
    let runtime = runtime_with_tool("doom-loop-nudge-reset", provider.clone(), executor);

    let result = run_turn(
        &runtime,
        StepInput::user_text("find the note").expect("valid input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(10).expect("valid config"),
    )
    .await
    .expect("turn should run");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.final_output(), Some("recovered after nudge"));

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 7);
    assert!(volatile_loop_control_texts(&requests[0]).is_empty());
    assert!(volatile_loop_control_texts(&requests[1]).is_empty());
    assert!(volatile_loop_control_texts(&requests[2]).is_empty());
    let nudges = volatile_loop_control_texts(&requests[3]);
    assert_eq!(
        nudges.len(),
        1,
        "must inject one nudge after 3rd identical failure"
    );
    assert!(nudges[0].contains("search_notes"));
    assert!(nudges[0].contains("not_found"));
    assert!(
        !any_loop_control_in_prefix(&requests[3]),
        "nudge must stay in volatile tail"
    );
    // Success on step 4 reset streak, so 2 subsequent failures do not re-nudge or abort.
    assert!(volatile_loop_control_texts(&requests[4]).is_empty());
    assert!(volatile_loop_control_texts(&requests[5]).is_empty());
    assert!(volatile_loop_control_texts(&requests[6]).is_empty());
}

#[tokio::test]
async fn doom_loop_circuit_breaks_at_abort_threshold() {
    let provider = ScriptedModelProvider::new(vec![
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c1", "search_notes", json!({"query": "stuck", "a": 1})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c2", "search_notes", json!({"a": 1, "query": "stuck"})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c3", "search_notes", json!({"query": "stuck", "a": 1})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c4", "search_notes", json!({"a": 1, "query": "stuck"})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("c5", "search_notes", json!({"query": "stuck", "a": 1})),
        ))],
        vec![Ok(completed_text_event("should never be reached"))],
    ]);
    let executor = ScriptedToolExecutor::from_outcomes(
        (0..5)
            .map(|_| failed_outcome("not_found", "still missing"))
            .collect(),
    );
    let runtime = runtime_with_tool("doom-loop-abort", provider.clone(), executor);

    let result = run_turn(
        &runtime,
        StepInput::user_text("keep trying").expect("valid input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(10).expect("valid config"),
    )
    .await
    .expect("turn should stop cleanly");

    match result.status() {
        AgentLoopStatus::Failed { diagnostic } => {
            assert_eq!(diagnostic.code(), "doom_loop_detected");
            assert!(diagnostic.message().contains("search_notes"));
            assert!(diagnostic.message().contains("identical args"));
        }
        other => panic!("expected Failed(doom_loop_detected), got {other:?}"),
    }
    assert_eq!(result.model_turns_run(), 5);
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(volatile_loop_control_texts(&requests[3]).len(), 1);
    assert!(
        volatile_loop_control_texts(&requests[4]).is_empty(),
        "nudge fires once per streak"
    );
}

#[tokio::test]
async fn succeeding_repeated_tool_calls_never_trigger_guard() {
    let mut steps: Vec<_> = (1..=6)
        .map(|i| {
            vec![Ok(completed_tool_call_event(
                model_tool_call_with_arguments(
                    &format!("poll-{i}"),
                    "search_notes",
                    json!({"query": "poll-status"}),
                ),
            ))]
        })
        .collect();
    steps.push(vec![Ok(completed_text_event("polling done"))]);
    let provider = ScriptedModelProvider::new(steps);
    let executor = ScriptedToolExecutor::succeeding_text("status: pending");
    let runtime = runtime_with_tool("doom-loop-succeeding", provider.clone(), executor.clone());

    let result = run_turn(
        &runtime,
        StepInput::user_text("poll until ready").expect("valid input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(10).expect("valid config"),
    )
    .await
    .expect("turn should complete");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.final_output(), Some("polling done"));
    assert_eq!(executor.calls().len(), 6);
    for req in provider.recorded_requests() {
        assert!(volatile_loop_control_texts(&req).is_empty());
    }
}
