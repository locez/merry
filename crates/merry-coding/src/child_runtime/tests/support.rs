pub(super) use super::super::*;
use crate::{
    CodingRuntimeBuilder, CodingRuntimeInput, CodingSubagentsConfig, SubagentModelOverride,
    SubagentRoleOverlay,
};
use futures_util::StreamExt;
pub(super) use merry_core::{
    PendingToolCall, RuntimeJournalEvent, RuntimeJournalPayload, SessionId, SubagentId, ToolCallId,
    ToolCallResultStatus, ToolInputSchema, ToolName, ToolSpec,
};
pub(super) use merry_llm::{
    FinishReason, GenerationConfig, ModelError, ModelEvent, ModelName, ModelOutput, ModelProvider,
    ModelResponse, ModelRetryPolicy, ModelToolCall, ModelToolCallId, ToolArguments,
    testing::FakeModelProvider,
};
pub(super) use merry_process::{
    LocalProcessBackend, ProcessBackend, ProcessSession, TokioProcessRunner,
};
pub(super) use merry_runtime::{
    AcceptedLocalWorkspaceProcessAdmission, Agent, AgentConfig, AgentLoopConfig, AgentLoopStatus,
    AgentSettingsUpdate, BeforeToolDecision, CatalogContextWindowHint, ChildWorkspaceScope,
    CitationCompactionPolicy, CompactionConfig, FileSessionStore, HistoryRetention, HookRegistry,
    LiveAgentEnv, LivePermissionGovernance, LoadedSession, PermissionAdmissionContext,
    PermissionAdmissionDecision, PermissionAdmissionFuture, PermissionAdmissionSource,
    PermissionReviewMode, PermissionReviewRules, ProcessRunner as RuntimeProcessRunner,
    RegisteredTool, RoleProviderSnapshot, Runtime, RuntimeHookHandler, SendSubagentMessageOptions,
    SendSubagentMessageOutcome, SessionReviewGuidance, StaticPermissionedProcessRunnerFactory,
    StepContext, StepInput, SubagentConfig, SubagentStatusView, SubagentTaskSpec, TaskAnchor,
    ToolActionKind, ToolExecutionContext, ToolExecutionOutcome, ToolExecutor, ToolExecutorFuture,
    TurnRequest, WaitMode, WorkspaceReviewNotes,
};
pub(super) use serde_json::{Value, json};
pub(super) use std::{
    num::NonZeroU64,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

pub(super) fn process_backend_at(root: &Path) -> Arc<dyn ProcessBackend> {
    let runner: Arc<dyn RuntimeProcessRunner> =
        Arc::new(TokioProcessRunner::new_at_workspace_root(root));
    let factory = Arc::new(StaticPermissionedProcessRunnerFactory::new(Arc::clone(
        &runner,
    )));
    let session = ProcessSession::from_parts(
        AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
        runner,
        factory,
    );
    Arc::new(LocalProcessBackend::from_session(session))
}

pub(super) fn host_for_test(
    root: &Path,
    role_catalog: SubagentRoleCatalog,
    max_depth: u8,
) -> Arc<CodingAssemblyHost> {
    Arc::new(CodingAssemblyHost {
        process_backend: Some(process_backend_at(root)),
        parent_process_permissions: None,
        skill_roots: Vec::new(),
        skill_catalog: None,
        global_instructions: None,
        project_rules: None,
        host_path_policy: HostPathPolicy::new(),
        workspace_tool_limits: WorkspaceToolLimits::default(),
        extra_tools: Vec::new(),
        durable_memory: None,
        browser_process_launcher: None,
        subagent_config: SubagentConfig::new(2, max_depth)
            .expect("subagent config valid")
            .with_model_turn_bounds(1, Some(80))
            .expect("turn bounds valid"),
        role_catalog,
        max_parallel_tool_calls: None,
    })
}

pub(crate) fn live_env_for(
    root: &Path,
    provider: Arc<dyn ModelProvider>,
    model: &str,
    delegatable_tools: Vec<ToolName>,
    governance: LivePermissionGovernance,
) -> LiveAgentEnv {
    let owner_session_id = SessionId::new("parent-session").expect("parent valid");
    let (tree_settle_tx, _) = tokio::sync::watch::channel(0);
    LiveAgentEnv {
        root_session_id: owner_session_id.clone(),
        owner_session_id,
        depth: 0,
        workspace_root: root.to_path_buf(),
        effective_working_dir: PathBuf::from("."),
        primary_provider: provider,
        primary_model: ModelName::new(model).expect("model valid"),
        primary_context_window: None,
        primary_catalog_context_window: None,
        primary_retry_policy: ModelRetryPolicy::disabled(),
        primary_generation_config: GenerationConfig::default(),
        compaction_role: None,
        approval_review_role: None,
        automatic_compaction: Some(CompactionConfig::disabled()),
        history_retention: HistoryRetention::default(),
        history_retention_explicit: false,
        permission_governance: governance,
        workspace_scope: ChildWorkspaceScope::workspace_root(),
        delegatable_tools,
        native_hooks: None,
        child_session_store: None,
        tree_slot_pool: Arc::new(merry_runtime::TreeSlotPool::new(
            SubagentConfig::default().max_threads(),
        )),
        tree_settle_tx: Arc::new(tree_settle_tx),
        settings_epoch: 0,
    }
}

pub(crate) fn default_governance() -> LivePermissionGovernance {
    LivePermissionGovernance::new(
        PermissionReviewMode::DefaultForTrust,
        None,
        PermissionReviewRules::default(),
        SessionReviewGuidance::new(),
        WorkspaceReviewNotes::new(),
    )
}

pub(super) fn child_input_with_env(
    session: &str,
    task: SubagentTaskSpec,
    allowed_tools: Vec<ToolName>,
    env: LiveAgentEnv,
) -> ChildAgentInput {
    let workspace_scope = ChildWorkspaceScope::from_task(&task);
    ChildAgentInput {
        parent_session_id: env.owner_session_id.clone(),
        agent_id: None,
        session_id: SessionId::new(session).expect("child session valid"),
        session_store: None,
        loaded_session: None,
        task_anchor: TaskAnchor::new(task.task()).expect("anchor valid"),
        task,
        allowed_tools,
        workspace_scope,
        depth: env.depth.saturating_add(1),
        generation_config: env.primary_generation_config.clone(),
        live_env: Some(env),
        activity_hub: None,
    }
}

pub(super) fn build_coding_root(
    session_id: &str,
    workspace: &Path,
    provider: Arc<dyn ModelProvider>,
    model: &str,
    subagents: CodingSubagentsConfig,
    store: Option<FileSessionStore>,
    loaded: Option<LoadedSession>,
) -> Runtime {
    let mut builder = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new(session_id).expect("session id"),
            workspace,
            provider,
            ModelName::new(model).expect("model"),
            process_backend_at(workspace),
        )
        .with_subagents(subagents),
    );
    if let Some(store) = store {
        builder = builder.session_store(store);
    }
    if let Some(loaded) = loaded {
        builder = builder.with_loaded_session(loaded);
    }
    builder.build().expect("root builds").into_runtime()
}

