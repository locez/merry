pub(super) use super::{
    SubagentManager,
    activity::SubagentActivityHub,
    child::{ChildLoopProjection, apply_loop_result},
    manager::{ManagedSubagent, SubagentBatch},
    protocol::{
        SpawnedSubagentStatusLabel, SpawnedSubagentView, SubagentStatusLabel, SubagentStatusView,
        WaitMode, WaitSubagentsOutput,
    },
    scope::{ChildAgentFactory, ChildAgentInput, ChildWorkspaceScope, child_agent_config},
    spec::{
        MAX_TASK_BYTES, SubagentConfig, SubagentError, SubagentTaskSpec,
        validate_no_write_scope_conflicts,
    },
};
pub(super) use crate::{
    Agent, AgentLoopBlockedReason, AgentLoopStatus, AgentTurnResult, RegisteredTool, Runtime,
    RuntimeError, SendSubagentMessageOptions, SendSubagentMessageOutput, TaskAnchor,
    ToolExecutionContext, ToolExecutionOutcome, ToolExecutor, ToolExecutorFuture,
};
pub(super) use merry_core::{
    PendingToolCall, ProviderName, SessionId, SubagentId, SubagentTaskId, ToolInputSchema,
    ToolName, ToolSpec,
};
pub(super) use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelName,
    ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse,
    ModelStreamContext, ModelToolCall, ModelToolCallId, ReasoningEffort, ToolArguments,
    testing::FakeModelProvider,
};
use schemars::Schema;
use serde_json::{Value, json};
pub(super) use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;
pub(super) use tokio_util::sync::CancellationToken;

struct NoopToolExecutor;

impl ToolExecutor for NoopToolExecutor {
    fn execute<'a>(
        &'a self,
        _: PendingToolCall,
        _: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async { Ok(ToolExecutionOutcome::succeeded_text("ok")) })
    }
}

pub(super) fn noop_read_only_tool(name: ToolName) -> RegisteredTool {
    let schema = ToolInputSchema::new(
        serde_json::from_value(json!({"type": "object", "properties": {}})).expect("schema"),
    )
    .expect("valid schema");
    let spec = ToolSpec::new(name, "test tool", schema).expect("valid spec");
    RegisteredTool::read_only(spec, Arc::new(NoopToolExecutor))
}

struct FakePatchExecutor(String);

impl ToolExecutor for FakePatchExecutor {
    fn execute<'a>(
        &'a self,
        _: PendingToolCall,
        _: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        let path = self.0.clone();
        Box::pin(async move {
            Ok(ToolExecutionOutcome::succeeded_json(
                json!({
                    "ok": true,
                    "tool": "apply_patch",
                    "changes": [{ "path": path, "hunks": 1 }]
                })
                .to_string(),
            ))
        })
    }
}

pub(super) fn fake_apply_patch_tool(path: &str) -> RegisteredTool {
    let schema = Schema::try_from(json!({ "type": "object" })).expect("schema");
    let spec = ToolSpec::new(
        ToolName::new("apply_patch").expect("valid"),
        "Apply a workspace patch.",
        ToolInputSchema::new(schema).expect("valid"),
    )
    .expect("valid");
    RegisteredTool::read_only(spec, Arc::new(FakePatchExecutor(path.to_owned())))
}

pub(super) fn wrap_child_agent(runtime: Runtime) -> Agent {
    Agent::new(runtime, child_agent_config())
}

pub(super) fn text_event(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    }
}

pub(super) fn tool_call_event(call_id: &str, tool: &str, args: Value) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new(call_id).expect("call id"),
                ToolName::new(tool).expect("tool name"),
                ToolArguments::try_from(args).expect("args"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
    }
}

pub(super) enum GatedStep {
    Events(Vec<Result<ModelEvent, ModelError>>),
    Pending {
        entered: Option<Arc<Notify>>,
    },
    Gated {
        entered: Option<Arc<Notify>>,
        release: Arc<Notify>,
        events: Vec<Result<ModelEvent, ModelError>>,
    },
}

#[derive(Clone)]
pub(super) struct GatedStepProvider {
    requests: Arc<StdMutex<Vec<ModelRequest>>>,
    steps: Arc<StdMutex<VecDeque<GatedStep>>>,
}

