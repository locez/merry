use futures_util::stream;
use merry_core::{
    ModelUsage, PendingToolCall, ProviderName, RuntimeEvent, SessionId, ToolInputSchema, ToolName,
    ToolOutputStream, ToolSpec,
};
use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelMessageRole,
    ModelName, ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse,
    ModelRetryPolicy, ModelStreamContext, ModelToolCall, ModelToolCallId, ToolArguments,
};
use merry_runtime::{
    AcceptedLocalWorkspaceProcessAdmission, Agent, AgentLoopStatus, FinalOutputContract,
    PermissionAdmissionContext, PermissionAdmissionDecision, PermissionAdmissionError,
    PermissionAdmissionFuture, PermissionAdmissionSource, PermissionRequest, PermissionReviewMode,
    ProcessActionIntent, ProcessExitStatus, ProcessRunner, ProcessRunnerContext,
    ProcessRunnerFuture, ProcessRunnerOutput, RegisteredTool, Runtime, StepContext, StepInput,
    ToolExecutionContext, ToolExecutionError, ToolExecutionOutcome, ToolExecutor,
    ToolExecutorFuture, TurnRequest, process_command_tool,
};
use schemars::Schema;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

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
    /// Emits `Started`, then waits for `release` (or cancel) before returning `events`.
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
                .unwrap_or_else(|| ProviderStep::Events(vec![Ok(text_event("fallback"))]));
            match step {
                ProviderStep::Events(events) => {
                    Ok(Box::pin(stream::iter(events)) as ModelEventStream)
                }
                ProviderStep::SetupError(err) => Err(err),
                ProviderStep::DelayedEvents { delay, events } => {
                    tokio::select! {
                        () = context.cancellation_token().cancelled() => {
                            Err(ModelError::Cancelled)
                        }
                        () = tokio::time::sleep(delay) => {
                            Ok(Box::pin(stream::iter(events)) as ModelEventStream)
                        }
                    }
                }
                ProviderStep::Gated {
                    started,
                    release,
                    events,
                } => {
                    started.notify_one();
                    tokio::select! {
                        () = context.cancellation_token().cancelled() => {
                            Err(ModelError::Cancelled)
                        }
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
        "properties": {
            "summary": {
                "type": "string",
                "description": "Short final summary."
            }
        },
        "required": ["summary"],
        "additionalProperties": false
    }))
    .expect("valid schema");
    FinalOutputContract::new(ToolInputSchema::new(schema).expect("valid contract schema"))
        .expect("valid contract")
}

/// Parallel-safe tool requiring `count` concurrent callers to arrive at a barrier.
pub(crate) struct BarrierTool {
    barrier: Arc<Barrier>,
}

impl BarrierTool {
    pub(crate) fn registered(name: &str, count: usize) -> RegisteredTool {
        RegisteredTool::read_only(
            query_tool_spec(name),
            Arc::new(Self {
                barrier: Arc::new(Barrier::new(count)),
            }),
        )
        .with_parallel_safe_execution()
    }
}

impl ToolExecutor for BarrierTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            self.barrier.wait().await;
            Ok(ToolExecutionOutcome::succeeded_text(format!(
                "parallel-ok:{}",
                call.id()
            )))
        })
    }
}

/// Tool that signals `entered` and waits until `release` or cancellation (ignores `steer_notify`).
#[derive(Clone)]
pub(crate) struct GatedTool {
    pub(crate) entered: Arc<Notify>,
    pub(crate) release: Arc<Notify>,
}

impl GatedTool {
    pub(crate) fn new() -> Self {
        Self {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn registered(&self, name: &str) -> RegisteredTool {
        RegisteredTool::read_only(query_tool_spec(name), Arc::new(self.clone()))
    }
}

impl ToolExecutor for GatedTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            self.entered.notify_one();
            tokio::select! {
                () = context.cancellation_token().cancelled() => Err(ToolExecutionError::Cancelled),
                () = self.release.notified() => {
                    Ok(ToolExecutionOutcome::succeeded_text(format!("completed:{}", call.id())))
                }
            }
        })
    }
}

pub(crate) fn run_process_tool() -> RegisteredTool {
    process_command_tool(
        ToolName::new("run_process").expect("valid tool name"),
        "Execute a test process",
    )
    .expect("process tool builds")
}

/// Fake `ProcessRunner` emitting live stdout chunks via `output_sink` to prove `ToolCallOutputDelta`.
pub(crate) struct StreamingChunkProcessRunner {
    pub(crate) chunks: Vec<&'static str>,
}

impl ProcessRunner for StreamingChunkProcessRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        Box::pin(async move {
            let mut stdout = String::new();
            for chunk in &self.chunks {
                stdout.push_str(chunk);
                if let Some(sink) = context.output_sink() {
                    sink.emit(ToolOutputStream::Stdout, chunk.as_bytes());
                }
            }
            Ok(ProcessRunnerOutput::new(
                &intent,
                ProcessExitStatus::Exited(0),
                stdout,
                false,
                String::new(),
                false,
            )
            .expect("valid process output"))
        })
    }
}

pub(crate) fn extract_user_texts(request: &ModelRequest) -> Vec<String> {
    request
        .messages()
        .iter()
        .filter(|m| m.role() == ModelMessageRole::User)
        .map(|m| m.content().as_text().to_owned())
        .collect()
}

pub(crate) fn has_state(
    events: &[RuntimeEvent],
    expected: merry_core::InteractiveRunState,
) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            RuntimeEvent::InteractiveRunStateChanged { state } if *state == expected
        )
    })
}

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
        let r = agent
            .run_turn(TurnRequest::new(
                StepInput::user_text(&seed).expect("seed"),
                StepContext::new(CancellationToken::new()),
            ))
            .await
            .expect("seed turn");
        assert_eq!(r.status(), &AgentLoopStatus::Completed);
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

/// Tool that sleeps for `delay` (cancelling cooperatively on `cancellation_token`).
pub(crate) struct DelayedTool {
    pub(crate) delay: Duration,
}

impl ToolExecutor for DelayedTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        let delay = self.delay;
        Box::pin(async move {
            tokio::select! {
                () = context.cancellation_token().cancelled() => Err(ToolExecutionError::Cancelled),
                () = tokio::time::sleep(delay) => {
                    Ok(ToolExecutionOutcome::succeeded_text(format!("done:{}", call.id())))
                }
            }
        })
    }
}

/// Host permission source that approves after `delay` and counts review calls.
pub(crate) struct DelayedPermissionSource {
    delay: Duration,
    calls: Arc<AtomicUsize>,
}

impl DelayedPermissionSource {
    pub(crate) fn new(delay: Duration) -> Self {
        Self {
            delay,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PermissionAdmissionSource for DelayedPermissionSource {
    fn review<'a>(
        &'a self,
        _request: PermissionRequest,
        context: PermissionAdmissionContext,
    ) -> PermissionAdmissionFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let delay = self.delay;
        Box::pin(async move {
            tokio::select! {
                () = context.cancellation_token().cancelled() => {
                    Err(PermissionAdmissionError::Cancelled)
                }
                () = tokio::time::sleep(delay) => {
                    Ok(PermissionAdmissionDecision::approved("host approved after wait"))
                }
            }
        })
    }
}

/// Tool that always returns an infrastructure error (`AbortOnInfrastructure` tests).
pub(crate) struct FailingInfraTool;

impl ToolExecutor for FailingInfraTool {
    fn execute<'a>(
        &'a self,
        _call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async { Err(ToolExecutionError::infrastructure("backend down")) })
    }
}
