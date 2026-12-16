pub(crate) use crate::unified_agent::support_stubs::{
    BarrierTool, DelayedPermissionSource, DelayedTool, EchoTool, FailingInfraTool,
    FakeApplyPatchTool, GatedTool, StreamingChunkProcessRunner, StuckBeforeModelHook,
    run_process_tool,
};
use futures_util::stream;
use merry_core::{
    AgentRunState, ModelUsage, ProviderName, RuntimeEvent, SessionId, ToolCallId, ToolInputSchema,
    ToolName, ToolOutput, ToolSpec,
};
use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelMessageRole,
    ModelName, ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse,
    ModelRetryPolicy, ModelStreamContext, ModelToolCall, ModelToolCallId, ToolArguments,
};
use merry_runtime::{
    AcceptedLocalWorkspaceProcessAdmission, Agent, AgentConfig, AgentControl, AgentError,
    AgentEventStream, AgentInput, AgentLoopStatus, AgentModelSelection, AgentRunMessage,
    AgentSettingsUpdate, AgentTurnResult, CitationCompactionPolicy, CompactionConfig,
    FinalOutputContract, PermissionAdmissionSource, PermissionReviewMode, Runtime,
    RuntimeHookHandler, RuntimeModelRole, StepContext, StepInput, TurnBudget, TurnRequest,
};
use schemars::Schema;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    num::NonZeroU64,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

pub(crate) const VALID_COMPACTION_JSON: &str = r#"{
  "confirmed_decisions": [],
  "rejected_approaches": [],
  "constraints_preferences_boundaries": [],
  "corrected_misunderstandings": [],
  "durable_conclusions": [
    {"id": "c1", "text": "Compacted history summary.", "refs": ["h0", "h1"]}
  ],
  "open_questions": [],
  "current_progress_and_next_steps": [],
  "exact_details": [],
  "handoffs": []
}"#;

pub(crate) const VALID_APPROVE_REVIEW_JSON: &str = r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"low","user_authorization":"high","rationale":"Explicitly authorized by test."}"#;

pub(crate) fn session_id(label: &str) -> SessionId {
    SessionId::new(label).expect("valid session id")
}

pub(crate) fn model_name() -> ModelName {
    ModelName::new("fake/unified-model").expect("valid model name")
}

pub(crate) fn text_event(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    }
}

pub(crate) fn text_event_with_usage(text: &str, input: u64, output: u64) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::text(text)],
            FinishReason::Stop,
            Some(ModelUsage::new(input, output)),
        ),
    }
}

pub(crate) fn tool_call(id: &str, name: &str, args: Value) -> ModelToolCall {
    ModelToolCall::new(
        ModelToolCallId::new(id).expect("valid tool call id"),
        ToolName::new(name).expect("valid tool name"),
        ToolArguments::try_from(args).expect("valid tool args"),
    )
}

pub(crate) fn tool_calls_event(calls: Vec<ModelToolCall>) -> ModelEvent {
    tool_calls_event_with_usage(calls, None)
}

pub(crate) fn tool_calls_event_with_usage(
    calls: Vec<ModelToolCall>,
    usage: Option<ModelUsage>,
) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(
            calls.into_iter().map(ModelOutput::tool_call).collect(),
            FinishReason::ToolCalls,
            usage,
        ),
    }
}

pub(crate) enum ProviderStep {
    Events(Vec<Result<ModelEvent, ModelError>>),
    SetupError(ModelError),
    DelayedEvents {
        delay: Duration,
        events: Vec<Result<ModelEvent, ModelError>>,
    },
    Gated {
        started: Arc<Notify>,
        release: Arc<Notify>,
        events: Vec<Result<ModelEvent, ModelError>>,
    },
}

#[derive(Clone)]
pub(crate) struct ScriptedProvider {
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    steps: Arc<Mutex<VecDeque<ProviderStep>>>,
}

