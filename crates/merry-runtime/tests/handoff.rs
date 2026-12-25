use futures_util::StreamExt;
use merry_core::{
    AgentRunState, PlanDocumentStatus, PlanId, PlanModeState, PlanReviewDecision, ProviderName,
    RuntimeEvent, RuntimeJournalPayload, SessionId,
};
use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelName,
    ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse,
    ModelStreamContext, ModelToolCall, ModelToolCallId, ToolArguments,
};
use merry_runtime::{
    Agent, AgentConfig, AgentControl, AgentEventStream, AgentInput, AgentLoopConfig,
    ChannelPermissionAdmissionSource, CompactedCheckpoint, FileSessionStore,
    PermissionReviewRequest, PlanError, Runtime, RuntimeBuilder, RuntimeError, RuntimeModelRole,
    StepContext, StepInput,
};
use serde_json::json;
use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::tempdir;
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

#[path = "handoff/handoff_session_tool.rs"]
mod handoff_session_tool;
#[path = "handoff/model_exit.rs"]
mod model_exit;
#[path = "handoff/model_exit_guardrails.rs"]
mod model_exit_guardrails;
#[path = "handoff/permission_modes.rs"]
mod permission_modes;
#[path = "handoff/todos.rs"]
mod todos;

const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

struct RecordingProvider {
    name: ProviderName,
    capabilities: ModelCapabilities,
    responses: Mutex<VecDeque<Result<ModelResponse, ModelError>>>,
    requests: Mutex<Vec<ModelRequest>>,
    started: Option<Arc<Notify>>,
    wait_cancel: bool,
    on_request: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl RecordingProvider {
    fn new(name: &str, responses: Vec<ModelResponse>) -> Self {
        Self {
            name: ProviderName::new(name).expect("valid provider name"),
            capabilities: ModelCapabilities::new(
                true,
                true,
                false,
                true,
                Some(64_000),
                Some(8_192),
            )
            .expect("valid capabilities"),
            responses: Mutex::new(responses.into_iter().map(Ok).collect()),
            requests: Mutex::new(Vec::new()),
            started: None,
            wait_cancel: false,
            on_request: None,
        }
    }

    fn with_on_request(mut self, callback: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_request = Some(Arc::new(callback));
        self
    }

    fn blocking_until_cancelled(name: &str, started: Arc<Notify>) -> Self {
        Self {
            started: Some(started),
            wait_cancel: true,
            ..Self::new(name, Vec::new())
        }
    }

    fn recorded_requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &ProviderName {
        &self.name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            self.requests.lock().expect("requests lock").push(request);
            if let Some(callback) = &self.on_request {
                callback();
            }
            if let Some(started) = &self.started {
                started.notify_one();
            }
            if self.wait_cancel {
                context.cancellation_token().cancelled().await;
                return Err(ModelError::Cancelled);
            }
            let response = self
                .responses
                .lock()
                .expect("responses lock")
                .pop_front()
                .expect("scripted provider has response")?;
            let events = vec![Ok(ModelEvent::Completed { response })];
            Ok(Box::pin(futures_util::stream::iter(events)) as ModelEventStream)
        })
    }
}

fn text_response(text: &str) -> ModelResponse {
    ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None)
}

fn tool_call_output(call_id: &str, name: &str, args: serde_json::Value) -> ModelOutput {
    let map = args.as_object().cloned().expect("json object args");
    ModelOutput::ToolCall {
        call: ModelToolCall::new(
            ModelToolCallId::new(call_id).expect("call id"),
            merry_core::ToolName::new(name).expect("tool name"),
            ToolArguments::new(map),
        ),
    }
}

fn tool_response(calls: Vec<ModelOutput>) -> ModelResponse {
    ModelResponse::new(calls, FinishReason::ToolCalls, None)
}

fn write_workspace_plan(workspace: &Path, rel_path: &str, content: &str) -> PathBuf {
    let disk_plan = workspace.join(rel_path);
    fs::create_dir_all(disk_plan.parent().expect("plans dir")).expect("create plans dir");
    fs::write(&disk_plan, content).expect("write plan");
    disk_plan
}

