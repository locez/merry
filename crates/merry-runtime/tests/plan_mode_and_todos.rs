use futures_util::StreamExt;
use merry_core::{
    AgentRunState, PendingToolCall, PlanDocumentStatus, PlanId, PlanModeState, PlanReviewDecision,
    ProviderName, RuntimeEvent, RuntimeJournalPayload, SessionId, TodoStatus, ToolCallResultStatus,
    ToolInputSchema, ToolName, ToolSpec,
};
use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelName,
    ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse,
    ModelStreamContext, ModelToolCall, ModelToolCallId, ToolArguments,
};
use merry_runtime::{
    ActionExecutionEvidence, ActionProposal, ActionProposalEvidence, Agent, AgentConfig,
    AgentControl, AgentEventStream, AgentInput, AgentLoopConfig, FileSessionStore, LoadedSession,
    PermissionReviewMode, RegisteredTool, Runtime, RuntimeTrustLevel, StepContext, StepInput,
    ToolActionKind, ToolActionPreflight, ToolActionProposalFuture, ToolExecutionContext,
    ToolExecutionError, ToolExecutionOutcome, ToolExecutor, ToolExecutorFuture,
    WorkspacePatchExecutionEvidence, WorkspacePatchProposal,
};
use schemars::Schema;
use serde_json::{Map, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tempfile::tempdir;

#[path = "plan_mode_and_todos/disk_truth.rs"]
mod disk_truth;

pub(crate) struct ScriptedProvider {
    name: ProviderName,
    capabilities: ModelCapabilities,
    responses: Mutex<VecDeque<Result<ModelResponse, ModelError>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedProvider {
    pub(crate) fn new(responses: Vec<ModelResponse>) -> Self {
        Self::with_results(responses.into_iter().map(Ok).collect())
    }

    pub(crate) fn with_results(responses: Vec<Result<ModelResponse, ModelError>>) -> Self {
        Self {
            name: ProviderName::new("plan-test-provider").expect("valid provider name"),
            capabilities: ModelCapabilities::new(true, true, false, true, None, None)
                .expect("valid capabilities"),
            responses: Mutex::new(VecDeque::from(responses)),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn requests(&self) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .expect("requests mutex not poisoned")
            .clone()
    }
}

impl ModelProvider for ScriptedProvider {
    fn name(&self) -> &ProviderName {
        &self.name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            self.requests
                .lock()
                .expect("requests mutex not poisoned")
                .push(request);
            let response = self
                .responses
                .lock()
                .expect("responses mutex not poisoned")
                .pop_front()
                .expect("scripted provider has response")?;
            let events = vec![Ok(ModelEvent::Completed { response })];
            Ok(Box::pin(futures_util::stream::iter(events)) as ModelEventStream)
        })
    }
}

pub(crate) struct WorkspacePatchTestExecutor {
    workspace_root: PathBuf,
    calls: Arc<AtomicUsize>,
}

fn fnv1a64(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("fnv1a64:{hash:016x}")
}

fn parse_patch_args(call: &PendingToolCall) -> (String, String) {
    let obj = call.arguments().as_object();
    let path = obj
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("src/lib.rs")
        .to_owned();
    let content = obj
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("// updated\n")
        .to_owned();
    (path, content)
}

impl ToolExecutor for WorkspacePatchTestExecutor {
    fn propose<'a>(
        &'a self,
        call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolActionProposalFuture<'a> {
        Box::pin(async move {
            let (rel_path, content) = parse_patch_args(&call);
            let target = self.workspace_root.join(&rel_path);
            let before = std::fs::read(&target).unwrap_or_default();
            let after = content.as_bytes();
            let patch = WorkspacePatchProposal::new(
                rel_path.clone(),
                before.len(),
                after.len(),
                before.len(),
                after.len(),
                fnv1a64(&before),
                fnv1a64(after),
            )
            .map_err(|error| ToolExecutionError::infrastructure(error.to_string()))?;
            let proposal = ActionProposal::new(
                &call,
                ToolActionKind::WorkspaceWrite,
                "workspace patch",
                rel_path,
                "Apply workspace patch",
                ActionProposalEvidence::WorkspacePatch(patch),
            )
            .map_err(|error| ToolExecutionError::infrastructure(error.to_string()))?;
            Ok(ToolActionPreflight::Proposal(proposal))
        })
    }

    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (rel_path, content) = parse_patch_args(&call);
            let target = self.workspace_root.join(&rel_path);
            let before = std::fs::read(&target).unwrap_or_default();
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| ToolExecutionError::infrastructure(error.to_string()))?;
            }
            std::fs::write(&target, &content)
                .map_err(|error| ToolExecutionError::infrastructure(error.to_string()))?;
            let after = content.as_bytes();
            let evidence = WorkspacePatchExecutionEvidence::new(
                rel_path,
                before.len(),
                after.len(),
                before.len(),
                after.len(),
                fnv1a64(&before),
                fnv1a64(after),
            )
            .map_err(|error| ToolExecutionError::infrastructure(error.to_string()))?;
            Ok(
                ToolExecutionOutcome::succeeded_json(json!({ "ok": true }).to_string())
                    .with_execution_evidence(ActionExecutionEvidence::WorkspacePatch(evidence)),
            )
        })
    }
}

