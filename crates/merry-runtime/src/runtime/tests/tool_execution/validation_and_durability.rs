use crate::{
    FileSessionStore, RuntimeError, SessionTranscriptItem,
    runtime::{
        Runtime,
        tests::support::{
            common::{RuntimeSessionStateTestExt, session_id},
            tool_executors::{
                CancelDuringRuntimeControlExecutor, ProposingToolExecutor, SuccessfulToolExecutor,
            },
            tool_helpers::{
                event_kind_names_for_tool_execution, policy_tool_spec,
                register_policy_pending_registered_tool,
                register_policy_pending_registered_tool_with_builder, register_policy_pending_tool,
                required_query_tool_spec, resolved_artifact_json, resolved_tool_result,
            },
        },
    },
    session_store::SessionStoreCommitPause,
    tool::{RegisteredTool, ToolActionKind, ToolExecutionContext, ToolExecutionOutcome},
    tool_input_validation::{MAX_EXPECTED_PROPERTIES, MAX_TOOL_VALIDATION_ERROR_BYTES},
};
use merry_core::{
    PendingToolCall, RuntimeJournalPayload, ToolCallArguments, ToolCallId, ToolCallResultStatus,
    ToolInputSchema, ToolName, ToolSpec, TrajectoryRecordStatus,
};
use schemars::Schema;
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "current_thread")]
async fn tool_execution_persists_trajectory_before_returning_events() {
    let temp = tempfile::tempdir().expect("tempdir");
    let pause = SessionStoreCommitPause::new();
    let store = FileSessionStore::new(temp.path()).with_commit_pause_for_tests(pause.clone());
    let session = "runtime-tool-trajectory-savepoint";
    let resume_store = store.clone();
    let executor = SuccessfulToolExecutor::new();
    let (runtime, pending) = register_policy_pending_registered_tool_with_builder(
        session,
        "trajectory_tool",
        "trajectory-tool-call",
        RegisteredTool::read_only(policy_tool_spec("trajectory_tool"), Arc::new(executor)),
        |builder| builder.session_store(store).build(),
    )
    .await;
    let call_id = pending.id().clone();
    let expected_call_id = call_id.clone();
    let task_runtime = runtime.clone();
    let task = tokio::spawn(async move {
        task_runtime
            .execute_tool_call(&call_id, ToolExecutionContext::default())
            .await
    });

    pause.wait_until_committed().await;
    assert!(!task.is_finished());
    pause.resume();
    let events = task
        .await
        .expect("tool execution task joins")
        .expect("tool execution succeeds");
    assert!(
        events.iter().any(|event| {
            matches!(
                event.payload,
                RuntimeJournalPayload::ToolCallResolved { .. }
            )
        }),
        "tool call resolves"
    );

    let resumed = Runtime::builder(session_id(session))
        .resume_from_store(resume_store)
        .await
        .expect("runtime resumes after tool savepoint");
    let transcript = resumed
        .session_transcript()
        .await
        .expect("transcript resumes");
    let result_index = transcript
        .iter()
        .position(|item| {
            matches!(
                item,
                SessionTranscriptItem::ToolResult {
                    call_id: id,
                    result,
                    ..
                } if id == &expected_call_id && result.status() == ToolCallResultStatus::Succeeded
            )
        })
        .expect("resolved tool result resumes");
    let snapshot = resumed
        .trajectory_snapshot()
        .await
        .expect("trajectory snapshot reads");
    let tool_record = snapshot
        .records()
        .iter()
        .find(|record| record.tool_call_id() == Some(&expected_call_id))
        .expect("tool trajectory record resumes");
    assert_eq!(tool_record.status(), TrajectoryRecordStatus::Succeeded);
    // Resume seeds the trajectory from transcript order. The end sequence is
    // that item's position, not the live journal event sequence.
    assert_eq!(
        tool_record.end_sequence(),
        Some(u64::try_from(result_index).expect("result index fits") + 1)
    );
}

