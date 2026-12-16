use crate::support::{
    events::{event_kind_names, public_event_kind_names},
    models::{
        ScriptedModelProvider, completed_text_event, completed_tool_call_batch_event,
        completed_tool_call_event, model_tool_call, model_tool_call_with_arguments,
    },
    runtime::{run_turn, runtime_with_provider, runtime_with_tool, start_session, start_turn},
    tools::{ScriptedToolExecutor, final_output_contract},
};
use futures_util::StreamExt;
use merry_core::{InteractiveRunState, RuntimeEvent, ToolCallResultStatus};
use merry_llm::ModelInputItem;
use merry_runtime::{
    AgentError, AgentLoopBlockedReason, AgentLoopConfig, AgentLoopConfigError, AgentLoopStatus,
    AgentRunMessage, FINAL_OUTPUT_TOOL_NAME, RuntimeError, StepContext, StepInput,
};
use serde_json::json;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "current_thread")]
async fn run_agent_loop_stream_completes_final_output_without_continuation_budget() {
    let provider = ScriptedModelProvider::new(vec![vec![Ok(completed_tool_call_event(
        model_tool_call_with_arguments(
            "call-final",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "Order A123 shipped."}),
        ),
    ))]]);
    let runtime = runtime_with_provider("agent-loop-stream-final-output-budget", provider);
    let mut stream = start_turn(
        &runtime,
        StepInput::user_text("Return structured order status.").expect("valid step input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(1)
            .expect("valid non-zero budget")
            .with_final_output_contract(final_output_contract()),
    )
    .expect("agent loop stream should start");

    let mut events = Vec::new();
    loop {
        match stream
            .next_message()
            .await
            .expect("agent run message should be readable")
        {
            Some(AgentRunMessage::Event(event)) => events.push(event),
            Some(AgentRunMessage::ToolInvocations { .. }) => {
                panic!("agent run emitted an unexpected host tool batch")
            }
            Some(_) => panic!("agent run emitted an unsupported message"),
            None => break,
        }
    }
    let result = stream.result().await.expect("stream should produce result");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.model_turns_run(), 1);
    assert_eq!(
        result
            .final_output_json()
            .expect("structured final output should be recorded")
            .json(),
        r#"{"summary":"Order A123 shipped."}"#
    );
    assert_eq!(
        public_event_kind_names(&events)
            .into_iter()
            .filter(|name| *name != "InteractiveRunStateChanged")
            .collect::<Vec<_>>(),
        [
            "SessionStarted",
            "StepStarted",
            "ToolCallStarted",
            "FinalOutputRecorded",
        ]
    );
}

#[test]
fn structured_output_retries_are_opt_in() {
    assert_eq!(
        AgentLoopConfig::default()
            .structured_output_retry_policy()
            .max_retries(),
        0
    );
}