struct ReadOnlyMockExecutor;

impl ToolExecutor for ReadOnlyMockExecutor {
    fn execute<'a>(
        &'a self,
        _call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            Ok(ToolExecutionOutcome::succeeded_json(
                json!({ "ok": true, "content": "# Read OK" }).to_string(),
            ))
        })
    }
}

pub(crate) fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ModelOutput {
    let map: Map<String, serde_json::Value> = args
        .as_object()
        .cloned()
        .expect("tool call arguments must be an object");
    ModelOutput::tool_call(ModelToolCall::new(
        ModelToolCallId::new(id).expect("valid call id"),
        ToolName::new(name).expect("valid tool name"),
        ToolArguments::new(map),
    ))
}

pub(crate) fn apply_patch_tool(workspace_root: &Path, calls: Arc<AtomicUsize>) -> RegisteredTool {
    let schema = Schema::try_from(json!({ "type": "object" })).expect("valid schema");
    let spec = ToolSpec::new(
        ToolName::new("apply_patch").expect("valid tool name"),
        "Apply a patch to the workspace.",
        ToolInputSchema::new(schema).expect("valid input schema"),
    )
    .expect("valid tool spec");
    RegisteredTool::new(
        spec,
        Arc::new(WorkspacePatchTestExecutor {
            workspace_root: workspace_root.to_path_buf(),
            calls,
        }),
        ToolActionKind::WorkspaceWrite,
    )
    .with_low_risk_workspace_patch_lane()
}

fn read_file_mock_tool() -> RegisteredTool {
    let schema = Schema::try_from(json!({ "type": "object" })).expect("valid schema");
    let spec = ToolSpec::new(
        ToolName::new("read_file").expect("valid tool name"),
        "Read a workspace file.",
        ToolInputSchema::new(schema).expect("valid input schema"),
    )
    .expect("valid tool spec");
    RegisteredTool::read_only(spec, Arc::new(ReadOnlyMockExecutor))
}

pub(crate) async fn run_step_and_execute_pending(
    runtime: &Runtime,
    prompt: &str,
) -> Vec<merry_core::RuntimeJournalEvent> {
    let _ = runtime
        .step(
            StepInput::user_text(prompt).expect("valid input"),
            StepContext::default(),
        )
        .expect("step starts")
        .collect::<Vec<_>>()
        .await;
    let mut all_events = Vec::new();
    for call in runtime.pending_tool_calls().await {
        let events = runtime
            .execute_tool_call(call.id(), ToolExecutionContext::default())
            .await
            .expect("tool call executes");
        all_events.extend(events);
    }
    all_events
}

pub(crate) const EVENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) async fn next_event_timed(stream: &mut AgentEventStream) -> Option<RuntimeEvent> {
    tokio::time::timeout(EVENT_TIMEOUT, stream.next_event())
        .await
        .expect("timed out waiting for runtime event")
        .expect("next event")
}