async fn execute_invalid_schema_call(
    session_name: &str,
    spec: ToolSpec,
    arguments: serde_json::Value,
) -> (merry_core::ToolCallResult, serde_json::Value, usize) {
    let executor = SuccessfulToolExecutor::new();
    let pending = PendingToolCall::new(
        ToolCallId::new("call-invalid-schema").expect("valid tool call id"),
        spec.name().clone(),
        ToolCallArguments::try_from(arguments).expect("valid JSON object arguments"),
    );
    let runtime = Runtime::builder(session_id(session_name))
        .register_tool(RegisteredTool::read_only(spec, Arc::new(executor.clone())))
        .build()
        .expect("runtime should build");
    {
        let mut session = runtime.inner.session.lock().await;
        session.record_session_started_if_needed();
        session
            .record_test_tool_call_pending(pending.clone())
            .expect("pending call should record");
    }
    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("invalid tool arguments should resolve as a failed tool result");
    assert_eq!(
        event_kind_names_for_tool_execution(&events),
        ["ToolCallResolved"]
    );
    assert!(runtime.pending_tool_calls().await.is_empty());
    let result = resolved_tool_result(&events).clone();
    let payload = resolved_artifact_json(&runtime, &result, "schema failure").await;
    (result, payload, executor.call_count())
}

