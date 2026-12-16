use super::{
    CapturingChildFactory, GatedTextFactory, assert_no_noisy_keys, manager, outcome_json,
    pending_call,
};
use crate::subagent::tools::{SUBAGENT_INVALID_ARGUMENTS_CODE, SUBAGENT_SPAWN_REJECTED_CODE};
use crate::{
    Agent, ChildAgentFactory, ChildAgentInput, RegisteredTool, Runtime, RuntimeError,
    SendSubagentMessageOutcome, SendSubagentMessageToolOutput, SpawnSubagentsToolOutput,
    SubagentConfig, SubagentManager, SubagentStatusLabel, SubagentTaskSpec, ToolExecutionContext,
    ToolExecutionOutcome, ToolExecutor, WaitMode, child_agent_config,
    subagent::tools::{
        CancelSubagentsExecutor, SendSubagentMessageExecutor, SpawnSubagentsExecutor,
        WaitSubagentsExecutor,
    },
    subagent::{
        CANCEL_SUBAGENTS_TOOL_NAME, SEND_SUBAGENT_MESSAGE_TOOL_NAME, SPAWN_SUBAGENTS_TOOL_NAME,
        WAIT_SUBAGENTS_TOOL_NAME, completion_notification_text,
    },
};
use futures_util::stream;
use merry_core::{
    ErrorInfo, ProviderName, SessionId, ToolCallResultStatus, ToolInputSchema, ToolName, ToolSpec,
};
use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelName,
    ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse,
    ModelStreamContext, ModelToolCall, ModelToolCallId, ToolArguments,
};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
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
        .expect("spawn execution should succeed");
    let raw = outcome_json(&outcome);
    assert_no_noisy_keys(&raw);

    let output: SpawnSubagentsToolOutput =
        serde_json::from_value(raw).expect("spawn output is structured");
    let captured = factory.inputs();

    assert_eq!(output.spawned.len(), 1);
    assert!(output.rejected.is_empty());
    assert_eq!(output.spawned[0].name.as_deref(), Some("Runtime review"));
    assert_eq!(output.spawned[0].role.as_deref(), Some("coder"));
    assert_eq!(
        output.spawned[0].write_scope,
        vec!["tmp/subagent-output".to_owned()]
    );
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
        captured[0]
            .task
            .reasoning_effort()
            .map(|effort| effort.as_str()),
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
        .expect("rejected spawn should resolve as a failed tool outcome");

    assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
    assert_eq!(
        outcome
            .diagnostic()
            .expect("rejected spawn should include a diagnostic")
            .code(),
        SUBAGENT_SPAWN_REJECTED_CODE
    );
    let payload = outcome_json(&outcome);
    assert!(
        payload["spawned"]
            .as_array()
            .expect("spawned array")
            .is_empty()
    );
    assert_eq!(payload["rejected"].as_array().map(Vec::len), Some(1));
    assert!(factory.inputs().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_tool_uses_manager_configured_default_max_model_turns() {
    let factory = Arc::new(CapturingChildFactory::default());
    let config = SubagentConfig::default()
        .with_max_model_turns(Some(2048))
        .expect("positive child model-turn limit");
    let manager = SubagentManager::new(
        SessionId::new("configured-default").expect("valid session id"),
        config,
        factory.clone(),
    );
    let executor = SpawnSubagentsExecutor::new(manager.clone());
    let call = pending_call(
        SPAWN_SUBAGENTS_TOOL_NAME,
        json!({
            "tasks": [{"task": "Use the configured model-turn limit."}]
        }),
    );

    let outcome = executor
        .execute(call, ToolExecutionContext::default())
        .await
        .expect("spawn execution should succeed");
    let output: SpawnSubagentsToolOutput =
        serde_json::from_value(outcome_json(&outcome)).expect("spawn output parses");
    let agent_id = output.spawned[0].agent_id.clone();

    assert_eq!(factory.inputs()[0].task.max_model_turns(), None);
    assert!(!factory.inputs()[0].task.max_model_turns_is_explicit());
    let state = manager.inner.state.lock().await;
    assert_eq!(
        state
            .agents
            .get(&agent_id)
            .expect("spawned agent")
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
        .expect("spawn execution should succeed");
    let captured = factory.inputs();

    assert_eq!(captured.len(), 2);
    let first = captured[0].session_id.as_str();
    let second = captured[1].session_id.as_str();
    assert_ne!(first, second);
    assert_eq!(
        Some(first),
        captured[0].agent_id.as_ref().map(|id| id.as_str())
    );
    assert_eq!(
        Some(second),
        captured[1].agent_id.as_ref().map(|id| id.as_str())
    );
    assert!(!first.starts_with("parent-agent-"));
    assert!(!second.starts_with("parent-agent-"));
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
        let call = pending_call(SPAWN_SUBAGENTS_TOOL_NAME, arguments);
        let outcome = executor
            .execute(call, ToolExecutionContext::default())
            .await
            .expect("invalid input should resolve as failed tool outcome");
        let diagnostic = outcome
            .diagnostic()
            .expect("failed subagent arguments should include diagnostic");
        let payload = outcome_json(&outcome);

        assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
        assert_eq!(diagnostic.code(), SUBAGENT_INVALID_ARGUMENTS_CODE);
        assert_eq!(payload["ok"], false);
        assert_eq!(payload["error"]["code"], SUBAGENT_INVALID_ARGUMENTS_CODE);
        assert!(payload["recovery"].get("tool_name_contract").is_none());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn tolerant_deserialization_handles_sentinels_single_task_and_singular_agent_id() {
    let factory = Arc::new(CapturingChildFactory::default());
    let mgr = manager(factory.clone());
    let spawn_executor = SpawnSubagentsExecutor::new(mgr.clone());

    let spawn_call = pending_call(
        SPAWN_SUBAGENTS_TOOL_NAME,
        json!({
            "task": "Inspect single task shorthand.",
            "name": "null",
            "role": "explore",
            "working_dir": "\"crates/merry-runtime\"",
            "write_scope": "undefined"
        }),
    );
    let outcome = spawn_executor
        .execute(spawn_call, ToolExecutionContext::default())
        .await
        .expect("tolerant spawn should succeed");
    assert_eq!(outcome.status(), ToolCallResultStatus::Succeeded);
    let output: SpawnSubagentsToolOutput =
        serde_json::from_value(outcome_json(&outcome)).expect("spawn output parses");
    assert_eq!(output.spawned.len(), 1);
    assert_eq!(output.spawned[0].name, None);
    assert_eq!(output.spawned[0].role.as_deref(), Some("explore"));
    assert_eq!(
        factory.inputs()[0].task.working_dir(),
        Some(std::path::Path::new("crates/merry-runtime"))
    );
    let agent_id = output.spawned[0].agent_id.clone();

    let wait_executor = WaitSubagentsExecutor::new(mgr.clone());
    let wait_call = pending_call(
        WAIT_SUBAGENTS_TOOL_NAME,
        json!({ "agent_id": agent_id.as_str(), "timeout_secs": 0 }),
    );
    let wait_outcome = wait_executor
        .execute(wait_call, ToolExecutionContext::default())
        .await
        .expect("singular wait should succeed");
    assert_eq!(wait_outcome.status(), ToolCallResultStatus::Succeeded);

    let cancel_executor = CancelSubagentsExecutor::new(mgr);
    let cancel_call = pending_call(
        CANCEL_SUBAGENTS_TOOL_NAME,
        json!({ "agent_id": agent_id.as_str() }),
    );
    let cancel_outcome = cancel_executor
        .execute(cancel_call, ToolExecutionContext::default())
        .await
        .expect("singular cancel should succeed");
    assert_eq!(cancel_outcome.status(), ToolCallResultStatus::Succeeded);
}

#[tokio::test(flavor = "current_thread")]
async fn plan_mode_blocks_non_read_only_roles_and_explicit_write_scope_via_factory_trait() {
    let factory = Arc::new(CapturingChildFactory::with_read_only_roles(&["explore"]));
    let executor = SpawnSubagentsExecutor::new(manager(factory.clone()));
    let plan_ctx = ToolExecutionContext::default().with_plan_mode_read_only(true);

    for blocked_args in [
        json!({ "tasks": [{ "task": "Default role should be blocked in plan mode." }] }),
        json!({ "tasks": [{ "task": "Explicit coder blocked.", "role": "coder" }] }),
        json!({ "tasks": [{ "task": "Explicit write scope blocked.", "role": "explore", "write_scope": ["src"] }] }),
    ] {
        let outcome = executor
            .execute(
                pending_call(SPAWN_SUBAGENTS_TOOL_NAME, blocked_args.clone()),
                plan_ctx.clone(),
            )
            .await
            .expect("plan mode check resolves cleanly");
        assert_eq!(
            outcome.status(),
            ToolCallResultStatus::Failed,
            "expected plan_mode_read_only denial for {blocked_args}"
        );
        assert_eq!(
            outcome.diagnostic().map(ErrorInfo::code),
            Some("plan_mode_read_only")
        );
        let payload = outcome_json(&outcome);
        let message = payload["message"].as_str().expect("message present");
        assert!(message.contains("role"));
        assert!(message.contains("write_scope"));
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
        .expect("read-only role should succeed in plan mode");
    assert_eq!(allowed.status(), ToolCallResultStatus::Succeeded);
    let captured = factory.inputs();
    assert_eq!(captured.len(), 1);
    assert!(captured[0].task.write_scope().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_wait_hands_off_to_background_on_interrupt_without_cancelling_child() {
    let release = CancellationToken::new();
    let mgr = manager(Arc::new(GatedTextFactory::new(
        release.clone(),
        vec!["first pass complete", "second pass after wake"],
    )));
    let spawn_executor = SpawnSubagentsExecutor::new(mgr.clone());

    let parent_turn_token = CancellationToken::new();
    let interrupt_task = tokio::spawn({
        let token = parent_turn_token.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            token.cancel();
        }
    });

    let call = pending_call(
        SPAWN_SUBAGENTS_TOOL_NAME,
        json!({
            "wait": "all",
            "tasks": [{ "task": "Run gated work.", "role": "explore" }]
        }),
    );
    let outcome = spawn_executor
        .execute(call, ToolExecutionContext::new(parent_turn_token))
        .await
        .expect("interrupted foreground wait must hand off instead of failing");
    interrupt_task.await.expect("interrupt task");

    let output: SpawnSubagentsToolOutput =
        serde_json::from_value(outcome_json(&outcome)).expect("spawn output parses");
    let handoff = output
        .background_handoff
        .expect("foreground wait interrupt must produce background_handoff");
    assert_eq!(handoff.reason, "parent_turn_interrupted");
    assert!(handoff.message.contains("NOT cancelled"));
    let agent_id = output.spawned[0].agent_id.clone();

    release.cancel();
    let waited = mgr
        .wait(std::slice::from_ref(&agent_id), WaitMode::All, None)
        .await
        .expect("child should complete in background");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert!(waited.agents[0].raw_output_bytes > 0);

    let notification = completion_notification_text(&waited.agents);
    assert!(notification.contains("<subagent-notification>"));
    assert!(notification.contains("first pass complete"));
    assert!(notification.contains("send_subagent_message"));
    assert!(!notification.contains("stats:"));
    assert!(!notification.contains("summary:"));

    let send_executor = SendSubagentMessageExecutor::new(mgr);
    let wake_call = pending_call(
        SEND_SUBAGENT_MESSAGE_TOOL_NAME,
        json!({
            "agent_id": agent_id.as_str(),
            "message": "Now do pass two.",
            "wait": true
        }),
    );
    let wake_outcome = send_executor
        .execute(wake_call, ToolExecutionContext::default())
        .await
        .expect("send_subagent_message wake should succeed");
    let wake_raw = outcome_json(&wake_outcome);
    assert_no_noisy_keys(&wake_raw);
    let wake_output: SendSubagentMessageToolOutput =
        serde_json::from_value(wake_raw).expect("wake output parses");
    assert_eq!(wake_output.outcome, SendSubagentMessageOutcome::Woken);
    assert_eq!(wake_output.status, Some(SubagentStatusLabel::Completed));
    let wake_wait = wake_output.wait_result.expect("wait_result present");
    assert_eq!(
        wake_wait.agents[0].conclusion.as_deref(),
        Some("second pass after wake")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn send_subagent_message_auto_renews_blocked_max_turns_child_without_extra_turns() {
    struct NoopReadExecutor;
    impl ToolExecutor for NoopReadExecutor {
        fn execute<'a>(
            &'a self,
            _call: merry_core::PendingToolCall,
            _context: ToolExecutionContext,
        ) -> crate::ToolExecutorFuture<'a> {
            Box::pin(async move { Ok(ToolExecutionOutcome::succeeded_text("ok")) })
        }
    }

    #[derive(Clone)]
    struct ScriptedStepsProvider {
        steps: Arc<Mutex<Vec<ModelResponse>>>,
    }

    impl ModelProvider for ScriptedStepsProvider {
        fn name(&self) -> &ProviderName {
            static NAME: std::sync::OnceLock<ProviderName> = std::sync::OnceLock::new();
            NAME.get_or_init(|| ProviderName::new("blocked-wake-test").expect("valid"))
        }

        fn capabilities(&self) -> &ModelCapabilities {
            static CAPS: std::sync::OnceLock<ModelCapabilities> = std::sync::OnceLock::new();
            CAPS.get_or_init(|| {
                ModelCapabilities::new(true, true, false, true, None, None).expect("valid")
            })
        }

        fn stream_model<'a>(
            &'a self,
            _request: ModelRequest,
            _context: ModelStreamContext,
        ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
            let response = self.steps.lock().expect("steps lock").remove(0);
            Box::pin(async move {
                let event_stream =
                    stream::once(async move { Ok(ModelEvent::Completed { response }) });
                Ok(Box::pin(event_stream) as ModelEventStream)
            })
        }
    }

    struct BlockedChildFactory {
        steps: Arc<Mutex<Vec<ModelResponse>>>,
    }

    impl ChildAgentFactory for BlockedChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let tool_spec = ToolSpec::new(
                ToolName::new("read_file").expect("valid"),
                "Read text",
                ToolInputSchema::new(
                    schemars::Schema::try_from(json!({
                        "type": "object",
                        "properties": { "path": { "type": "string" } }
                    }))
                    .expect("valid schema"),
                )
                .expect("valid schema"),
            )
            .expect("valid spec");
            let runtime = Runtime::builder(input.session_id)
                .register_tool(RegisteredTool::read_only(
                    tool_spec,
                    Arc::new(NoopReadExecutor),
                ))
                .model_provider(
                    Arc::new(ScriptedStepsProvider {
                        steps: Arc::clone(&self.steps),
                    }),
                    ModelName::new("fake/child").expect("valid"),
                )
                .build()?;
            Ok(Agent::new(runtime, child_agent_config()))
        }
    }

    // Turn 1 hits explicit Rust max_model_turns=1 with a pending tool call (Blocked).
    // Waking via LLM send_subagent_message (no extra_model_turns) must reset the explicit
    // 1-turn cap, settle the dangling tool call, execute a follow-up tool call, and finish.
    let steps = Arc::new(Mutex::new(vec![
        ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new("call-dangling").expect("valid"),
                ToolName::new("read_file").expect("valid"),
                ToolArguments::try_from(json!({ "path": "src/lib.rs" })).expect("valid"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
        ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new("call-after-wake").expect("valid"),
                ToolName::new("read_file").expect("valid"),
                ToolArguments::try_from(json!({ "path": "src/main.rs" })).expect("valid"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
        ModelResponse::new(
            vec![ModelOutput::text("recovered with auto-renewed turns")],
            FinishReason::Stop,
            None,
        ),
    ]));
    let mgr = manager(Arc::new(BlockedChildFactory { steps }));
    let spawn = mgr
        .spawn(
            vec![SubagentTaskSpec::new("Work with 1 turn budget.", Some(1)).expect("valid task")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = spawn.spawned[0].agent_id.clone();
    let blocked = mgr
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait succeeds");
    assert_eq!(blocked.agents[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(
        blocked.agents[0].diagnostics.as_ref().map(ErrorInfo::code),
        Some("subagent_max_model_turns_reached")
    );

    let send_executor = SendSubagentMessageExecutor::new(mgr);
    let wake_call = pending_call(
        SEND_SUBAGENT_MESSAGE_TOOL_NAME,
        json!({
            "agent_id": agent_id.as_str(),
            "message": "Continue and finish.",
            "wait": true
        }),
    );
    let wake_outcome = send_executor
        .execute(wake_call, ToolExecutionContext::default())
        .await
        .expect("wake blocked child should succeed");
    let wake_raw = outcome_json(&wake_outcome);
    assert_no_noisy_keys(&wake_raw);
    let wake_output: SendSubagentMessageToolOutput =
        serde_json::from_value(wake_raw).expect("wake output parses");
    assert_eq!(wake_output.outcome, SendSubagentMessageOutcome::Woken);
    assert_eq!(wake_output.status, Some(SubagentStatusLabel::Completed));
    assert_eq!(
        wake_output.wait_result.expect("wait_result").agents[0]
            .conclusion
            .as_deref(),
        Some("recovered with auto-renewed turns")
    );
}