#[tokio::test(flavor = "current_thread")]
async fn agent_loop_completes_when_model_calls_final_output_tool() {
    let provider = ScriptedModelProvider::new(vec![vec![Ok(completed_tool_call_event(
        model_tool_call_with_arguments(
            "call-final",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "Order A123 shipped."}),
        ),
    ))]]);
    let runtime = runtime_with_provider("agent-loop-final-output", provider);

    let result = run_turn(
        &runtime,
        StepInput::user_text("Return structured order status.").expect("valid step input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::default().with_final_output_contract(final_output_contract()),
    )
    .await
    .expect("agent loop should run");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.model_turns_run(), 1);
    assert_eq!(
        result
            .final_output_json()
            .expect("structured final output should be recorded")
            .json(),
        r#"{"summary":"Order A123 shipped."}"#
    );
    assert_eq!(
        event_kind_names(result.events()),
        [
            "SessionStarted",
            "StepStarted",
            "ToolCallPending",
            "FinalOutputRecorded",
        ]
    );
    assert!(runtime.pending_tool_calls().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn agent_loop_imports_final_output_contract_from_step_context() {
    let provider = ScriptedModelProvider::new(vec![vec![Ok(completed_tool_call_event(
        model_tool_call_with_arguments(
            "call-context-final",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "context contract"}),
        ),
    ))]]);
    let runtime = runtime_with_provider("agent-loop-context-final-output", provider);

    let result = run_turn(
        &runtime,
        StepInput::user_text("Return structured order status.").expect("valid step input"),
        StepContext::new(CancellationToken::new())
            .with_final_output_contract(final_output_contract()),
        AgentLoopConfig::default(),
    )
    .await
    .expect("context final-output contract should be applied");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert!(result.final_output_json().is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn agent_loop_rejects_duplicate_final_output_contract_sources() {
    let provider = ScriptedModelProvider::new(vec![vec![Ok(completed_text_event("unused"))]]);
    let runtime = runtime_with_provider("agent-loop-duplicate-final-output", provider.clone());

    let error = run_turn(
        &runtime,
        StepInput::user_text("Return structured order status.").expect("valid step input"),
        StepContext::new(CancellationToken::new())
            .with_final_output_contract(final_output_contract()),
        AgentLoopConfig::default().with_final_output_contract(final_output_contract()),
    )
    .await
    .expect_err("duplicate final-output contracts should be rejected");

    assert!(matches!(
        error,
        AgentError::Config {
            source: AgentLoopConfigError::FinalOutputContractConfiguredTwice,
        }
    ));
    assert!(provider.recorded_requests().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn final_output_tool_call_is_not_replayed_into_next_step_transcript() {
    let provider = ScriptedModelProvider::new(vec![
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments(
                "call-final",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"summary": "Order A123 shipped."}),
            ),
        ))],
        vec![Ok(completed_text_event("next answer"))],
    ]);
    let runtime = runtime_with_provider("agent-loop-final-output-then-next-step", provider.clone());

    let result = run_turn(
        &runtime,
        StepInput::user_text("Return structured order status.").expect("valid step input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::default()
            .with_final_output_contract(final_output_contract())
            .with_structured_output_retry_policy(merry_runtime::StructuredOutputRetryPolicy::new(
                1,
            )),
    )
    .await
    .expect("agent loop should run");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert!(runtime.pending_tool_calls().await.is_empty());

    let next_step = runtime
        .step(
            StepInput::user_text("Handle the next request.").expect("valid step input"),
            StepContext::new(CancellationToken::new()),
        )
        .expect("next step should start");
    let next_events = next_step.collect::<Vec<_>>().await;

    assert_eq!(
        event_kind_names(&next_events),
        ["StepStarted", "AssistantOutputRecorded", "StepCompleted"]
    );

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .input()
            .iter()
            .all(|item| matches!(item, ModelInputItem::Message(_))),
        "runtime final-output tool calls must not be replayed into later provider input"
    );
    assert!(requests[1].continuations().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_final_output_tool_arguments_retry_as_failed_tool_result() {
    let provider = ScriptedModelProvider::new(vec![
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments("call-final-invalid", FINAL_OUTPUT_TOOL_NAME, json!({})),
        ))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments(
                "call-final-valid",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"summary": "Order A123 shipped."}),
            ),
        ))],
    ]);
    let runtime = runtime_with_provider("agent-loop-final-output-invalid-retry", provider.clone());

    let result = run_turn(
        &runtime,
        StepInput::user_text("Return structured order status.").expect("valid step input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::default()
            .with_final_output_contract(final_output_contract())
            .with_structured_output_retry_policy(merry_runtime::StructuredOutputRetryPolicy::new(
                1,
            )),
    )
    .await
    .expect("agent loop should run");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.model_turns_run(), 2);
    assert_eq!(
        result
            .final_output_json()
            .expect("structured final output should be recorded")
            .json(),
        r#"{"summary":"Order A123 shipped."}"#
    );
    assert_eq!(
        event_kind_names(result.events()),
        [
            "SessionStarted",
            "StepStarted",
            "ToolCallPending",
            "ToolCallResolved",
            "StepStarted",
            "ToolCallPending",
            "FinalOutputRecorded",
        ]
    );
    assert!(runtime.pending_tool_calls().await.is_empty());

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].continuations().len(), 1);
    let continuation = &requests[1].continuations()[0];
    assert_eq!(continuation.call().id().as_str(), "call-final-invalid");
    assert_eq!(continuation.result().status(), ToolCallResultStatus::Failed);
    assert_eq!(
        continuation
            .result()
            .diagnostic()
            .expect("schema failure should carry diagnostic")
            .code(),
        "tool_input_schema_invalid"
    );
    assert!(
        continuation
            .result()
            .content()
            .as_str()
            .contains("tool_input_schema_invalid")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn agent_loop_executes_runtime_tool_before_final_output_tool() {
    let provider = ScriptedModelProvider::new(vec![
        vec![Ok(completed_tool_call_event(model_tool_call(
            "call-search",
            "search_notes",
        )))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments(
                "call-final",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"summary": "Order A123 shipped."}),
            ),
        ))],
    ]);
    let executor = ScriptedToolExecutor::succeeding_text("search result\n");
    let runtime = runtime_with_tool("agent-loop-tool-then-final-output", provider, executor);

    let result = run_turn(
        &runtime,
        StepInput::user_text("Search notes and return structured status.")
            .expect("valid step input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::default().with_final_output_contract(final_output_contract()),
    )
    .await
    .expect("agent loop should run");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.model_turns_run(), 2);
    assert_eq!(
        result
            .final_output_json()
            .expect("structured final output should be recorded")
            .json(),
        r#"{"summary":"Order A123 shipped."}"#
    );
    assert_eq!(
        event_kind_names(result.events()),
        [
            "SessionStarted",
            "StepStarted",
            "ToolCallPending",
            "ToolCallResolved",
            "StepStarted",
            "ToolCallPending",
            "FinalOutputRecorded",
        ]
    );
    assert!(runtime.pending_tool_calls().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn agent_loop_rejects_final_output_mixed_with_other_tool_calls_before_execution() {
    let provider =
        ScriptedModelProvider::new(vec![vec![Ok(completed_tool_call_batch_event(vec![
            model_tool_call("call-search", "search_notes"),
            model_tool_call_with_arguments(
                "call-final",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"summary": "Order A123 shipped."}),
            ),
        ]))]]);
    let executor = ScriptedToolExecutor::succeeding_text("search result\n");
    let runtime = runtime_with_tool(
        "agent-loop-mixed-final-output-batch",
        provider,
        executor.clone(),
    );

    let result = run_turn(
        &runtime,
        StepInput::user_text("Search notes and return structured status.")
            .expect("valid step input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::default().with_final_output_contract(final_output_contract()),
    )
    .await
    .expect("protocol failure should be returned as loop status");

    assert_eq!(
        result.status(),
        &AgentLoopStatus::Failed {
            diagnostic: merry_core::ErrorInfo::new(
                "final_output_tool_batch_mixed",
                "final-output tool calls must be the only call in their model batch",
            )
            .expect("valid diagnostic"),
        }
    );
    assert!(executor.calls().is_empty());
    assert!(runtime.pending_tool_calls().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn agent_loop_blocks_text_completion_when_final_output_contract_is_active() {
    let provider =
        ScriptedModelProvider::new(vec![vec![Ok(completed_text_event("Order A123 shipped."))]]);
    let runtime = runtime_with_provider("agent-loop-final-output-text-blocked", provider);

    let result = run_turn(
        &runtime,
        StepInput::user_text("Return structured order status.").expect("valid step input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::default().with_final_output_contract(final_output_contract()),
    )
    .await
    .expect("agent loop should run");

    assert_eq!(
        result.status(),
        &AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::FinalOutputToolNotCalled,
        }
    );
    assert!(result.final_output().is_none());
    assert!(result.final_output_json().is_none());
}

fn configured_summary_contract(
    config: merry_runtime::StructuredOutputConfig,
) -> merry_runtime::FinalOutputContract {
    let schema = merry_core::ToolInputSchema::new(
        schemars::Schema::try_from(json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "string",
                    "description": "Short final summary."
                }
            },
            "required": ["summary"],
            "additionalProperties": false
        }))
        .expect("valid schema"),
    )
    .expect("valid input schema");
    merry_runtime::FinalOutputContract::with_config(schema, config).expect("valid contract")
}