#[tokio::test(flavor = "current_thread")]
async fn registered_tool_arguments_are_validated_before_execution() {
    let (result, payload, calls) = execute_invalid_schema_call(
        "runtime-tool-input-schema-invalid",
        required_query_tool_spec("validated_tool"),
        json!({}),
    )
    .await;

    assert_eq!(calls, 0);
    assert_eq!(result.status(), ToolCallResultStatus::Failed);
    assert_eq!(
        result
            .diagnostic()
            .expect("schema failure should carry diagnostic")
            .code(),
        "tool_input_schema_invalid"
    );
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["tool"], "validated_tool");
    assert_eq!(payload["error"]["code"], "tool_input_schema_invalid");
    assert!(
        payload["error"]["violations"]
            .as_array()
            .expect("schema failure should list violations")
            .iter()
            .any(|violation| violation["message"]
                .as_str()
                .is_some_and(|message| message.contains("query")))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn tool_input_schema_invalid_enumerates_required_and_valid_properties() {
    let schema = Schema::try_from(json!({
        "type": "object",
        "$defs": { "Mode": { "type": "string", "enum": ["a", "b"] } },
        "properties": {
            "query": { "type": "string" },
            "mode": { "$ref": "#/$defs/Mode" },
            "limit": { "type": ["integer", "null"] },
            "dry_run": { "type": "boolean" },
            "tags": { "type": "array", "items": { "type": "string" } },
            "options": { "type": "object" },
            "cwd": { "anyOf": [{ "type": "null" }, { "type": "string" }] }
        },
        "required": ["query", "mode"],
        "additionalProperties": false
    }))
    .expect("schema is valid");
    let spec = ToolSpec::new(
        ToolName::new("rich_tool").expect("valid tool name"),
        "Rich schema tool",
        ToolInputSchema::new(schema).expect("valid tool schema"),
    )
    .expect("valid tool spec");

    let (result, payload, calls) = execute_invalid_schema_call(
        "runtime-tool-schema-enumerates",
        spec.clone(),
        json!({ "bogus": true }),
    )
    .await;

    assert_eq!(calls, 0);
    assert_eq!(result.status(), ToolCallResultStatus::Failed);
    assert_eq!(payload["expected"]["required"], json!(["mode", "query"]));
    assert_eq!(payload["expected"]["additional_properties"], json!(false));
    assert_eq!(
        payload["expected"]["properties"],
        json!({
            "cwd": "string",
            "dry_run": "boolean",
            "limit": "integer",
            "mode": "enum(a|b)",
            "options": "object",
            "query": "string",
            "tags": "array<string>",
        })
    );
    let err_msg = payload["error"]["message"].as_str().expect("error message");
    assert!(err_msg.contains("expected parameters:"), "{err_msg}");
    assert!(err_msg.contains("query") && err_msg.contains("mode"));

    let (_, type_payload, type_calls) = execute_invalid_schema_call(
        "runtime-tool-schema-type-mismatch",
        spec,
        json!({ "query": "ok", "mode": "a", "limit": "wrong" }),
    )
    .await;
    assert_eq!(type_calls, 0);
    assert_eq!(
        type_payload["expected"]["required"],
        json!(["mode", "query"])
    );
    assert!(
        !type_payload["error"]["message"]
            .as_str()
            .expect("error message")
            .contains("expected parameters:")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn tool_input_schema_summary_caps_large_mcp_schemas() {
    let props: serde_json::Map<String, serde_json::Value> = (0..50)
        .map(|i| (format!("param_{i:02}"), json!({ "type": "string" })))
        .collect();
    let spec = ToolSpec::new(
        ToolName::new("large_mcp_tool").expect("valid tool name"),
        "Large MCP schema tool",
        ToolInputSchema::new(
            Schema::try_from(json!({
                "type": "object",
                "properties": props,
                "required": ["param_49", "param_48"]
            }))
            .expect("schema"),
        )
        .expect("tool input schema"),
    )
    .expect("tool spec");

    let (_, payload, calls) =
        execute_invalid_schema_call("runtime-tool-large-mcp-cap", spec, json!({})).await;
    assert_eq!(calls, 0);
    assert_eq!(payload["expected"]["additional_properties"], json!(true));
    assert_eq!(
        payload["expected"]["required"],
        json!(["param_48", "param_49"])
    );
    let expected_props = payload["expected"]["properties"]
        .as_object()
        .expect("expected properties object");
    assert_eq!(expected_props.len(), MAX_EXPECTED_PROPERTIES);
    assert!(expected_props.contains_key("param_48") && expected_props.contains_key("param_49"));
    assert!(payload.to_string().len() <= MAX_TOOL_VALIDATION_ERROR_BYTES);

    // Pathological oversized property names still stay bounded by MAX_TOOL_VALIDATION_ERROR_BYTES.
    let huge_props: serde_json::Map<String, serde_json::Value> = (0..32)
        .map(|i| {
            (
                format!("k_{i:02}_{}", "x".repeat(180)),
                json!({ "type": "string" }),
            )
        })
        .collect();
    let huge_spec = ToolSpec::new(
        ToolName::new("oversized_mcp_tool").expect("valid tool name"),
        "Oversized MCP schema tool",
        ToolInputSchema::new(
            Schema::try_from(json!({
                "type": "object",
                "properties": huge_props,
                "required": ["missing_req"]
            }))
            .expect("schema"),
        )
        .expect("tool input schema"),
    )
    .expect("tool spec");
    let (_, huge_payload, _) =
        execute_invalid_schema_call("runtime-tool-oversized-cap", huge_spec, json!({})).await;
    assert!(huge_payload.to_string().len() <= MAX_TOOL_VALIDATION_ERROR_BYTES);
}

#[test]
fn runtime_builder_precompiles_registered_tool_input_schema() {
    let schema = Schema::try_from(json!({ "type": "not-a-json-schema-type" }))
        .expect("test schema should be a JSON object");
    let spec = ToolSpec::new(
        ToolName::new("invalid_schema_tool").expect("valid tool name"),
        "Invalid schema test tool",
        ToolInputSchema::new(schema).expect("tool input schema only checks object shape"),
    )
    .expect("tool spec should build before runtime schema compilation");

    let result = Runtime::builder(session_id("runtime-tool-input-schema-precompile"))
        .register_tool(RegisteredTool::read_only(
            spec,
            Arc::new(SuccessfulToolExecutor::new()),
        ))
        .build();
    let error = match result {
        Ok(_) => panic!("runtime should reject invalid registered tool schema"),
        Err(error) => error,
    };

    assert!(matches!(
        error,
        RuntimeError::InvalidToolInputSchema { ref name, .. }
            if name.as_str() == "invalid_schema_tool"
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn runtime_control_tool_resolves_even_if_token_is_cancelled_during_execution() {
    let executor = CancelDuringRuntimeControlExecutor::new();
    let (runtime, pending) = register_policy_pending_tool(
        "runtime-policy-runtime-control-cancel-race",
        "policy_control",
        "call-runtime-control",
        ToolActionKind::RuntimeControl,
        executor.clone(),
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("runtime control outcome should survive in-flight cancellation");

    assert_eq!(executor.call_count(), 1);
    assert!(executor.token_seen().is_cancelled());
    assert_eq!(
        event_kind_names_for_tool_execution(&events),
        ["ToolCallResolved"]
    );
    let result = resolved_tool_result(&events);
    assert_eq!(result.status(), merry_core::ToolCallResultStatus::Succeeded);
    assert!(runtime.pending_tool_calls().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn preflight_outcome_must_be_failed_to_resolve_without_policy_bypass() {
    let executor = ProposingToolExecutor::with_preflight_outcome(
        ToolExecutionOutcome::succeeded_text("must not bypass policy\n"),
    );
    let tool = RegisteredTool::new(
        policy_tool_spec("policy_write_preflight_success"),
        Arc::new(executor.clone()),
        ToolActionKind::WorkspaceWrite,
    )
    .with_action_proposal();
    let (runtime, pending) = register_policy_pending_registered_tool(
        "runtime-policy-preflight-success-rejected",
        "policy_write_preflight_success",
        "call-preflight-success-rejected",
        tool,
    )
    .await;

    let error = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect_err("successful preflight outcome must not bypass action policy");

    match error {
        RuntimeError::Core { source } => assert!(
            source.to_string().contains("preflight tool outcome"),
            "unexpected core error: {source}"
        ),
        other => panic!("expected core validation error, got {other:?}"),
    }
    assert_eq!(executor.propose_count(), 1);
    assert_eq!(executor.execute_count(), 0);
    assert_eq!(
        runtime
            .pending_tool_calls()
            .await
            .iter()
            .map(|call| call.id().as_str().to_owned())
            .collect::<Vec<_>>(),
        vec![pending.id().as_str().to_owned()]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn pre_cancelled_denied_tool_execution_keeps_pending_without_artifact() {
    let executor = SuccessfulToolExecutor::new();
    let (runtime, pending) = register_policy_pending_tool(
        "runtime-policy-pre-cancel",
        "policy_pre_cancel",
        "call-policy-pre-cancel",
        ToolActionKind::WorkspaceWrite,
        executor.clone(),
    )
    .await;
    let sequence_before = runtime.inner.session.lock().await.next_sequence();
    let token = CancellationToken::new();
    token.cancel();

    let err = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::new(token))
        .await
        .expect_err("pre-cancelled denied tool should not resolve");

    assert!(matches!(
        err,
        crate::RuntimeError::ToolExecutionCancelled { call_id, .. }
            if call_id == *pending.id()
    ));
    assert_eq!(executor.call_count(), 0);
    assert_eq!(runtime.pending_tool_calls().await, vec![pending.clone()]);
    assert_eq!(
        runtime.inner.session.lock().await.next_sequence(),
        sequence_before
    );
    assert!(
        runtime
            .read_tool_output(pending.id())
            .await
            .expect("tool output query succeeds")
            .is_none(),
        "pre-cancelled policy denial must not record tool output"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancelling_before_proposal_commit_keeps_pending_without_result_artifact() {
    let executor = ProposingToolExecutor::cancelling();
    let tool = RegisteredTool::new(
        policy_tool_spec("policy_proposal_cancel"),
        Arc::new(executor.clone()),
        ToolActionKind::WorkspaceWrite,
    )
    .with_action_proposal();
    let (runtime, pending) = register_policy_pending_registered_tool(
        "runtime-policy-proposal-cancel",
        "policy_proposal_cancel",
        "call-policy-proposal-cancel",
        tool,
    )
    .await;
    let sequence_before = runtime.inner.session.lock().await.next_sequence();
    let token = CancellationToken::new();
    let execute_runtime = runtime.clone();
    let execute_call_id = pending.id().clone();
    let execute_token = token.clone();

    let handle = tokio::spawn(async move {
        execute_runtime
            .execute_tool_call(&execute_call_id, ToolExecutionContext::new(execute_token))
            .await
    });
    tokio::task::yield_now().await;
    assert_eq!(executor.propose_count(), 1);

    token.cancel();
    let err = handle
        .await
        .expect("proposal cancellation task should not panic")
        .expect_err("cancelled proposal should not resolve");

    assert!(matches!(
        err,
        crate::RuntimeError::ToolExecutionCancelled { call_id, .. }
            if call_id == *pending.id()
    ));
    assert_eq!(executor.execute_count(), 0);
    assert_eq!(runtime.pending_tool_calls().await, vec![pending.clone()]);
    assert_eq!(
        runtime.inner.session.lock().await.next_sequence(),
        sequence_before
    );
    assert!(
        runtime
            .read_tool_output(pending.id())
            .await
            .expect("tool output query succeeds")
            .is_none(),
        "cancelled proposal must not record tool output"
    );
}