impl ScriptedProvider {
    pub(crate) fn new(steps: Vec<ProviderStep>) -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            steps: Arc::new(Mutex::new(steps.into())),
        }
    }

    pub(crate) fn text_steps(texts: &[&str]) -> Self {
        Self::new(
            texts
                .iter()
                .map(|t| ProviderStep::Events(vec![Ok(text_event(t))]))
                .collect(),
        )
    }

    pub(crate) fn gated_first(
        started: Arc<Notify>,
        release: Arc<Notify>,
        first: &str,
        rest: &[&str],
    ) -> Self {
        let mut steps = vec![ProviderStep::Gated {
            started,
            release,
            events: vec![Ok(text_event(first))],
        }];
        steps.extend(
            rest.iter()
                .map(|t| ProviderStep::Events(vec![Ok(text_event(t))])),
        );
        Self::new(steps)
    }

    pub(crate) fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl ModelProvider for ScriptedProvider {
    fn name(&self) -> &ProviderName {
        static NAME: OnceLock<ProviderName> = OnceLock::new();
        NAME.get_or_init(|| ProviderName::new("unified-test-provider").expect("valid provider"))
    }

    fn capabilities(&self) -> &ModelCapabilities {
        static CAPABILITIES: OnceLock<ModelCapabilities> = OnceLock::new();
        CAPABILITIES.get_or_init(|| {
            ModelCapabilities::new(true, true, false, true, None, None).expect("valid capabilities")
        })
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            self.requests.lock().expect("requests lock").push(request);
            let step = self
                .steps
                .lock()
                .expect("steps lock")
                .pop_front()
                .unwrap_or_else(|| ProviderStep::Events(vec![Ok(text_event("done"))]));
            match step {
                ProviderStep::Events(events) => {
                    Ok(Box::pin(stream::iter(events)) as ModelEventStream)
                }
                ProviderStep::SetupError(err) => Err(err),
                ProviderStep::DelayedEvents { delay, events } => tokio::select! {
                    () = context.cancellation_token().cancelled() => Err(ModelError::Cancelled),
                    () = tokio::time::sleep(delay) => {
                        Ok(Box::pin(stream::iter(events)) as ModelEventStream)
                    }
                },
                ProviderStep::Gated {
                    started,
                    release,
                    events,
                } => {
                    started.notify_one();
                    tokio::select! {
                        () = context.cancellation_token().cancelled() => Err(ModelError::Cancelled),
                        () = release.notified() => {
                            Ok(Box::pin(stream::iter(events)) as ModelEventStream)
                        }
                    }
                }
            }
        })
    }
}

pub(crate) fn query_tool_spec(name: &str) -> ToolSpec {
    let schema = Schema::try_from(json!({
        "type": "object",
        "properties": { "query": { "type": "string" } },
        "required": ["query"]
    }))
    .expect("valid schema");
    ToolSpec::new(
        ToolName::new(name).expect("valid tool name"),
        "Test tool",
        ToolInputSchema::new(schema).expect("valid tool input schema"),
    )
    .expect("valid tool spec")
}

pub(crate) fn summary_contract() -> FinalOutputContract {
    let schema = Schema::try_from(json!({
        "type": "object",
        "properties": { "summary": { "type": "string", "description": "Short final summary." } },
        "required": ["summary"],
        "additionalProperties": false
    }))
    .expect("valid schema");
    FinalOutputContract::new(ToolInputSchema::new(schema).expect("valid contract schema"))
        .expect("valid contract")
}

pub(crate) fn simple_agent(id: &str, provider: ScriptedProvider) -> Agent {
    let runtime = Runtime::builder(session_id(id))
        .model_provider(Arc::new(provider), model_name())
        .build()
        .expect("runtime builds");
    Agent::new(runtime, AgentConfig::default())
}

pub(crate) fn turn_req(text: &str) -> TurnRequest {
    TurnRequest::new(
        StepInput::user_text(text).expect("valid user text"),
        StepContext::new(CancellationToken::new()),
    )
}

pub(crate) async fn run_text_turn(
    agent: &Agent,
    text: &str,
) -> Result<AgentTurnResult, AgentError> {
    agent.run_turn(turn_req(text)).await
}

pub(crate) async fn run_budgeted_turn(
    agent: &Agent,
    text: &str,
    budget: TurnBudget,
) -> Result<AgentTurnResult, AgentError> {
    agent.run_turn(turn_req(text).with_budget(budget)).await
}

pub(crate) async fn await_notified(notify: &Notify, label: &str) {
    timeout(Duration::from_secs(2), notify.notified())
        .await
        .expect(label);
}

pub(crate) async fn start_session_waiting(
    agent: &Agent,
) -> (AgentEventStream, AgentInput, AgentControl) {
    let (mut stream, input, control) = agent
        .start_session(StepContext::new(CancellationToken::new()))
        .expect("session starts")
        .split();
    let first = stream
        .next_event()
        .await
        .expect("stream error")
        .expect("waiting event");
    assert!(matches!(
        first,
        RuntimeEvent::AgentRunStateChanged {
            state: AgentRunState::WaitingForInput
        }
    ));
    (stream, input, control)
}