pub(crate) async fn wait_for_waiting(stream: &mut AgentEventStream) {
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while let Some(event) = stream.next_event().await.expect("next event") {
            if matches!(
                event,
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput
                }
            ) {
                return;
            }
        }
        panic!("event stream ended before WaitingForInput");
    })
    .await
    .expect("timed out waiting for WaitingForInput");
}

pub(crate) async fn wait_for_plan_approval(
    stream: &mut AgentEventStream,
    expected_revision: u32,
) -> PlanId {
    let mut plan_id = None;
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while let Some(event) = stream.next_event().await.expect("next event") {
            match event {
                RuntimeEvent::PlanApprovalRequested { plan, .. }
                    if plan.summary.revision == expected_revision =>
                {
                    assert_eq!(plan.summary.status, PlanDocumentStatus::AwaitingApproval);
                    plan_id = Some(plan.summary.id);
                }
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                } if plan_id.is_some() => break,
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for plan approval");
    plan_id.expect("plan requested approval")
}

async fn start_interactive_plan_agent(
    session_name: &str,
    workspace_root: &Path,
    provider: Arc<ScriptedProvider>,
    store: Option<FileSessionStore>,
) -> (Runtime, AgentEventStream, AgentInput, AgentControl) {
    let patch_calls = Arc::new(AtomicUsize::new(0));
    let mut builder = Runtime::builder(SessionId::new(session_name).expect("valid id"))
        .model_provider(provider, ModelName::new("test/model").expect("valid model"))
        .workspace_root(workspace_root)
        .workspace_writable(true)
        .allow_low_risk_apply_patches()
        .coordinator_plan_tools()
        .register_tool(apply_patch_tool(workspace_root, patch_calls))
        .register_tool(read_file_mock_tool());
    if let Some(store) = store {
        builder = builder.session_store(store);
    }
    let runtime = builder.build().expect("runtime builds");
    let agent = Agent::new(
        runtime.clone(),
        AgentConfig::from_loop_config(AgentLoopConfig::new(16).expect("valid config")),
    );
    let run = agent
        .start_session(StepContext::default())
        .expect("interactive loop starts");
    let (mut stream, input, control) = run.split();
    let initial = next_event_timed(&mut stream).await.expect("initial state");
    assert!(matches!(
        initial,
        RuntimeEvent::AgentRunStateChanged {
            state: AgentRunState::WaitingForInput
        }
    ));
    (runtime, stream, input, control)
}

#[tokio::test(flavor = "current_thread")]
async fn plan_mode_blocks_source_writes_but_allows_plan_docs_until_approved() {
    let workspace = tempdir().expect("workspace tempdir");
    let write_calls = Arc::new(AtomicUsize::new(0));
    let plan_path = ".merry/plans/20261217-120000-auth-cleanup.md";
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: model tries apply_patch on src/lib.rs while Plan Mode is active -> blocked
        ModelResponse::new(
            vec![tool_call(
                "call-write-blocked",
                "apply_patch",
                json!({ "path": "src/lib.rs", "content": "pub fn x() {}\n" }),
            )],
            FinishReason::ToolCalls,
            None,
        ),
        // Turn 2: model writes a plan under .merry/plans/ via apply_patch and calls exit_plan_mode
        ModelResponse::new(
            vec![
                tool_call(
                    "call-write-plan",
                    "apply_patch",
                    json!({
                        "path": plan_path,
                        "content": "# Auth Cleanup\n\n- Step 1: refactor handler\n"
                    }),
                ),
                tool_call("call-exit-plan", "exit_plan_mode", json!({})),
            ],
            FinishReason::ToolCalls,
            None,
        ),
        // Turn 3: after user approves plan, apply_patch on src/lib.rs succeeds
        ModelResponse::new(
            vec![tool_call(
                "call-write-allowed",
                "apply_patch",
                json!({ "path": "src/lib.rs", "content": "pub fn clean() {}\n" }),
            )],
            FinishReason::ToolCalls,
            None,
        ),
    ]));

    let runtime = Runtime::builder(SessionId::new("plan-gate-test").expect("valid id"))
        .model_provider(
            provider.clone(),
            ModelName::new("test/model").expect("valid model"),
        )
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .runtime_trust_level(RuntimeTrustLevel::TrustedSdk)
        .permission_review_mode(PermissionReviewMode::FullyTrusted)
        .allow_low_risk_apply_patches()
        .coordinator_plan_tools()
        .register_tool(apply_patch_tool(workspace.path(), Arc::clone(&write_calls)))
        .build()
        .expect("runtime builds");

    runtime
        .set_plan_mode(true, true)
        .await
        .expect("plan mode enables");
    assert_eq!(
        runtime.plan_session_snapshot().await.mode,
        PlanModeState::Active
    );

    // Step 1: apply_patch on src/lib.rs is rejected even under FullyTrusted
    let events = run_step_and_execute_pending(&runtime, "Refactor auth").await;
    assert_eq!(
        write_calls.load(Ordering::SeqCst),
        0,
        "source write executor must not run in Plan Mode"
    );
    assert!(events.iter().any(|event| matches!(
        &event.payload,
        RuntimeJournalPayload::ToolCallResolved { result, .. }
            if result.status() == ToolCallResultStatus::Failed
                && result.diagnostic().map(|d| d.code()) == Some("plan_mode_read_only")
    )));

    // Step 2: apply_patch on .merry/plans/*.md succeeds and exit_plan_mode submits it
    let _ = run_step_and_execute_pending(&runtime, "draft plan").await;
    assert_eq!(write_calls.load(Ordering::SeqCst), 1);
    assert!(runtime.awaiting_plan_approval().await);
    let docs = runtime.plan_documents().await;
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].summary.title, "Auth Cleanup");
    assert_eq!(docs[0].summary.file_name, "20261217-120000-auth-cleanup.md");
    assert_eq!(docs[0].summary.workspace_path.as_deref(), Some(plan_path));

    // User approves plan -> Plan Mode becomes Inactive
    runtime
        .approve_plan(docs[0].summary.id.clone(), None, false)
        .await
        .expect("approve succeeds");
    assert_eq!(
        runtime.plan_session_snapshot().await.mode,
        PlanModeState::Inactive
    );

    // Step 3: apply_patch on src/lib.rs now runs cleanly
    let events = run_step_and_execute_pending(&runtime, "apply now").await;
    assert_eq!(write_calls.load(Ordering::SeqCst), 2);
    assert!(events.iter().any(|event| matches!(
        &event.payload,
        RuntimeJournalPayload::ToolCallResolved { result, .. }
            if result.status() == ToolCallResultStatus::Succeeded
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn multi_plan_files_and_todos_persist_and_resume() {
    let dir = tempdir().expect("store tempdir");
    let workspace = tempdir().expect("workspace tempdir");
    let store = FileSessionStore::new(dir.path());
    let session_id = SessionId::new("multi-plan-resume").expect("valid session id");
    let patch_calls = Arc::new(AtomicUsize::new(0));
    let plan1 = ".merry/plans/20261217-100000-first-plan.md";
    let plan2 = ".merry/plans/20261217-110000-second-plan.md";

    let provider = Arc::new(ScriptedProvider::new(vec![
        ModelResponse::new(
            vec![
                tool_call(
                    "call-plan-1-write",
                    "apply_patch",
                    json!({ "path": plan1, "content": "# First Plan\n\nDetails one." }),
                ),
                tool_call("call-plan-1-exit", "exit_plan_mode", json!({})),
                tool_call(
                    "call-todos",
                    "update_todos",
                    json!({
                        "todos": [
                            { "id": "t1", "content": "Inspect code", "status": "completed" },
                            { "id": "t2", "content": "Implement fix", "status": "in_progress" }
                        ]
                    }),
                ),
            ],
            FinishReason::ToolCalls,
            None,
        ),
        ModelResponse::new(
            vec![
                tool_call(
                    "call-plan-2-write",
                    "apply_patch",
                    json!({ "path": plan2, "content": "# Second Plan\n\nDetails two." }),
                ),
                tool_call("call-plan-2-exit", "exit_plan_mode", json!({})),
            ],
            FinishReason::ToolCalls,
            None,
        ),
    ]));

    let runtime = Runtime::builder(session_id.clone())
        .session_store(store.clone())
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .allow_low_risk_apply_patches()
        .model_provider(provider, ModelName::new("test/model").expect("valid model"))
        .coordinator_plan_tools()
        .register_tool(apply_patch_tool(workspace.path(), patch_calls))
        .build()
        .expect("runtime builds");

    let _ = run_step_and_execute_pending(&runtime, "Create first plan and todos").await;
    let _ = run_step_and_execute_pending(&runtime, "Create second plan").await;

    let docs = runtime.plan_documents().await;
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0].summary.file_name, "20261217-100000-first-plan.md");
    assert_eq!(docs[0].summary.workspace_path.as_deref(), Some(plan1));
    assert_eq!(docs[1].summary.file_name, "20261217-110000-second-plan.md");
    assert_eq!(docs[1].summary.workspace_path.as_deref(), Some(plan2));
    assert_eq!(
        tokio::fs::read_to_string(workspace.path().join(plan1))
            .await
            .expect("workspace plan 1"),
        "# First Plan\n\nDetails one."
    );
    let session_plans_dir = dir.path().join(session_id.as_str()).join("plans");
    assert_eq!(
        tokio::fs::read_to_string(session_plans_dir.join("20261217-110000-second-plan.md"))
            .await
            .expect("fallback plan 2"),
        "# Second Plan\n\nDetails two."
    );

    let loaded = LoadedSession::load(&store, &session_id)
        .await
        .expect("session resumes cleanly");
    let resumed = Runtime::builder(session_id)
        .session_store(store)
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .with_loaded_session(loaded)
        .coordinator_plan_tools()
        .build()
        .expect("resumed runtime builds");

    let resumed_docs = resumed.plan_documents().await;
    assert_eq!(resumed_docs.len(), 2);
    assert_eq!(resumed_docs[0].content, "# First Plan\n\nDetails one.");
    assert_eq!(resumed_docs[1].content, "# Second Plan\n\nDetails two.");

    let resumed_todos = resumed.todo_items().await;
    assert_eq!(resumed_todos.len(), 2);
    assert_eq!(resumed_todos[0].status, TodoStatus::Completed);
    assert_eq!(resumed_todos[1].status, TodoStatus::InProgress);
}

#[tokio::test(flavor = "current_thread")]
async fn interactive_loop_pauses_on_exit_plan_mode_supports_revise_and_approve() {
    let workspace = tempdir().expect("workspace tempdir");
    let plan_path = ".merry/plans/20261217-120000-api-migration.md";
    let provider = Arc::new(ScriptedProvider::new(vec![
        ModelResponse::new(
            vec![
                tool_call(
                    "c1",
                    "apply_patch",
                    json!({ "path": plan_path, "content": "# API Migration\n\nv1" }),
                ),
                tool_call("c2", "exit_plan_mode", json!({})),
            ],
            FinishReason::ToolCalls,
            None,
        ),
        ModelResponse::new(
            vec![
                tool_call(
                    "c3",
                    "apply_patch",
                    json!({ "path": plan_path, "content": "# API Migration\n\nv2 with tests" }),
                ),
                tool_call("c4", "exit_plan_mode", json!({})),
            ],
            FinishReason::ToolCalls,
            None,
        ),
        ModelResponse::new(
            vec![ModelOutput::text("Implemented API migration with tests.")],
            FinishReason::Stop,
            None,
        ),
    ]));

    let (runtime, mut stream, input, control) = start_interactive_plan_agent(
        "interactive-plan-review",
        workspace.path(),
        provider.clone(),
        None,
    )
    .await;

    control
        .set_plan_mode(true)
        .await
        .expect("set_plan_mode queued");
    input
        .submit("Plan the API migration")
        .await
        .expect("input queued");

    let plan_id = wait_for_plan_approval(&mut stream, 1).await;
    assert!(runtime.awaiting_plan_approval().await);

    control
        .resolve_plan_review(
            plan_id.clone(),
            PlanReviewDecision::ChangesRequested {
                feedback: "Add integration tests".to_owned(),
            },
        )
        .await
        .expect("request_plan_changes sent");

    let plan_id_v2 = wait_for_plan_approval(&mut stream, 2).await;
    assert_eq!(plan_id_v2, plan_id);

    control
        .resolve_plan_review(
            plan_id.clone(),
            PlanReviewDecision::Approved {
                note: Some("Keep PR small.".to_owned()),
                handoff: false,
            },
        )
        .await
        .expect("approve_plan sent");

    let mut saw_approved = false;
    let mut saw_final_text = false;
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while let Some(event) = stream.next_event().await.expect("next event") {
            match event {
                RuntimeEvent::PlanReviewed {
                    decision: PlanReviewDecision::Approved { .. },
                    ..
                } => saw_approved = true,
                RuntimeEvent::AssistantMessage { text, .. }
                    if text.contains("Implemented API migration") =>
                {
                    saw_final_text = true;
                }
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                } if saw_final_text => break,
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for approved implementation turn");
    assert!(saw_approved && saw_final_text);
    assert_eq!(
        runtime.plan_session_snapshot().await.mode,
        PlanModeState::Inactive
    );
    let docs = runtime.plan_documents().await;
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].summary.status, PlanDocumentStatus::Approved);
    assert_eq!(docs[0].content, "# API Migration\n\nv2 with tests");

    // Tool specs remain fixed across all turns (KV cache stability)
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].tools(), requests[1].tools());
    assert_eq!(requests[1].tools(), requests[2].tools());

    control.close().await.expect("session closes");
}

