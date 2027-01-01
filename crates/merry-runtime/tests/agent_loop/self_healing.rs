use crate::support::{
    models::{
        ScriptedModelProvider, completed_text_event, completed_tool_call_event,
        model_tool_call_with_arguments,
    },
    runtime::{run_turn, runtime_with_tool},
    tools::ScriptedToolExecutor,
};
use futures_util::StreamExt;
use merry_core::{ErrorInfo, RuntimeJournalPayload};
use merry_llm::{
    FinishDetail, FinishReason, ModelError, ModelEvent, ModelInputItem, ModelOutput, ModelRequest,
    ModelResponse,
};
use merry_runtime::{
    AgentLoopConfig, AgentLoopStatus, StepContext, StepInput, ToolExecutionOutcome,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn length_truncated_step(partial_text: Option<&str>) -> Vec<Result<ModelEvent, ModelError>> {
    let mut events = Vec::new();
    let outputs = match partial_text {
        Some(text) => {
            events.push(Ok(ModelEvent::OutputTextDelta {
                delta: text.to_owned(),
            }));
            vec![ModelOutput::text(text)]
        }
        None => {
            events.push(Ok(ModelEvent::ReasoningTextDelta {
                delta: "thinking until token cap".to_owned(),
            }));
            Vec::new()
        }
    };
    let response = ModelResponse::new(outputs, FinishReason::Length, None)
        .with_finish_detail(Some(FinishDetail::MaxOutputTokens));
    events.push(Ok(ModelEvent::Completed { response }));
    events
}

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

#[tokio::test]
async fn agent_continues_bounded_times_on_length_truncation_and_preserves_partial_text() {
    let provider = ScriptedModelProvider::new(vec![
        length_truncated_step(Some("First part. ")),
        length_truncated_step(None),
        vec![Ok(completed_text_event("Second part."))],
    ]);
    let runtime = runtime_with_tool(
        "length-continuation-recovers",
        provider.clone(),
        ScriptedToolExecutor::succeeding_text("unused"),
    );

    let result = run_turn(
        &runtime,
        StepInput::user_text("write a long answer").expect("valid input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(8).expect("valid config"),
    )
    .await
    .expect("turn should complete");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.model_turns_run(), 3);
    assert_eq!(result.final_output(), Some("Second part."));

    let recorded_texts: Vec<&str> = result
        .events()
        .iter()
        .filter_map(|e| match &e.payload {
            RuntimeJournalPayload::AssistantOutputRecorded { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        recorded_texts,
        vec!["First part. ", "Second part."],
        "partial text must be durably preserved and empty length-truncated turns must not record empty text"
    );

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 3);
    let cont1 = volatile_loop_control_texts(&requests[1]);
    assert_eq!(cont1.len(), 1);
    assert!(cont1[0].contains("Continue seamlessly"));
    assert!(!any_loop_control_in_prefix(&requests[1]));

    let cont2 = volatile_loop_control_texts(&requests[2]);
    assert_eq!(cont2.len(), 1);
    assert!(cont2[0].contains("before producing visible output"));
    assert!(!any_loop_control_in_prefix(&requests[2]));
}

#[tokio::test]
async fn agent_fails_with_model_length_after_continuation_budget_exhausted() {
    let provider = ScriptedModelProvider::new(vec![
        length_truncated_step(Some("chunk 1 ")),
        length_truncated_step(Some("chunk 2 ")),
        length_truncated_step(Some("chunk 3 ")),
        vec![Ok(completed_text_event("unreachable"))],
    ]);
    let runtime = runtime_with_tool(
        "length-continuation-exhausted",
        provider.clone(),
        ScriptedToolExecutor::succeeding_text("unused"),
    );

    let result = run_turn(
        &runtime,
        StepInput::user_text("keep writing").expect("valid input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(8).expect("valid config"),
    )
    .await
    .expect("turn should stop cleanly");

    match result.status() {
        AgentLoopStatus::Failed { diagnostic } => assert_eq!(diagnostic.code(), "model_length"),
        other => panic!("expected Failed(model_length), got {other:?}"),
    }
    assert_eq!(result.model_turns_run(), 3);
    assert_eq!(provider.recorded_requests().len(), 3);

    // Zero-continuation config fails immediately on first length truncation.
    let zero_provider = ScriptedModelProvider::new(vec![
        length_truncated_step(Some("cut immediately")),
        vec![Ok(completed_text_event("unreachable"))],
    ]);
    let zero_rt = runtime_with_tool(
        "length-continuation-disabled",
        zero_provider.clone(),
        ScriptedToolExecutor::succeeding_text("unused"),
    );
    let zero_res = run_turn(
        &zero_rt,
        StepInput::user_text("write").expect("valid input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(4)
            .expect("valid config")
            .with_max_length_continuations(0),
    )
    .await
    .expect("turn should stop");
    assert!(matches!(
        zero_res.status(),
        AgentLoopStatus::Failed { diagnostic } if diagnostic.code() == "model_length"
    ));
    assert_eq!(zero_provider.recorded_requests().len(), 1);

    // Direct Runtime::step() preserves model_length failure semantics.
    let direct_rt = runtime_with_tool(
        "length-direct-step",
        ScriptedModelProvider::new(vec![length_truncated_step(Some("cut"))]),
        ScriptedToolExecutor::succeeding_text("unused"),
    );
    let mut stream = direct_rt
        .step(
            StepInput::user_text("direct").expect("valid input"),
            StepContext::new(CancellationToken::new()),
        )
        .expect("step starts");
    let mut direct_events = Vec::new();
    while let Some(event) = stream.next().await {
        direct_events.push(event);
    }
    assert!(direct_events.iter().any(|e| matches!(
        &e.payload,
        RuntimeJournalPayload::Failed { diagnostic } if diagnostic.code() == "model_length"
    )));
}

#[tokio::test]
async fn length_truncation_with_pending_tool_calls_still_fails_closed() {
    let call = model_tool_call_with_arguments("tc1", "search_notes", json!({"query": "partial"}));
    let provider = ScriptedModelProvider::new(vec![
        vec![
            Ok(ModelEvent::ToolCallRequested { call: call.clone() }),
            Ok(ModelEvent::Completed {
                response: ModelResponse::new(
                    vec![ModelOutput::tool_call(call)],
                    FinishReason::Length,
                    None,
                ),
            }),
        ],
        vec![Ok(completed_text_event("must never continue"))],
    ]);
    let executor = ScriptedToolExecutor::succeeding_text("must never run");
    let runtime = runtime_with_tool(
        "length-truncation-tool-fail-closed",
        provider.clone(),
        executor.clone(),
    );

    let result = run_turn(
        &runtime,
        StepInput::user_text("run tool").expect("valid input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(8).expect("valid config"),
    )
    .await
    .expect("turn should stop cleanly");

    match result.status() {
        AgentLoopStatus::Failed { diagnostic } => assert_eq!(diagnostic.code(), "model_length"),
        other => panic!("expected Failed(model_length), got {other:?}"),
    }
    assert!(
        executor.calls().is_empty(),
        "truncated tool call must never be executed"
    );
    assert_eq!(provider.recorded_requests().len(), 1);
}