fn write_legacy_plan_journal(
    store_dir: &Path,
    session_id: &SessionId,
    file_name: &str,
    title: &str,
) {
    let session_dir = store_dir.join(session_id.as_str());
    fs::create_dir_all(&session_dir).expect("session dir");
    let header = json!({
        "type": "header",
        "format_version": 1,
        "session_id": session_id.as_str(),
    });
    let commit = json!({
        "type": "commit",
        "state": {
            "next_sequence": 3,
            "plan_mode": {
                "op": "set",
                "value": {
                    "mode": "active",
                    "was_previously_active": true,
                    "reminder_count": 1,
                    "pending_exit_reminder": false,
                    "active_plan_id": "plan-1",
                    "next_plan_sequence": 2,
                    "plans": [{
                        "id": "plan-1",
                        "title": title,
                        "file_name": file_name,
                        "status": "draft",
                        "revision": 1,
                        "created_at_ms": 1000,
                        "updated_at_ms": 2000
                    }]
                }
            }
        }
    });
    fs::write(
        session_dir.join("journal.jsonl"),
        format!("{header}\n{commit}\n"),
    )
    .expect("write legacy journal");
}

fn runtime_builder(
    session_name: &str,
    provider: Arc<RecordingProvider>,
    workspace: &Path,
) -> RuntimeBuilder {
    Runtime::builder(SessionId::new(session_name).expect("session id"))
        .model_provider(provider, ModelName::new("test/primary").expect("model"))
        .workspace_root(workspace)
        .workspace_writable(true)
        .coordinator_plan_tools()
        .session_handoff_supported(true)
}

struct HandoffHarness {
    runtime: Runtime,
    provider: Arc<RecordingProvider>,
    events: AgentEventStream,
    input: AgentInput,
    control: AgentControl,
    perm_rx: Option<tokio::sync::mpsc::Receiver<PermissionReviewRequest>>,
}

impl HandoffHarness {
    fn start(
        runtime: Runtime,
        provider: Arc<RecordingProvider>,
        perm_rx: Option<tokio::sync::mpsc::Receiver<PermissionReviewRequest>>,
    ) -> Self {
        let agent = Agent::new(
            runtime.clone(),
            AgentConfig::from_loop_config(AgentLoopConfig::default()),
        );
        let (events, input, control) = agent
            .start_session(StepContext::default())
            .expect("interactive session starts")
            .split();
        Self {
            runtime,
            provider,
            events,
            input,
            control,
            perm_rx,
        }
    }

    async fn start_with_host(
        session_name: &str,
        workspace: &Path,
        responses: Vec<ModelResponse>,
        mode: merry_runtime::PermissionReviewMode,
        arm_plan_mode: bool,
    ) -> Self {
        let (perm_source, perm_rx) = ChannelPermissionAdmissionSource::channel(4);
        let provider = Arc::new(RecordingProvider::new(session_name, responses));
        let runtime = runtime_builder(session_name, provider.clone(), workspace)
            .permission_review_mode(mode)
            .permission_admission_source(Arc::new(perm_source))
            .build()
            .expect("runtime builds");
        if arm_plan_mode {
            runtime.set_plan_mode(true, false).await.expect("arm plan");
        }
        Self::start(runtime, provider, Some(perm_rx))
    }

    fn perm_rx(&mut self) -> &mut tokio::sync::mpsc::Receiver<PermissionReviewRequest> {
        self.perm_rx.as_mut().expect("host permission receiver")
    }

    async fn close(mut self) {
        self.control.close().await.expect("close succeeds");
        timeout(EVENT_TIMEOUT, self.events.wait_until_closed())
            .await
            .expect("stream close timed out")
            .expect("stream closes");
    }
}