impl GatedStepProvider {
    pub(super) fn new(steps: Vec<GatedStep>) -> Self {
        Self {
            requests: Arc::new(StdMutex::new(Vec::new())),
            steps: Arc::new(StdMutex::new(steps.into())),
        }
    }

    pub(super) fn pending() -> Self {
        Self::new(vec![GatedStep::Pending { entered: None }])
    }

    pub(super) fn gated_texts(
        entered: Option<Arc<Notify>>,
        release: Arc<Notify>,
        texts: &[&str],
    ) -> Self {
        Self::new(
            texts
                .iter()
                .map(|t| GatedStep::Gated {
                    entered: entered.clone(),
                    release: Arc::clone(&release),
                    events: vec![Ok(text_event(t))],
                })
                .collect(),
        )
    }

    pub(super) fn recorded_requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl ModelProvider for GatedStepProvider {
    fn name(&self) -> &ProviderName {
        static NAME: OnceLock<ProviderName> = OnceLock::new();
        NAME.get_or_init(|| ProviderName::new("subagent-test-provider").expect("valid"))
    }

    fn capabilities(&self) -> &ModelCapabilities {
        static CAPS: OnceLock<ModelCapabilities> = OnceLock::new();
        CAPS.get_or_init(|| {
            ModelCapabilities::new(true, true, false, true, None, None).expect("valid")
        })
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        self.requests.lock().expect("requests lock").push(request);
        let step = self
            .steps
            .lock()
            .expect("steps lock")
            .pop_front()
            .unwrap_or(GatedStep::Pending { entered: None });
        Box::pin(async move {
            match step {
                GatedStep::Events(events) => {
                    Ok(Box::pin(futures_util::stream::iter(events)) as ModelEventStream)
                }
                GatedStep::Pending { entered } => {
                    if let Some(n) = entered {
                        n.notify_one();
                    }
                    Ok(Box::pin(futures_util::stream::pending()) as ModelEventStream)
                }
                GatedStep::Gated {
                    entered,
                    release,
                    events,
                } => {
                    if let Some(n) = entered {
                        n.notify_one();
                    }
                    tokio::select! {
                        () = context.cancellation_token().cancelled() => Err(ModelError::Cancelled),
                        () = release.notified() => {
                            Ok(Box::pin(futures_util::stream::iter(events)) as ModelEventStream)
                        }
                    }
                }
            }
        })
    }
}

pub(super) struct ClosureChildFactory<F>(pub(super) F);

impl<F> ChildAgentFactory for ClosureChildFactory<F>
where
    F: Fn(ChildAgentInput) -> Result<Agent, RuntimeError> + Send + Sync,
{
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        (self.0)(input)
    }
}

pub(super) fn child_factory<F>(f: F) -> Arc<dyn ChildAgentFactory>
where
    F: Fn(ChildAgentInput) -> Result<Agent, RuntimeError> + Send + Sync + 'static,
{
    Arc::new(ClosureChildFactory(f))
}

#[derive(Clone)]
pub(super) struct CountingChildFactory {
    pub(super) started: Arc<AtomicUsize>,
    always_pending: bool,
}

impl CountingChildFactory {
    pub(super) fn new() -> Self {
        Self {
            started: Arc::new(AtomicUsize::new(0)),
            always_pending: false,
        }
    }

    pub(super) fn always_pending() -> Self {
        Self {
            started: Arc::new(AtomicUsize::new(0)),
            always_pending: true,
        }
    }
}

impl ChildAgentFactory for CountingChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        let mut builder = Runtime::builder(input.session_id).task_anchor(input.task_anchor);
        if self.always_pending {
            builder = builder.model_provider(
                Arc::new(GatedStepProvider::pending()),
                ModelName::new("fake/pending").expect("valid model"),
            );
        }
        builder.build().map(wrap_child_agent)
    }
}

pub(super) struct ProviderChildFactory {
    provider: Arc<dyn ModelProvider>,
    tools: Vec<RegisteredTool>,
}

impl ProviderChildFactory {
    pub(super) fn new(provider: Arc<dyn ModelProvider>) -> Self {
        Self {
            provider,
            tools: Vec::new(),
        }
    }

    pub(super) fn with_noop_tool(mut self, name: &str) -> Self {
        self.tools
            .push(noop_read_only_tool(ToolName::new(name).expect("tool")));
        self
    }