pub(super) fn catalog_with_explore_overlay(overlay: SubagentRoleOverlay) -> SubagentRoleCatalog {
    let mut catalog = SubagentRoleCatalog::builtin();
    catalog
        .apply_role_overlay("explore", overlay)
        .expect("explore overlay valid");
    catalog
}

pub(super) fn explore_override(
    provider: Arc<dyn ModelProvider>,
    model: &str,
    window: Option<u64>,
) -> SubagentModelOverride {
    let nz = window.and_then(NonZeroU64::new);
    SubagentModelOverride {
        provider,
        model: ModelName::new(model).expect("model"),
        context_window_tokens: nz,
        catalog_context_window: nz.map(CatalogContextWindowHint::ModelRegistry),
    }
}

pub(super) fn tool_calls_turn(calls: &[(&str, &str, Value)]) -> ModelEvent {
    let outputs = calls
        .iter()
        .map(|(id, tool, args)| {
            ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new(id).expect("call id"),
                ToolName::new(tool).expect("tool name"),
                ToolArguments::try_from(args.clone()).expect("args"),
            ))
        })
        .collect();
    ModelEvent::Completed {
        response: ModelResponse::new(outputs, FinishReason::ToolCalls, None),
    }
}

pub(super) fn completed_text(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    }
}

pub(super) fn completed_text_with_usage(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::text(text)],
            FinishReason::Stop,
            Some(merry_core::ModelUsage::new(100, 20)),
        ),
    }
}

pub(super) fn permission_call_event(call_id: &str, command: &str) -> ModelEvent {
    tool_calls_turn(&[(
        call_id,
        "request_permissions",
        json!({
            "reason": "Run the exact child command.",
            "requested": {"network": true},
            "for_action": { "command": command, "cwd": "." }
        }),
    )])
}