#[tokio::test(flavor = "current_thread")]
async fn user_chat_message_clears_awaiting_approval_so_subsequent_tool_waves_do_not_stall() {
    let workspace = tempdir().expect("workspace tempdir");
    let plan_path = ".merry/plans/20261217-120000-queue-redesign.md";
    let provider = Arc::new(ScriptedProvider::new(vec![
        ModelResponse::new(
            vec![
                tool_call(
                    "c1",
                    "apply_patch",
                    json!({ "path": plan_path, "content": "# Queue Redesign\n\nv1" }),
                ),
                tool_call("c2", "exit_plan_mode", json!({})),
            ],
            FinishReason::ToolCalls,
            None,
        ),
        ModelResponse::new(
            vec![tool_call("c3", "read_file", json!({ "path": plan_path }))],
            FinishReason::ToolCalls,
            None,
        ),
        ModelResponse::new(
            vec![ModelOutput::text(
                "Reviewed the draft plan and answered your question.",
            )],
            FinishReason::Stop,
            None,
        ),
    ]));

    let (runtime, mut stream, input, control) = start_interactive_plan_agent(
        "plan-chat-clears-approval",
        workspace.path(),
        provider.clone(),
        None,
    )
    .await;

    control
        .set_plan_mode(true)
        .await
        .expect("set_plan_mode queued");
    input
        .submit("Plan the queue redesign")
        .await
        .expect("prompt queued");

    let plan_id = wait_for_plan_approval(&mut stream, 1).await;
    assert!(runtime.awaiting_plan_approval().await);

    input
        .submit("Can we keep the migration in a separate PR?")
        .await
        .expect("chat follow-up queued");

    let mut saw_reverted_draft = false;
    let mut saw_final_answer = false;
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while let Some(event) = stream.next_event().await.expect("next event") {
            match event {
                RuntimeEvent::PlanSaved { plan, .. }
                    if plan.summary.id == plan_id
                        && plan.summary.status == PlanDocumentStatus::Draft
                        && plan.summary.revision == 1 =>
                {
                    saw_reverted_draft = true;
                }
                RuntimeEvent::AssistantMessage { text, .. }
                    if text.contains("Reviewed the draft plan") =>
                {
                    saw_final_answer = true;
                }
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                } if saw_final_answer => break,
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for reverted draft follow-up");

    assert!(saw_reverted_draft);
    assert!(saw_final_answer);
    assert!(!runtime.awaiting_plan_approval().await);
    let snapshot = runtime.plan_session_snapshot().await;
    assert_eq!(snapshot.mode, PlanModeState::Active);
    assert_eq!(snapshot.active_plan_id, Some(plan_id));
    assert_eq!(snapshot.awaiting_approval_plan_id, None);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].stable_prefix_hash(),
        requests[1].stable_prefix_hash()
    );
    assert_eq!(
        requests[1].stable_prefix_hash(),
        requests[2].stable_prefix_hash()
    );
    assert_eq!(requests[0].tools(), requests[1].tools());
    assert_eq!(requests[1].tools(), requests[2].tools());

    control.close().await.expect("session closes");
}