fn native_capable_provider(
    steps: Vec<Vec<Result<merry_llm::ModelEvent, merry_llm::ModelError>>>,
) -> ScriptedModelProvider {
    ScriptedModelProvider::new(steps).with_capabilities(
        merry_llm::ModelCapabilities::new(true, true, false, true, None, None)
            .expect("valid capabilities")
            .with_structured_output(true)
            .with_json_object(true),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn native_schema_mode_validates_retries_preserves_prefix_hash_and_resets_across_session_turns()
 {
    let contract = configured_summary_contract(
        merry_runtime::StructuredOutputConfig::new()
            .with_mode(merry_runtime::StructuredOutputMode::NativeSchema),
    );
    let config = AgentLoopConfig::new(4)
        .expect("budget")
        .with_final_output_contract(contract.clone())
        .with_structured_output_retry_policy(merry_runtime::StructuredOutputRetryPolicy::new(1));

    // Step 1 emits raw delta + invalid JSON -> turn_volatile corrective retry -> step 2 records output.
    let stream_provider = native_capable_provider(vec![
        vec![
            Ok(merry_llm::ModelEvent::OutputTextDelta {
                delta: "bad-delta".to_owned(),
            }),
            Ok(completed_text_event("bad-delta")),
        ],
        vec![Ok(completed_text_event(r#"  {"summary": "stream ok"}  "#))],
    ]);
    let stream_runtime = runtime_with_provider("native-stream-retry", stream_provider.clone());
    let mut run = start_turn(
        &stream_runtime,
        StepInput::user_text("Summarize.").expect("input"),
        StepContext::new(CancellationToken::new()),
        config.clone(),
    )
    .expect("stream starts");
    let mut saw_raw_delta = false;
    let mut saw_native_recorded_event = false;
    while let Some(AgentRunMessage::Event(event)) = run.next_message().await.expect("msg") {
        match event {
            RuntimeEvent::AssistantMessageDelta { delta, .. } if delta == "bad-delta" => {
                saw_raw_delta = true;
            }
            RuntimeEvent::FinalOutputRecorded { call_id: None, .. } => {
                saw_native_recorded_event = true;
            }
            _ => {}
        }
    }
    let stream_result = run.result().await.expect("stream result");
    assert!(saw_raw_delta);
    assert!(saw_native_recorded_event);
    assert_eq!(stream_result.status(), &AgentLoopStatus::Completed);
    assert_eq!(stream_result.model_turns_run(), 2);
    assert!(stream_result.final_output().is_none());
    let recorded = stream_result.final_output_json().expect("recorded");
    assert_eq!(recorded.call_id(), None);
    assert_eq!(recorded.json(), r#"{"summary":"stream ok"}"#);
    let reqs = stream_provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].tools().is_empty());
    assert!(matches!(
        reqs[0].response_format(),
        Some(merry_llm::ModelResponseFormat::StructuredOutput(_))
    ));
    assert_eq!(reqs[0].stable_prefix_hash(), reqs[1].stable_prefix_hash());
    assert!(
        reqs[1]
            .turn_volatile_input()
            .iter()
            .any(|item| matches!(item, ModelInputItem::Message(msg) if msg.content().as_text().contains("merry_loop_control"))),
        "corrective retry must be injected in turn_volatile"
    );

    // Exhausted retries fail with structured_output_invalid.
    let fail_provider = native_capable_provider(vec![vec![Ok(completed_text_event("still bad"))]]);
    let fail_runtime = runtime_with_provider("native-exhausted", fail_provider);
    let failed = run_turn(
        &fail_runtime,
        StepInput::user_text("Summarize.").expect("input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(2)
            .expect("budget")
            .with_final_output_contract(contract),
    )
    .await
    .expect("loop returns terminal failed result");
    assert!(matches!(
        failed.status(),
        AgentLoopStatus::Failed { diagnostic } if diagnostic.code() == "structured_output_invalid"
    ));
    assert!(failed.final_output().is_none());
    assert!(failed.final_output_json().is_none());

    // Multi-turn session resets the structured-output retry counter on each fresh user turn.
    let session_provider = native_capable_provider(vec![
        vec![Ok(completed_text_event("not-json"))],
        vec![Ok(completed_text_event(r#"{"summary":"turn 1 ok"}"#))],
        vec![Ok(completed_text_event(r#"{"summary": 123}"#))],
        vec![Ok(completed_text_event(r#"{"summary":"turn 2 ok"}"#))],
    ]);
    let session_runtime = runtime_with_provider("native-session-reset", session_provider.clone());
    let (mut stream, input, control) = start_session(
        &session_runtime,
        StepContext::new(CancellationToken::new()),
        config,
    )
    .expect("session starts")
    .split();
    let _ = stream.next_event().await.expect("initial");
    let mut recorded_jsons = Vec::new();
    for prompt in ["turn 1", "turn 2"] {
        input.submit(prompt).await.expect("submit");
        let mut saw_recorded = false;
        loop {
            let event = tokio::time::timeout(Duration::from_secs(1), stream.next_event())
                .await
                .expect("no deadlock")
                .expect("healthy")
                .expect("open");
            match event {
                RuntimeEvent::FinalOutputRecorded { call_id, json, .. } => {
                    assert_eq!(call_id, None);
                    recorded_jsons.push(json);
                    saw_recorded = true;
                }
                RuntimeEvent::InteractiveRunStateChanged {
                    state: InteractiveRunState::WaitingForInput,
                } if saw_recorded => break,
                _ => {}
            }
        }
    }
    assert_eq!(
        recorded_jsons,
        vec![r#"{"summary":"turn 1 ok"}"#, r#"{"summary":"turn 2 ok"}"#]
    );
    assert_eq!(session_provider.recorded_requests().len(), 4);
    control.close().await.expect("close");
    stream.wait_until_closed().await.expect("closed");
}

#[tokio::test(flavor = "current_thread")]
async fn json_object_and_auto_modes_honor_capabilities_and_fail_closed_with_tools() {
    // JsonObject emits ModelResponseFormat::JsonObject and validates schema in runtime.
    let json_obj_provider =
        ScriptedModelProvider::new(vec![vec![Ok(completed_text_event(r#"{"summary":"ok"}"#))]]);
    let json_obj_runtime = runtime_with_provider("json-object-mode", json_obj_provider.clone());
    let json_obj_contract = configured_summary_contract(
        merry_runtime::StructuredOutputConfig::new()
            .with_mode(merry_runtime::StructuredOutputMode::JsonObject),
    );
    let json_obj_result = run_turn(
        &json_obj_runtime,
        StepInput::user_text("Return JSON.").expect("input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::default().with_final_output_contract(json_obj_contract.clone()),
    )
    .await
    .expect("json_object completes");
    assert_eq!(json_obj_result.status(), &AgentLoopStatus::Completed);
    assert!(json_obj_result.final_output().is_none());
    assert_eq!(
        json_obj_provider.recorded_requests()[0].response_format(),
        Some(&merry_llm::ModelResponseFormat::JsonObject)
    );

    // Auto with conservative capability=false falls back to Tool.
    let auto_contract = configured_summary_contract(
        merry_runtime::StructuredOutputConfig::new()
            .with_mode(merry_runtime::StructuredOutputMode::Auto),
    );
    let conservative_provider = ScriptedModelProvider::new(vec![vec![Ok(
        completed_tool_call_event(model_tool_call_with_arguments(
            "call-auto-tool",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "tool fallback"}),
        )),
    )]]);
    let conservative_runtime =
        runtime_with_provider("auto-conservative", conservative_provider.clone());
    let conservative_res = run_turn(
        &conservative_runtime,
        StepInput::user_text("Summarize.").expect("input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::default().with_final_output_contract(auto_contract.clone()),
    )
    .await
    .expect("auto fallback completes");
    assert_eq!(conservative_res.status(), &AgentLoopStatus::Completed);
    assert!(
        conservative_provider.recorded_requests()[0]
            .response_format()
            .is_none()
    );
    assert_eq!(
        conservative_provider.recorded_requests()[0].tools().len(),
        1
    );

    // Auto with capability=true and no regular tools picks NativeSchema.
    let capable_provider = native_capable_provider(vec![vec![Ok(completed_text_event(
        r#"{"summary":"native"}"#,
    ))]]);
    let capable_runtime = runtime_with_provider("auto-native", capable_provider.clone());
    let capable_res = run_turn(
        &capable_runtime,
        StepInput::user_text("Summarize.").expect("input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::default().with_final_output_contract(auto_contract),
    )
    .await
    .expect("auto native completes");
    assert_eq!(capable_res.status(), &AgentLoopStatus::Completed);
    assert!(capable_provider.recorded_requests()[0].tools().is_empty());
    assert!(matches!(
        capable_provider.recorded_requests()[0].response_format(),
        Some(merry_llm::ModelResponseFormat::StructuredOutput(_))
    ));

    // Explicit NativeSchema or JsonObject with registered regular tools fails closed at run start.
    for (mode, contract) in [
        (
            merry_runtime::StructuredOutputMode::NativeSchema,
            configured_summary_contract(
                merry_runtime::StructuredOutputConfig::new()
                    .with_mode(merry_runtime::StructuredOutputMode::NativeSchema),
            ),
        ),
        (
            merry_runtime::StructuredOutputMode::JsonObject,
            json_obj_contract,
        ),
    ] {
        let provider = native_capable_provider(Vec::new());
        let executor = ScriptedToolExecutor::succeeding_text("ok");
        let runtime = runtime_with_tool("native-with-tools-fail", provider.clone(), executor);
        let err = start_turn(
            &runtime,
            StepInput::user_text("Summarize.").expect("input"),
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default().with_final_output_contract(contract),
        )
        .err()
        .expect("explicit native mode with tools must fail closed");
        assert!(matches!(
            err,
            AgentError::Runtime {
                source: RuntimeError::AgentLoopConfig {
                    source: AgentLoopConfigError::NativeStructuredOutputWithTools { mode: actual }
                }
            } if actual == mode
        ));
        assert!(provider.recorded_requests().is_empty());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn tool_mode_retries_when_final_output_tool_is_not_called() {
    let provider = ScriptedModelProvider::new(vec![
        vec![Ok(completed_text_event("Plain text instead of tool call."))],
        vec![Ok(completed_tool_call_event(
            model_tool_call_with_arguments(
                "call-final-recovered",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"summary": "recovered"}),
            ),
        ))],
    ]);
    let runtime = runtime_with_provider("tool-not-called-retry", provider.clone());
    let result = run_turn(
        &runtime,
        StepInput::user_text("Return structured summary.").expect("input"),
        StepContext::new(CancellationToken::new()),
        AgentLoopConfig::new(4)
            .expect("budget")
            .with_final_output_contract(final_output_contract())
            .with_structured_output_retry_policy(merry_runtime::StructuredOutputRetryPolicy::new(
                1,
            )),
    )
    .await
    .expect("loop completes");

    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.model_turns_run(), 2);
    assert!(result.final_output().is_none());
    let recorded = result.final_output_json().expect("final output recorded");
    assert_eq!(
        recorded.call_id().map(merry_core::ToolCallId::as_str),
        Some("call-final-recovered")
    );
    assert_eq!(recorded.json(), r#"{"summary":"recovered"}"#);
    assert_eq!(provider.recorded_requests().len(), 2);
}