pub(super) async fn run_text_step(runtime: &Runtime, text: &str) -> Vec<RuntimeJournalEvent> {
    runtime
        .step(
            StepInput::user_text(text).expect("step input valid"),
            StepContext::default(),
        )
        .expect("step starts")
        .collect()
        .await
}

pub(super) async fn run_completed_agent_turn(runtime: &Runtime, max_turns: usize, prompt: &str) {
    let result = Agent::new(
        runtime.clone(),
        AgentConfig::from_loop_config(AgentLoopConfig::new(max_turns).expect("loop cfg")),
    )
    .run_turn(TurnRequest::new(
        StepInput::user_text(prompt).expect("input"),
        StepContext::default(),
    ))
    .await
    .expect("agent turn succeeds");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
}

pub(super) async fn read_tool_json(runtime: &Runtime, call_id: &str) -> Value {
    let output = runtime
        .read_tool_output(&ToolCallId::new(call_id).expect("call id"))
        .await
        .expect("read tool output")
        .expect("tool output present");
    serde_json::from_str(output.as_str()).expect("tool output JSON")
}

pub(super) fn resolved_success(events: &[RuntimeJournalEvent]) -> bool {
    events.iter().any(|e| {
        matches!(
            &e.payload,
            RuntimeJournalPayload::ToolCallResolved { result }
                if result.status() == ToolCallResultStatus::Succeeded
        )
    })
}

pub(super) async fn resolved_model_window(runtime: &Runtime) -> Option<u64> {
    runtime
        .usage()
        .await
        .and_then(|u| u.context)
        .map(|c| c.resolved_model_window_tokens)
}

pub(super) async fn apply_live_settings(runtime: &Runtime, update: AgentSettingsUpdate) {
    Agent::new(runtime.clone(), AgentConfig::default())
        .apply_settings(update)
        .await
        .expect("settings update succeeds");
}

pub(super) async fn spawn_and_wait_one(
    manager: &SubagentManager,
    task: SubagentTaskSpec,
) -> (SubagentId, SubagentStatusView) {
    let spawned = manager
        .spawn(
            vec![task],
            None,
            StepContext::default().cancellation_token().clone(),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(spawned.spawned.len(), 1, "rejected={:?}", spawned.rejected);
    let agent_id = spawned.spawned[0].agent_id.clone();
    let waited = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait succeeds");
    (agent_id, waited.agents[0].clone())
}

pub(super) async fn wake_and_wait(
    manager: &SubagentManager,
    agent_id: &SubagentId,
    message: &str,
) -> SubagentStatusView {
    let wake = manager
        .send_message_with_options(
            agent_id,
            message.to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("wake succeeds");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);
    let waited = manager
        .wait(
            std::slice::from_ref(agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait completes");
    waited.agents[0].clone()
}

pub(super) fn recording_hook(log: Arc<StdMutex<Vec<String>>>) -> Arc<dyn RuntimeHookHandler> {
    Arc::new(HookRegistry::new().before_tool_call(move |ctx| {
        let log = Arc::clone(&log);
        async move {
            log.lock()
                .expect("lock")
                .push(ctx.tool_name.as_str().to_owned());
            BeforeToolDecision::allow()
        }
    }))
}

struct CountingToolExecutor(Arc<AtomicUsize>);
impl ToolExecutor for CountingToolExecutor {
    fn execute<'a>(
        &'a self,
        _: PendingToolCall,
        _: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ToolExecutionOutcome::succeeded_text("ok"))
        })
    }
}

pub(super) fn registered_tool(
    name: &str,
    kind: ToolActionKind,
    calls: Arc<AtomicUsize>,
) -> RegisteredTool {
    let schema = ToolInputSchema::new(
        serde_json::from_value(json!({"type": "object", "properties": {}})).expect("schema"),
    )
    .expect("schema");
    let spec = ToolSpec::new(ToolName::new(name).expect("name"), "test tool", schema).expect("s");
    RegisteredTool::new(spec, Arc::new(CountingToolExecutor(calls)), kind)
}

#[derive(Clone)]
pub(super) struct CountingAdmission {
    calls: Arc<AtomicUsize>,
    decision: PermissionAdmissionDecision,
}

impl CountingAdmission {
    pub(super) fn approving() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            decision: PermissionAdmissionDecision::approved("host approved"),
        }
    }

    pub(super) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PermissionAdmissionSource for CountingAdmission {
    fn review<'a>(
        &'a self,
        _: merry_runtime::PermissionRequest,
        _: PermissionAdmissionContext,
    ) -> PermissionAdmissionFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.decision.clone())
        })
    }
}