#[tokio::test(flavor = "current_thread")]
async fn user_chat_message_clearing_awaiting_approval_persists_across_reload_even_if_step_fails() {
    let dir = tempdir().expect("store tempdir");
    let workspace = tempdir().expect("workspace tempdir");
    let store = FileSessionStore::new(dir.path());
    let session_name = "plan-chat-clear-persists-on-fail";

    let provider = Arc::new(ScriptedProvider::with_results(vec![
        Ok(ModelResponse::new(
            vec![
                tool_call(
                    "c1",
                    "apply_patch",
                    json!({
                        "path": ".merry/plans/20261217-120000-durable-draft.md",
                        "content": "# Durable Draft\n\nv1"
                    }),
                ),
                tool_call("c2", "exit_plan_mode", json!({})),
            ],
            FinishReason::ToolCalls,
            None,
        )),
        Err(ModelError::invalid_request("simulated provider failure")),
    ]));

    let (runtime, mut stream, input, control) = start_interactive_plan_agent(
        session_name,
        workspace.path(),
        provider,
        Some(store.clone()),
    )
    .await;

    control
        .set_plan_mode(true)
        .await
        .expect("set_plan_mode queued");
    input
        .submit("Draft the durable plan")
        .await
        .expect("prompt queued");

    let plan_id = wait_for_plan_approval(&mut stream, 1).await;
    assert!(runtime.awaiting_plan_approval().await);

    input
        .submit("Let us discuss this before approving")
        .await
        .expect("chat follow-up queued");

    let mut saw_plan_saved_draft = false;
    let mut saw_run_failed = false;
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while let Some(event) = stream.next_event().await.expect("next event") {
            match event {
                RuntimeEvent::PlanSaved { plan, .. }
                    if plan.summary.id == plan_id
                        && plan.summary.status == PlanDocumentStatus::Draft =>
                {
                    saw_plan_saved_draft = true;
                }
                RuntimeEvent::RunFailed { .. } => saw_run_failed = true,
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                } if saw_run_failed => break,
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for failed follow-up turn");
    assert!(saw_plan_saved_draft && saw_run_failed);

    control.close().await.expect("session closes");
    drop(stream);
    drop(runtime);

    let session_id = SessionId::new(session_name).expect("valid session id");
    let loaded = LoadedSession::load(&store, &session_id)
        .await
        .expect("session reloads cleanly");
    let resumed = Runtime::builder(session_id)
        .session_store(store)
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .with_loaded_session(loaded)
        .coordinator_plan_tools()
        .build()
        .expect("resumed runtime builds");

    assert!(!resumed.awaiting_plan_approval().await);
    let snapshot = resumed.plan_session_snapshot().await;
    assert_eq!(snapshot.awaiting_approval_plan_id, None);
    assert_eq!(snapshot.active_plan_id, Some(plan_id));
    let docs = resumed.plan_documents().await;
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].summary.status, PlanDocumentStatus::Draft);
}