pub(crate) async fn drain_until_waiting(stream: &mut AgentEventStream) {
    while let Some(msg) = timeout(Duration::from_secs(2), stream.next_message())
        .await
        .expect("timed out waiting for WaitingForInput")
        .expect("session stream error")
    {
        if matches!(
            msg,
            AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput
            })
        ) {
            return;
        }
    }
    panic!("session stream closed before WaitingForInput");
}

pub(crate) async fn close_session(stream: &mut AgentEventStream, control: &AgentControl) {
    control.close().await.expect("session closes");
    stream
        .wait_until_closed()
        .await
        .expect("stream closes cleanly");
}

pub(crate) fn extract_user_texts(request: &ModelRequest) -> Vec<String> {
    request
        .messages()
        .iter()
        .filter(|m| m.role() == ModelMessageRole::User)
        .map(|m| m.content().as_text().to_owned())
        .collect()
}

pub(crate) fn has_state(events: &[RuntimeEvent], expected: AgentRunState) -> bool {
    events.iter().any(|e| {
        matches!(
            e,
            RuntimeEvent::AgentRunStateChanged { state } if *state == expected
        )
    })
}

pub(crate) async fn read_tool_json<T: DeserializeOwned>(runtime: &Runtime, call_id: &str) -> T {
    let raw = runtime
        .read_tool_output(&ToolCallId::new(call_id).expect("id"))
        .await
        .expect("read tool output")
        .expect("tool output recorded");
    let json_str = match raw {
        ToolOutput::Json { json } | ToolOutput::Text { text: json } => json,
    };
    serde_json::from_str(&json_str).expect("valid tool json")
}

pub(crate) fn retry_policy_20s() -> ModelRetryPolicy {
    ModelRetryPolicy::new(
        true,
        3,
        Duration::from_secs(20),
        Duration::from_secs(20),
        Duration::from_secs(60),
        false,
    )
    .expect("valid 20s retry policy")
}

pub(crate) async fn seed_compaction_ballast(agent: &Agent) {
    for seed in [
        format!("Old ballast.\n{}", "ballast ".repeat(24_000)),
        format!("Tail ballast.\n{}", "tail ".repeat(6_400)),
    ] {
        assert_eq!(
            run_text_turn(agent, &seed).await.expect("seed").status(),
            &AgentLoopStatus::Completed
        );
    }
}

pub(crate) fn build_permission_review_runtime(
    id: &str,
    provider: ScriptedProvider,
    mode: PermissionReviewMode,
    source: Option<Arc<dyn PermissionAdmissionSource>>,
) -> Runtime {
    let mut builder = Runtime::builder(session_id(id))
        .model_provider(Arc::new(provider), model_name())
        .register_tool(run_process_tool())
        .allow_accepted_local_workspace_process_actions(
            AcceptedLocalWorkspaceProcessAdmission::accept_host(),
            Arc::new(StreamingChunkProcessRunner {
                chunks: vec!["ok\n"],
            }),
        )
        .permission_review_mode(mode);
    if let Some(source) = source {
        builder = builder.permission_admission_source(source);
    }
    builder.build().expect("permission runtime builds")
}

pub(crate) async fn build_role_429_agent(
    id: &str,
    role: RuntimeModelRole,
    primary: ScriptedProvider,
    role_provider: ScriptedProvider,
    enable_auto_compact: bool,
    hook: Option<Arc<dyn RuntimeHookHandler>>,
) -> Agent {
    let runtime = match role {
        RuntimeModelRole::ApprovalReview => {
            build_permission_review_runtime(id, primary, PermissionReviewMode::Required, None)
        }
        RuntimeModelRole::ContextCompaction => {
            let mut b = Runtime::builder(session_id(id))
                .model_provider(Arc::new(primary), model_name())
                .context_window_tokens(NonZeroU64::new(64_000).expect("window"))
                .automatic_compaction(CompactionConfig::disabled());
            if let Some(h) = hook {
                b = b.hooks(h);
            }
            b.build().expect("compaction runtime builds")
        }
        _ => panic!("unsupported test role"),
    };
    let agent = Agent::new(runtime, AgentConfig::default());
    let mut update = AgentSettingsUpdate::default().with_role_model(
        role,
        Some(AgentModelSelection::new(
            Arc::new(role_provider),
            model_name(),
            retry_policy_20s(),
        )),
    );
    if role == RuntimeModelRole::ContextCompaction {
        seed_compaction_ballast(&agent).await;
        if enable_auto_compact {
            let policy = CitationCompactionPolicy::new(None, None, 1).expect("policy");
            update = update.with_automatic_compaction(CompactionConfig::enabled(policy));
        }
    }
    agent.apply_settings(update).await.expect("apply settings");
    agent
}