async fn wait_for_event_until<T>(
    events: &mut AgentEventStream,
    label: &str,
    mut predicate: impl FnMut(RuntimeEvent) -> Option<T>,
) -> T {
    timeout(EVENT_TIMEOUT, async {
        while let Some(event) = events.next_event().await.expect("event") {
            if let Some(done) = predicate(event) {
                return done;
            }
        }
        panic!("event stream ended before {label}");
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

async fn wait_for_waiting(events: &mut AgentEventStream) {
    wait_for_event_until(events, "WaitingForInput", |event| {
        matches!(
            event,
            RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput
            }
        )
        .then_some(())
    })
    .await;
}

async fn wait_for_plan_review_pause(events: &mut AgentEventStream) -> PlanId {
    let mut plan_id = None;
    wait_for_event_until(events, "plan review pause", |event| match event {
        RuntimeEvent::PlanApprovalRequested { plan, .. } => {
            plan_id = Some(plan.summary.id);
            None
        }
        RuntimeEvent::AgentRunStateChanged {
            state: AgentRunState::WaitingForInput,
        } => plan_id.take(),
        _ => None,
    })
    .await
}

async fn wait_for_tool_diagnostic(events: &mut AgentEventStream, call_id: &str) -> String {
    let mut code = None;
    wait_for_event_until(
        events,
        &format!("tool failure {call_id}"),
        |event| match event {
            RuntimeEvent::ToolCallFinished { result, .. }
                if result.call_id().as_str() == call_id =>
            {
                code = Some(
                    result
                        .diagnostic()
                        .unwrap_or_else(|| panic!("expected diagnostic for {call_id}"))
                        .code()
                        .to_owned(),
                );
                None
            }
            RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            } => code.take(),
            _ => None,
        },
    )
    .await
}

async fn wait_for_plan_approved(
    events: &mut AgentEventStream,
    expected_handoff: bool,
) -> (PlanId, Option<String>) {
    let mut approved = None;
    wait_for_event_until(events, "plan approval + waiting", |event| match event {
        RuntimeEvent::PlanReviewed {
            plan_id,
            decision: PlanReviewDecision::Approved { note, handoff },
            ..
        } if handoff == expected_handoff => {
            approved = Some((plan_id, note));
            None
        }
        RuntimeEvent::AgentRunStateChanged {
            state: AgentRunState::WaitingForInput,
        } => approved.take(),
        _ => None,
    })
    .await
}

fn init_fake_git_repo(root: &Path) {
    let git_dir = root.join(".git");
    fs::create_dir_all(git_dir.join("objects")).expect("objects");
    fs::create_dir_all(git_dir.join("info")).expect("info");
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
}

async fn run_one_text_step(runtime: &Runtime, prompt: &str) {
    let mut stream = runtime
        .step(
            StepInput::user_text(prompt).expect("valid user text"),
            StepContext::default(),
        )
        .expect("step starts");
    let completed = timeout(EVENT_TIMEOUT, async {
        let mut done = false;
        while let Some(event) = stream.next().await {
            if matches!(event.payload, RuntimeJournalPayload::StepCompleted) {
                done = true;
            }
        }
        done
    })
    .await
    .expect("step timed out");
    assert!(completed, "step for {prompt:?} should complete");
}

fn sample_distilled_markdown(title: &str) -> String {
    format!(
        "```markdown\n\
         # Handoff: {title}\n\n\
         ## Objective & Non-Goals\nShip clean handoff.\n\n\
         ## Settled Decisions (Why)\nUse Segment 3 for KV cache hit.\n\n\
         ## Verified Anchors (`path:line`)\n- `crates/merry-runtime/src/handoff.rs:1`\n\n\
         ## Current State & Already Completed\nPlan approved.\n\n\
         ## Ruled-Out Paths & Pitfalls\nNever inject into Segment 5.\n\n\
         ## Verification Commands & Acceptance Criteria\n- `cargo test -p merry-runtime`\n\n\
         ## Suggested Slices (Merge-First)\n1. Single cohesive vertical slice.\n\
         ```"
    )
}

#[tokio::test(flavor = "current_thread")]
async fn plan_approve_handoff_rereads_disk_persists_state_and_never_races_session_a() {
    let workspace = tempdir().expect("workspace");
    let store_dir = tempdir().expect("store");
    let store = FileSessionStore::new(store_dir.path());
    let plan_rel = ".merry/plans/20261217-120000-auth-handoff.md";
    let disk_plan = write_workspace_plan(
        workspace.path(),
        plan_rel,
        "# Auth Handoff\n\nInitial draft.\n",
    );

    let provider = Arc::new(RecordingProvider::new(
        "session-a-provider",
        vec![tool_response(vec![tool_call_output(
            "call-exit-1",
            "exit_plan_mode",
            json!({ "file_path": plan_rel }),
        )])],
    ));
    let session_id = SessionId::new("session-a-plan-handoff").expect("session id");
    let runtime = runtime_builder(session_id.as_str(), provider.clone(), workspace.path())
        .session_store(store)
        .build()
        .expect("runtime builds");
    runtime.set_plan_mode(true, false).await.expect("arm plan");
    let mut h = HandoffHarness::start(runtime.clone(), provider.clone(), None);

    h.input
        .submit("Submit the auth handoff plan.")
        .await
        .expect("submit");
    let plan_id = wait_for_plan_review_pause(&mut h.events).await;
    assert_eq!(provider.recorded_requests().len(), 1);

    // User edits the plan externally on disk right before clicking Approve & Handoff.
    let edited_content = "# Auth Handoff\n\nExternally edited before handoff.\n";
    fs::write(&disk_plan, edited_content).expect("external edit");

    h.control
        .resolve_plan_review(
            plan_id.clone(),
            PlanReviewDecision::Approved {
                note: Some("Prioritize tests".to_owned()),
                handoff: true,
            },
        )
        .await
        .expect("resolve_plan_review succeeds");

    let (mut saw_approved, mut saw_inactive) = (false, false);
    wait_for_event_until(
        &mut h.events,
        "handoff review + inactive",
        |event| match event {
            RuntimeEvent::PlanReviewed {
                plan_id: reviewed_id,
                decision:
                    PlanReviewDecision::Approved {
                        note,
                        handoff: true,
                    },
                ..
            } => {
                assert_eq!(reviewed_id, plan_id);
                assert_eq!(note.as_deref(), Some("Prioritize tests"));
                saw_approved = true;
                None
            }
            RuntimeEvent::PlanModeChanged {
                mode: PlanModeState::Inactive,
                ..
            } => {
                saw_inactive = true;
                (saw_approved && saw_inactive).then_some(())
            }
            _ => None,
        },
    )
    .await;

    h.close().await;
    assert_eq!(provider.recorded_requests().len(), 1);
    let snapshot = runtime.plan_session_snapshot().await;
    assert_eq!(snapshot.mode, PlanModeState::Inactive);
    assert_eq!(snapshot.plans[0].status, PlanDocumentStatus::Approved);
    assert_eq!(runtime.plan_documents().await[0].content, edited_content);
    assert!(
        !store_dir
            .path()
            .join(session_id.as_str())
            .join("plans")
            .exists(),
        "session store must not create legacy plans/ backup directory"
    );

    // S4: terminal plans reject repeat approval with PlanNotEditable.
    let repeat_err = runtime
        .approve_plan(plan_id, None, false)
        .await
        .expect_err("already approved plan must reject repeat approval");
    assert!(matches!(
        repeat_err,
        RuntimeError::Plan {
            source: PlanError::PlanNotEditable {
                status: PlanDocumentStatus::Approved,
                ..
            }
        }
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn approve_plan_errors_explicitly_when_workspace_file_is_deleted_on_disk() {
    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-120500-missing.md";
    let disk_plan = write_workspace_plan(workspace.path(), plan_rel, "# Ephemeral\n\nBody.\n");
    let provider = Arc::new(RecordingProvider::new(
        "missing-disk-provider",
        vec![tool_response(vec![tool_call_output(
            "c-rev",
            "exit_plan_mode",
            json!({ "file_path": plan_rel }),
        )])],
    ));
    let runtime = runtime_builder("session-missing-disk", provider.clone(), workspace.path())
        .build()
        .expect("builds");
    runtime.set_plan_mode(true, false).await.expect("arm");
    let mut h = HandoffHarness::start(runtime.clone(), provider, None);

    h.input.submit("Submit plan.").await.expect("submit");
    let plan_id = wait_for_plan_review_pause(&mut h.events).await;
    fs::remove_file(&disk_plan).expect("delete workspace plan");

    let err = runtime
        .approve_plan(plan_id.clone(), None, false)
        .await
        .expect_err("missing disk plan must not silently approve stale cache");
    assert!(
        matches!(
            err,
            RuntimeError::Plan {
                source: PlanError::WorkspaceFileUnavailable { .. }
            }
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        runtime.plan_session_snapshot().await.mode,
        PlanModeState::Active
    );

    // R3: `request_plan_changes` must NOT be blocked when the disk plan file was deleted,
    // so the user can instruct the model to rewrite the missing plan.
    let (revised_doc, _) = runtime
        .request_plan_changes(plan_id, "Rewrite the deleted plan file.".to_owned())
        .await
        .expect("request_plan_changes succeeds even when disk plan file is missing");
    assert_eq!(revised_doc.summary.status, PlanDocumentStatus::Draft);
    assert_eq!(
        runtime.plan_session_snapshot().await.mode,
        PlanModeState::Active
    );
    h.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_during_plan_handoff_approval_leaves_session_state_unmodified() {
    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-120600-cancel-atomic.md";
    write_workspace_plan(workspace.path(), plan_rel, "# Atomic Cancel\n\nSteps.\n");
    let mut h = HandoffHarness::start_with_host(
        "session-cancel-atomic",
        workspace.path(),
        vec![tool_response(vec![tool_call_output(
            "c-ho-cancel",
            "exit_plan_mode",
            json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
        )])],
        merry_runtime::PermissionReviewMode::HostDecisionOnly,
        true,
    )
    .await;

    h.input
        .submit("Approve and hand off.")
        .await
        .expect("submit");
    let req = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
        .await
        .expect("permission request")
        .expect("req");
    // Interrupt/cancel the turn while permission review is in flight, then approve the
    // stale request handle: R1/S1 require clean cancellation with zero half-committed state.
    h.control
        .interrupt(merry_runtime::InterruptReason::UserCancel, None)
        .await
        .expect("interrupt");
    let _ = req.approve("late approval");
    wait_for_waiting(&mut h.events).await;

    assert_eq!(
        h.runtime.plan_session_snapshot().await.mode,
        PlanModeState::Active,
        "cancelled handoff approval must not flip Plan Mode to Inactive"
    );
    assert!(
        h.runtime
            .plan_documents()
            .await
            .iter()
            .all(|doc| doc.summary.status != PlanDocumentStatus::Approved),
        "cancelled handoff approval must not leave an Approved plan document"
    );
    assert!(
        h.runtime.take_pending_session_handoff().is_none(),
        "cancelled handoff approval must not stage PendingSessionHandoff"
    );
    h.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn distill_handoff_uses_primary_role_is_read_only_writes_file_and_handles_collisions() {
    let workspace = tempdir().expect("workspace");
    init_fake_git_repo(workspace.path());

    let primary = Arc::new(RecordingProvider::new(
        "primary-provider",
        vec![
            text_response("Implemented step 1 in `src/auth.rs:42`."),
            text_response(&sample_distilled_markdown("Auth Refactor")),
            text_response(&sample_distilled_markdown("Auth Refactor")),
            text_response(&sample_distilled_markdown("认证模块重构")),
        ],
    ));
    let compactor = Arc::new(RecordingProvider::new("compactor-provider", vec![]));

    let session_id = SessionId::new("session-a-distill").expect("session id");
    let runtime = Runtime::builder(session_id.clone())
        .model_provider(primary.clone(), ModelName::new("test/primary").expect("m"))
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            compactor.clone(),
            ModelName::new("test/compactor").expect("m"),
        )
        .compacted_checkpoint(
            CompactedCheckpoint::new("Earlier checkpoint summary.").expect("checkpoint"),
        )
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .build()
        .expect("runtime builds");

    run_one_text_step(&runtime, "Inspect auth.rs and prepare next steps.").await;
    let transcript_before = runtime.session_transcript().await.expect("transcript");
    let checkpoint_before = runtime.compacted_checkpoint_summary().await;

    let first = runtime
        .distill_handoff(
            Some("focus on \"auth\" tests".to_owned()),
            CancellationToken::new(),
        )
        .await
        .expect("first distillation succeeds");

    let primary_requests = primary.recorded_requests();
    assert_eq!(primary_requests.len(), 2);
    assert!(
        compactor.recorded_requests().is_empty(),
        "handoff distillation must use Primary rather than ContextCompaction"
    );
    let distill_req_json = serde_json::to_string(&primary_requests[1]).expect("request json");
    assert!(
        distill_req_json.contains("Use the user's language"),
        "handoff system prompt should instruct using the user's language: {distill_req_json}"
    );
    assert!(
        distill_req_json.contains("using the user's language for the title and prose"),
        "handoff user prompt should reinforce using the user's language: {distill_req_json}"
    );
    assert_eq!(
        runtime.session_transcript().await.expect("t"),
        transcript_before
    );
    assert_eq!(
        runtime.compacted_checkpoint_summary().await,
        checkpoint_before
    );

    let exclude = fs::read_to_string(workspace.path().join(".git/info/exclude")).expect("exclude");
    assert!(exclude.contains(".merry/handoffs/"), "{exclude}");

    assert_eq!(first.source_session_id, session_id);
    assert_eq!(first.title, "Auth Refactor");
    assert!(first.relative_path.starts_with(".merry/handoffs/"));
    assert!(first.relative_path.ends_with("-auth-refactor.md"));
    let yaml_body = first
        .content
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n").map(|(yaml, _)| yaml))
        .expect("YAML frontmatter");
    let parsed: std::collections::BTreeMap<String, String> =
        serde_norway::from_str(yaml_body).expect("valid frontmatter YAML");
    assert_eq!(
        parsed.get("source_session_id").map(String::as_str),
        Some("session-a-distill")
    );
    assert!(parsed.contains_key("created_at"));
    assert_eq!(
        parsed.get("focus").map(String::as_str),
        Some("focus on \"auth\" tests")
    );
    assert!(first.content.contains("# Handoff: Auth Refactor"));
    assert!(!first.content.contains("```markdown"));
    assert_eq!(
        fs::read_to_string(workspace.path().join(&first.relative_path)).expect("disk file"),
        first.content
    );

    let second = runtime
        .distill_handoff(None, CancellationToken::new())
        .await
        .expect("second distillation succeeds");
    assert_ne!(first.relative_path, second.relative_path);
    assert!(workspace.path().join(&second.relative_path).is_file());

    // Localized title is preserved for display/topic while `.md` filename stays ASCII-only.
    let localized = runtime
        .distill_handoff(Some("只整理认证模块".to_owned()), CancellationToken::new())
        .await
        .expect("localized distillation succeeds");
    assert_eq!(localized.title, "认证模块重构");
    assert!(
        localized.relative_path.is_ascii() && localized.relative_path.ends_with("-handoff.md"),
        "expected ASCII English handoff filename, got {}",
        localized.relative_path
    );
    assert!(workspace.path().join(&localized.relative_path).is_file());
    assert_eq!(primary.recorded_requests().len(), 4);
    assert!(compactor.recorded_requests().is_empty());

    // Primary-only runtime without ContextCompaction configured also distills cleanly.
    let primary_only = Arc::new(RecordingProvider::new(
        "primary-only",
        vec![
            text_response("Ready."),
            text_response(&sample_distilled_markdown("Primary Only Title")),
        ],
    ));
    let primary_only_runtime = Runtime::builder(SessionId::new("primary-only-ses").expect("id"))
        .model_provider(
            primary_only.clone(),
            ModelName::new("test/primary").expect("m"),
        )
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .build()
        .expect("primary-only runtime builds");
    run_one_text_step(&primary_only_runtime, "Hello").await;
    let primary_only_outcome = primary_only_runtime
        .distill_handoff(None, CancellationToken::new())
        .await
        .expect("primary-only distillation succeeds");
    assert_eq!(primary_only_outcome.title, "Primary Only Title");
    assert_eq!(primary_only.recorded_requests().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn distill_handoff_enforces_writable_non_empty_and_cancellation_boundaries() {
    let workspace = tempdir().expect("workspace");

    let ro_provider = Arc::new(RecordingProvider::new("ro-provider", vec![]));
    let ro_runtime = Runtime::builder(SessionId::new("ro-ses").expect("id"))
        .model_provider(
            ro_provider.clone(),
            ModelName::new("test/primary").expect("m"),
        )
        .workspace_root(workspace.path())
        .workspace_writable(false)
        .build()
        .expect("runtime builds");
    assert!(matches!(
        ro_runtime
            .distill_handoff(None, CancellationToken::new())
            .await,
        Err(RuntimeError::HandoffUnavailable { .. })
    ));
    assert!(ro_provider.recorded_requests().is_empty());

    let empty_provider = Arc::new(RecordingProvider::new("empty-provider", vec![]));
    let empty_runtime = Runtime::builder(SessionId::new("empty-ses").expect("id"))
        .model_provider(
            empty_provider.clone(),
            ModelName::new("test/primary").expect("m"),
        )
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .build()
        .expect("runtime builds");
    assert!(matches!(
        empty_runtime.distill_handoff(None, CancellationToken::new()).await,
        Err(RuntimeError::HandoffUnavailable { ref message }) if message.contains("empty session")
    ));

    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    assert!(matches!(
        empty_runtime.distill_handoff(None, pre_cancelled).await,
        Err(RuntimeError::HandoffCancelled)
    ));

    let started = Arc::new(Notify::new());
    let blocking_primary = Arc::new(RecordingProvider::blocking_until_cancelled(
        "blocking-primary",
        Arc::clone(&started),
    ));
    let unused_compactor = Arc::new(RecordingProvider::new("unused-compactor", vec![]));
    let cancel_runtime = Runtime::builder(SessionId::new("cancel-ses").expect("id"))
        .model_provider(blocking_primary, ModelName::new("test/primary").expect("m"))
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            unused_compactor.clone(),
            ModelName::new("test/compactor").expect("m"),
        )
        .compacted_checkpoint(
            CompactedCheckpoint::new("Some work to distill.").expect("checkpoint"),
        )
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .build()
        .expect("runtime builds");

    let token = CancellationToken::new();
    let cancel_token = token.clone();
    let task = tokio::spawn({
        let runtime = cancel_runtime.clone();
        async move { runtime.distill_handoff(None, token).await }
    });
    timeout(EVENT_TIMEOUT, started.notified())
        .await
        .expect("blocking primary started");
    cancel_token.cancel();
    assert!(matches!(
        task.await.expect("task joins"),
        Err(RuntimeError::HandoffCancelled)
    ));
    assert!(unused_compactor.recorded_requests().is_empty());
    assert!(!workspace.path().join(".merry/handoffs").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn handoff_first_user_message_achieves_segment_3_kv_cache_prefix_hit() {
    let provider = Arc::new(RecordingProvider::new(
        "session-b-provider",
        vec![
            text_response("Understood, implementing Slice 1."),
            text_response("All checks green."),
        ],
    ));
    let runtime = Runtime::builder(SessionId::new("session-b-kv-cache").expect("id"))
        .model_provider(provider.clone(), ModelName::new("test/primary").expect("m"))
        .coordinator_plan_tools()
        .build()
        .expect("runtime builds");

    run_one_text_step(
        &runtime,
        "<merry_handoff source_session=\"session-a\" source_file=\".merry/plans/20261217-auth.md\" launch=\"orchestrate\">\n<handoff_document>\n# Auth Plan\n- Step 1\n</handoff_document>\n</merry_handoff>",
    )
    .await;
    run_one_text_step(&runtime, "Run final verification now.").await;

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].input().starts_with(requests[0].input()));
    assert_eq!(requests[0].tools(), requests[1].tools());
}

#[tokio::test(flavor = "current_thread")]
async fn distill_handoff_honors_context_window_override_over_provider_capability() {
    let workspace = tempdir().expect("workspace");
    let provider = Arc::new(RecordingProvider::new(
        "override-provider",
        vec![text_response(&sample_distilled_markdown(
            "Bounded Override",
        ))],
    ));
    let runtime = Runtime::builder(SessionId::new("session-window-override").expect("id"))
        .model_provider(provider.clone(), ModelName::new("test/primary").expect("m"))
        .context_window_tokens(std::num::NonZeroU64::new(4_096).expect("non-zero"))
        .compacted_checkpoint(CompactedCheckpoint::new("x".repeat(12_000)).expect("checkpoint"))
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .build()
        .expect("runtime builds");

    let outcome = runtime
        .distill_handoff(None, CancellationToken::new())
        .await
        .expect("distillation succeeds");
    assert_eq!(outcome.title, "Bounded Override");

    let requests = provider.recorded_requests();
    assert_eq!(requests[0].generation().max_output_tokens(), Some(2_048));
    assert!(
        serde_json::to_string(&requests[0])
            .expect("json")
            .contains("middle bytes omitted")
    );
}