    pub(super) fn with_tool(mut self, tool: RegisteredTool) -> Self {
        self.tools.push(tool);
        self
    }
}

impl ChildAgentFactory for ProviderChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        let mut builder = Runtime::builder(input.session_id)
            .task_anchor(input.task_anchor)
            .model_provider(
                Arc::clone(&self.provider),
                ModelName::new("fake/child").expect("valid model"),
            );
        for tool in &self.tools {
            builder = builder.register_tool(tool.clone());
        }
        if let Some(loaded) = input
            .loaded_session
            .as_ref()
            .and_then(crate::ResumableChildSession::take)
        {
            builder = builder.with_loaded_session(loaded);
        }
        if let Some(store) = input.session_store {
            builder = builder.session_store(store);
        }
        builder.build().map(wrap_child_agent)
    }
}

pub(super) struct BlockingChildFactory {
    entered_tx: StdMutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release_rx: StdMutex<Option<std::sync::mpsc::Receiver<()>>>,
    provider: Arc<FakeModelProvider>,
}

impl BlockingChildFactory {
    pub(super) fn new(
        provider: Arc<FakeModelProvider>,
    ) -> (
        Self,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        (
            Self {
                entered_tx: StdMutex::new(Some(entered_tx)),
                release_rx: StdMutex::new(Some(release_rx)),
                provider,
            },
            entered_rx,
            release_tx,
        )
    }
}

impl ChildAgentFactory for BlockingChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        if let Some(tx) = self.entered_tx.lock().expect("lock").take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.release_rx.lock().expect("lock").take() {
            let _ = rx.recv();
        }
        Runtime::builder(input.session_id)
            .model_provider(
                Arc::clone(&self.provider) as Arc<dyn ModelProvider>,
                ModelName::new("blocking-child").expect("valid model"),
            )
            .build()
            .map(wrap_child_agent)
    }
}

pub(super) async fn spawn_and_wait_one(
    manager: &SubagentManager,
    task: SubagentTaskSpec,
) -> (SubagentId, SubagentStatusView) {
    let spawned = manager
        .spawn(vec![task], None, CancellationToken::new())
        .await
        .expect("spawn succeeds");
    assert_eq!(spawned.spawned.len(), 1, "expected one spawned child");
    let agent_id = spawned.spawned[0].agent_id.clone();
    let waited = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait completes");
    assert!(waited.terminal, "child should reach terminal status");
    (agent_id, waited.agents[0].clone())
}

pub(super) async fn wake_and_wait(
    manager: &SubagentManager,
    agent_id: &SubagentId,
    message: &str,
) -> (SendSubagentMessageOutput, SubagentStatusView) {
    let wake = manager
        .send_message_with_options(
            agent_id,
            message.to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("wake succeeds");
    let waited = manager
        .wait(
            std::slice::from_ref(agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait completes");
    (wake, waited.agents[0].clone())
}

pub(super) fn test_managed_subagent(
    agent_id: SubagentId,
    task_id: SubagentTaskId,
    task: SubagentTaskSpec,
    status: SubagentStatusLabel,
    summary: &str,
) -> ManagedSubagent {
    let task_anchor = TaskAnchor::new(task.task()).expect("valid task anchor");
    ManagedSubagent {
        batch_id: 1,
        agent_id,
        task_id,
        task,
        task_anchor,
        status,
        summary: summary.to_owned(),
        result: None,
        changed_paths: Vec::new(),
        diagnostics: None,
        cancellation_token: CancellationToken::new(),
        completion_notification_acknowledged: false,
        agent: None,
        run_state: super::manager::ChildRunState::PendingStart,
        generation_config: None,
        resolved_model: None,
        context_window_tokens: None,
        inherits_parent_primary_model: true,
        pinned_reasoning_effort: None,
        synced_parent_settings_epoch: 0,
        event_tx: tokio::sync::broadcast::channel(16).0,
        pending_queued_messages: VecDeque::new(),
        started_at: None,
        turns_used: 0,
        tool_calls: 0,
        elapsed_ms: 0,
        usage: None,
        last_output_rate: None,
        raw_output_bytes: 0,
        run_epoch: 1,
    }
}
