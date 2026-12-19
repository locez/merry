use super::{
    CapturingChildFactory, FakeModelProvider, ProviderChildFactory, assert_no_noisy_keys,
    gated_text_factory, manager, outcome_json, pending_call, text_event, tool_call_event,
};
use crate::subagent::tools::{SUBAGENT_INVALID_ARGUMENTS_CODE, SUBAGENT_SPAWN_REJECTED_CODE};
use crate::{
    SendSubagentMessageOutcome, SendSubagentMessageToolOutput, SpawnSubagentsToolOutput,
    SubagentConfig, SubagentManager, SubagentStatusLabel, SubagentTaskSpec, ToolExecutionContext,
    ToolExecutor, WaitMode,
    subagent::tools::{
        CancelSubagentsExecutor, SendSubagentMessageExecutor, SpawnSubagentsExecutor,
        WaitSubagentsExecutor,
    },
    subagent::{
        CANCEL_SUBAGENTS_TOOL_NAME, SEND_SUBAGENT_MESSAGE_TOOL_NAME, SPAWN_SUBAGENTS_TOOL_NAME,
        WAIT_SUBAGENTS_TOOL_NAME, completion_notification_text,
    },
};
use merry_core::{ErrorInfo, SessionId, ToolCallResultStatus};
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "current_thread")]
async fn spawn_tool_returns_slim_output_and_preserves_task_input() {
    let factory = Arc::new(CapturingChildFactory::default());
    let executor = SpawnSubagentsExecutor::new(manager(factory.clone()));
    let call = pending_call(
        SPAWN_SUBAGENTS_TOOL_NAME,
        json!({
            "tasks": [{
                "task": "Review the runtime module.",
                "name": "Runtime review",
                "role": "coder",
                "working_dir": "crates/merry-runtime",
                "write_scope": ["tmp/subagent-output"],
                "reasoning_effort": "low"
            }]
        }),
    );

    let outcome = executor
        .execute(call, ToolExecutionContext::default())
        .await
        .expect("spawn execution succeeds");
    let raw = outcome_json(&outcome);
    assert_no_noisy_keys(&raw);

    let output: SpawnSubagentsToolOutput = serde_json::from_value(raw).expect("structured");
    let captured = factory.inputs();

    assert_eq!(output.spawned.len(), 1);
    assert!(output.rejected.is_empty());
    assert_eq!(output.spawned[0].name.as_deref(), Some("Runtime review"));
    assert_eq!(output.spawned[0].role.as_deref(), Some("coder"));
    assert_eq!(output.spawned[0].write_scope, vec!["tmp/subagent-output"]);
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].task.display_name(), Some("Runtime review"));
    assert_eq!(captured[0].task.max_model_turns(), None);
    assert!(!captured[0].task.max_model_turns_is_explicit());
    assert_eq!(
        captured[0].task.working_dir(),
        Some(std::path::Path::new("crates/merry-runtime"))
    );
    assert_eq!(
        captured[0].task.write_scope(),
        &[PathBuf::from("tmp/subagent-output")]
    );
    assert_eq!(
        captured[0].workspace_scope.write_scope(),
        &[PathBuf::from("tmp/subagent-output")]
    );
    assert_eq!(
        captured[0].task.reasoning_effort().map(|e| e.as_str()),
        Some("low")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_tool_returns_failed_outcome_when_all_tasks_are_rejected() {
    let factory = Arc::new(CapturingChildFactory::default());
    let manager = SubagentManager::runtime_controlled(
        SessionId::new("spawn-all-rejected").expect("valid session id"),
        SubagentConfig::default(),
        factory.clone(),
        false,
    );
    let executor = SpawnSubagentsExecutor::new(manager);
    let call = pending_call(
        SPAWN_SUBAGENTS_TOOL_NAME,
        json!({"tasks": [{"task": "This must not start."}]}),
    );

    let outcome = executor
        .execute(call, ToolExecutionContext::default())
        .await
        .expect("rejected spawn resolves as failed tool outcome");
    assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
    assert_eq!(
        outcome.diagnostic().expect("diag").code(),
        SUBAGENT_SPAWN_REJECTED_CODE
    );
    let payload = outcome_json(&outcome);
    assert!(payload["spawned"].as_array().expect("spawned").is_empty());
    assert_eq!(payload["rejected"].as_array().map(Vec::len), Some(1));
    assert!(factory.inputs().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_tool_uses_manager_configured_default_max_model_turns() {
    let factory = Arc::new(CapturingChildFactory::default());
    let config = SubagentConfig::default()
        .with_max_model_turns(Some(2048))
        .expect("positive limit");
    let manager = SubagentManager::new(
        SessionId::new("configured-default").expect("valid session id"),
        config,
        factory.clone(),
    );
    let executor = SpawnSubagentsExecutor::new(manager.clone());
    let call = pending_call(
        SPAWN_SUBAGENTS_TOOL_NAME,
        json!({ "tasks": [{"task": "Use the configured model-turn limit."}] }),
    );

    let outcome = executor
        .execute(call, ToolExecutionContext::default())
        .await
        .expect("spawn succeeds");
    let output: SpawnSubagentsToolOutput =
        serde_json::from_value(outcome_json(&outcome)).expect("parses");
    let agent_id = output.spawned[0].agent_id.clone();

    assert_eq!(factory.inputs()[0].task.max_model_turns(), None);
    assert!(!factory.inputs()[0].task.max_model_turns_is_explicit());
    let state = manager.inner.state.lock().await;
    assert_eq!(
        state
            .agents
            .get(&agent_id)
            .expect("agent")
            .task
            .max_model_turns(),
        Some(2048)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_tool_uses_distinct_agent_scoped_child_session_ids() {
    let factory = Arc::new(CapturingChildFactory::default());
    let executor = SpawnSubagentsExecutor::new(manager(factory.clone()));
    let call = pending_call(
        SPAWN_SUBAGENTS_TOOL_NAME,
        json!({
            "tasks": [
                { "task": "Inspect one file." },
                { "task": "Inspect another file." }
            ]
        }),
    );

    executor
        .execute(call, ToolExecutionContext::default())
        .await
        .expect("spawn succeeds");
    let captured = factory.inputs();
    assert_eq!(captured.len(), 2);
    let (first, second) = (
        captured[0].session_id.as_str(),
        captured[1].session_id.as_str(),
    );
    assert_ne!(first, second);
    assert_eq!(
        Some(first),
        captured[0].agent_id.as_ref().map(|id| id.as_str())
    );
    assert_eq!(
        Some(second),
        captured[1].agent_id.as_ref().map(|id| id.as_str())
    );
    assert!(!first.starts_with("parent-agent-") && !second.starts_with("parent-agent-"));
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_tool_rejects_invalid_and_removed_arguments() {
    let executor = SpawnSubagentsExecutor::new(manager(Arc::new(CapturingChildFactory::default())));
    for arguments in [
        json!({ "tasks": [{ "task": " " }] }),
        json!({ "tasks": [{ "task": "Bad path.", "write_scope": ["../secret"] }] }),
        json!({ "tasks": [{ "task": "Bad control path.", "write_scope": ["bad\npath"] }] }),
        json!({ "tasks": [{ "task": "Bad effort.", "reasoning_effort": "bad\neffort" }] }),
        json!({ "tasks": [{ "task": "Legacy field.", "display_name": "old" }] }),
        json!({ "tasks": [{ "task": "Legacy field.", "allowed_tools": ["read_file"] }] }),
        json!({ "tasks": [{ "task": "Legacy field.", "context_files": ["src/lib.rs"] }] }),
        json!({ "tasks": [{ "task": "Legacy field." }], "max_concurrency": 1 }),
    ] {
        let outcome = executor
            .execute(
                pending_call(SPAWN_SUBAGENTS_TOOL_NAME, arguments),
                ToolExecutionContext::default(),
            )
            .await
            .expect("invalid input resolves as failed tool outcome");
        let payload = outcome_json(&outcome);
        assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            outcome.diagnostic().expect("diag").code(),
            SUBAGENT_INVALID_ARGUMENTS_CODE
        );
        assert_eq!(payload["ok"], false);
        assert_eq!(payload["error"]["code"], SUBAGENT_INVALID_ARGUMENTS_CODE);
        assert!(payload["recovery"].get("tool_name_contract").is_none());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn tolerant_deserialization_handles_sentinels_single_task_and_singular_agent_id() {
    let factory = Arc::new(CapturingChildFactory::default());
    let mgr = manager(factory.clone());
    let outcome = SpawnSubagentsExecutor::new(mgr.clone())
        .execute(
            pending_call(
                SPAWN_SUBAGENTS_TOOL_NAME,
                json!({
                    "task": "Inspect single task shorthand.",
                    "name": "null",
                    "role": "explore",
                    "working_dir": "\"crates/merry-runtime\"",
                    "write_scope": "undefined"
                }),
            ),
            ToolExecutionContext::default(),
        )
        .await
        .expect("tolerant spawn succeeds");
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    let output: SpawnSubagentsToolOutput =
        serde_json::from_value(outcome_json(&outcome)).expect("parses");
    assert_eq!(output.spawned.len(), 1);
    assert_eq!(output.spawned[0].name, None);
    assert_eq!(output.spawned[0].role.as_deref(), Some("explore"));
    assert_eq!(
        factory.inputs()[0].task.working_dir(),
        Some(std::path::Path::new("crates/merry-runtime"))
    );
    let agent_id = output.spawned[0].agent_id.clone();

    let wait_outcome = WaitSubagentsExecutor::new(mgr.clone())
        .execute(
            pending_call(
                WAIT_SUBAGENTS_TOOL_NAME,
                json!({ "agent_id": agent_id.as_str(), "timeout_secs": 0 }),
            ),
            ToolExecutionContext::default(),
        )
        .await
        .expect("singular wait succeeds");
    assert_eq!(wait_outcome.status(), ToolCallResultStatus::Succeeded);

    let cancel_outcome = CancelSubagentsExecutor::new(mgr)
        .execute(
            pending_call(
                CANCEL_SUBAGENTS_TOOL_NAME,
                json!({ "agent_id": agent_id.as_str() }),
            ),
            ToolExecutionContext::default(),
        )
        .await
        .expect("singular cancel succeeds");
    assert_eq!(cancel_outcome.status(), ToolCallResultStatus::Succeeded);
}

#[tokio::test(flavor = "current_thread")]
async fn plan_mode_blocks_non_read_only_roles_and_explicit_write_scope_via_factory_trait() {
    let factory = Arc::new(CapturingChildFactory::with_read_only_roles(&["explore"]));
    let executor = SpawnSubagentsExecutor::new(manager(factory.clone()));
    let plan_ctx = ToolExecutionContext::default().with_plan_mode_read_only(true);

    for blocked_args in [
        json!({ "tasks": [{ "task": "Default role blocked in plan mode." }] }),
        json!({ "tasks": [{ "task": "Explicit coder blocked.", "role": "coder" }] }),
        json!({ "tasks": [{ "task": "Explicit write scope blocked.", "role": "explore", "write_scope": ["src"] }] }),
    ] {
        let outcome = executor
            .execute(
                pending_call(SPAWN_SUBAGENTS_TOOL_NAME, blocked_args),
                plan_ctx.clone(),
            )
            .await
            .expect("plan mode check resolves");
        assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            outcome.diagnostic().map(ErrorInfo::code),
            Some("plan_mode_read_only")
        );
        let message = outcome_json(&outcome)["message"]
            .as_str()
            .expect("msg")
            .to_owned();
        assert!(message.contains("role") && message.contains("write_scope"));
    }

    let allowed = executor
        .execute(
            pending_call(
                SPAWN_SUBAGENTS_TOOL_NAME,
                json!({
                    "tasks": [{
                        "task": "Read-only exploration in plan mode.",
                        "role": "explore",
                        "working_dir": "crates/merry-runtime"
                    }]
                }),
            ),
            plan_ctx,
        )
        .await
        .expect("read-only role succeeds in plan mode");
    assert_eq!(allowed.status(), ToolCallResultStatus::Succeeded);
    let captured = factory.inputs();
    assert_eq!(captured.len(), 1);
    assert!(captured[0].task.write_scope().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_wait_hands_off_to_background_on_interrupt_without_cancelling_child() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mgr = manager(gated_text_factory(
        Some(Arc::clone(&started)),
        Arc::clone(&release),
        &["first pass complete", "second pass after wake"],
    ));
    let spawn_executor = SpawnSubagentsExecutor::new(mgr.clone());

    let parent_turn_token = CancellationToken::new();
    let interrupt_task = tokio::spawn({
        let token = parent_turn_token.clone();
        let started = Arc::clone(&started);
        async move {
            started.notified().await;
            tokio::task::yield_now().await;
            token.cancel();
        }
    });

    let outcome = spawn_executor
        .execute(
            pending_call(
                SPAWN_SUBAGENTS_TOOL_NAME,
                json!({
                    "wait": "all",
                    "tasks": [{ "task": "Run gated work.", "role": "explore" }]
                }),
            ),
            ToolExecutionContext::new(parent_turn_token),
        )
        .await
        .expect("interrupted foreground wait hands off instead of failing");
    interrupt_task.await.expect("interrupt task");

    let output: SpawnSubagentsToolOutput =
        serde_json::from_value(outcome_json(&outcome)).expect("parses");
    let handoff = output
        .background_handoff
        .expect("foreground wait interrupt produces background_handoff");
    assert_eq!(handoff.reason, "parent_turn_interrupted");
    assert!(handoff.message.contains("NOT cancelled"));
    let agent_id = output.spawned[0].agent_id.clone();

    release.notify_one();
    let waited = mgr
        .wait(std::slice::from_ref(&agent_id), WaitMode::All, None)
        .await
        .expect("child completes in background");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert!(waited.agents[0].raw_output_bytes > 0);

    let notification = completion_notification_text(&waited.agents);
    assert!(notification.contains("<subagent-notification>"));
    assert!(notification.contains("first pass complete"));
    assert!(notification.contains("send_subagent_message"));
    assert!(!notification.contains("stats:") && !notification.contains("summary:"));

    // Pre-release second step so wake completes immediately.
    release.notify_one();
    let wake_outcome = SendSubagentMessageExecutor::new(mgr)
        .execute(
            pending_call(
                SEND_SUBAGENT_MESSAGE_TOOL_NAME,
                json!({
                    "agent_id": agent_id.as_str(),
                    "message": "Now do pass two.",
                    "wait": true
                }),
            ),
            ToolExecutionContext::default(),
        )
        .await
        .expect("wake succeeds");
    let wake_raw = outcome_json(&wake_outcome);
    assert_no_noisy_keys(&wake_raw);
    let wake_output: SendSubagentMessageToolOutput =
        serde_json::from_value(wake_raw).expect("parses");
    assert_eq!(wake_output.outcome, SendSubagentMessageOutcome::Woken);
    assert_eq!(wake_output.status, Some(SubagentStatusLabel::Completed));
    assert_eq!(
        wake_output.wait_result.expect("wait_result").agents[0]
            .conclusion
            .as_deref(),
        Some("second pass after wake")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn send_subagent_message_auto_renews_blocked_max_turns_child_without_extra_turns() {
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_event("call-dangling", "read_file", json!({})))],
        vec![Ok(tool_call_event(
            "call-after-wake",
            "read_file",
            json!({}),
        ))],
        vec![Ok(text_event("recovered with auto-renewed turns"))],
    ]));
    let mgr = manager(Arc::new(
        ProviderChildFactory::new(provider).with_noop_tool("read_file"),
    ));
    let agent_id = mgr
        .spawn(
            vec![SubagentTaskSpec::new("Work with 1 turn budget.", Some(1)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();
    let blocked = mgr
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait");
    assert_eq!(blocked.agents[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(
        blocked.agents[0].diagnostics.as_ref().map(ErrorInfo::code),
        Some("subagent_max_model_turns_reached")
    );

    let wake_outcome = SendSubagentMessageExecutor::new(mgr)
        .execute(
            pending_call(
                SEND_SUBAGENT_MESSAGE_TOOL_NAME,
                json!({
                    "agent_id": agent_id.as_str(),
                    "message": "Continue and finish.",
                    "wait": true
                }),
            ),
            ToolExecutionContext::default(),
        )
        .await
        .expect("wake blocked child succeeds");
    let wake_raw = outcome_json(&wake_outcome);
    assert_no_noisy_keys(&wake_raw);
    let wake_output: SendSubagentMessageToolOutput =
        serde_json::from_value(wake_raw).expect("parses");
    assert_eq!(wake_output.outcome, SendSubagentMessageOutcome::Woken);
    assert_eq!(wake_output.status, Some(SubagentStatusLabel::Completed));
    assert_eq!(
        wake_output.wait_result.expect("wait_result").agents[0]
            .conclusion
            .as_deref(),
        Some("recovered with auto-renewed turns")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn subagent_snapshot_captures_measurable_output_rate_without_leaking_to_tool_output() {
    use merry_llm::{
        FinishReason, ModelEvent, ModelOutput, ModelOutputProgress, ModelResponse, Usage,
    };

    let provider = Arc::new(FakeModelProvider::new_turns(vec![vec![
        Ok(ModelEvent::OutputProgress {
            progress: Some(ModelOutputProgress::new(1_600, Duration::from_secs(8))),
        }),
        Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("measured throughput")],
                FinishReason::Stop,
                Some(Usage::new(100, 400)),
            ),
        }),
    ]]));
    let mgr = manager(Arc::new(ProviderChildFactory::new(provider)));
    let agent_id = mgr
        .spawn(
            vec![SubagentTaskSpec::new("Measure rate.", Some(2)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();

    let wait_outcome = WaitSubagentsExecutor::new(mgr.clone())
        .execute(
            pending_call(
                WAIT_SUBAGENTS_TOOL_NAME,
                json!({ "agent_ids": [agent_id.as_str()], "mode": "all" }),
            ),
            ToolExecutionContext::default(),
        )
        .await
        .expect("wait succeeds");
    assert_no_noisy_keys(&outcome_json(&wait_outcome));

    let snapshot = mgr.snapshot().await;
    assert_eq!(snapshot.len(), 1);
    let rate = snapshot[0]
        .last_output_rate
        .expect("snapshot must retain child's measurable output rate");
    assert_eq!(rate.tokens_per_second(), Some(50.0));
}
