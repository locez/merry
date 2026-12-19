use super::{RunExitStatus, persistence::HeadlessRunPersistence};
use tokio_util::sync::CancellationToken;

async fn run_agent_loop_with_persistence<W, F>(
    session: &CodingSessionHandle,
    task: &str,
    writer: W,
    review_result: F,
    persistence: HeadlessRunPersistence<'_>,
) -> Result<RunExitStatus, CliError>
where
    W: AsyncWrite + Unpin,
    F: std::future::Future<Output = Result<(), CliError>>,
{
    super::persistence::run_agent_loop_with_persistence(
        session,
        task,
        writer,
        review_result,
        persistence,
        CancellationToken::new(),
    )
    .await
}
use crate::{
    cli_error::{CliError, unexpected},
    coding::{ActionProcessBackend, CodingSubagentsConfig, HeadlessCodingRuntimeInput},
    headless_review::{HeadlessPermissionReviewer, ReviewInputChannel},
    session_list::TuiSessionMetadata,
    testing::{
        FakeProcessRunner, ScriptedProvider, build_headless_coding, fixed_process_backend,
        model_name, resume_headless_coding,
    },
};
use merry::coding::CodingSessionHandle;
use merry::events::SessionTranscriptItem;
use merry::events::{SessionId, ToolInputSchema, ToolName, ToolOutput, ToolSpec};
use merry::process::ProcessRunner;
use merry::process::ProcessSession;
use merry::profiles::DEFAULT_CODING_AGENT_MAX_MODEL_TURNS;
use merry::providers::{
    FinishReason, GenerationConfig, ModelError, ModelEvent, ModelOutput, ModelProvider,
    ModelResponse, ModelToolCall, ModelToolCallId, ToolArguments,
};
use merry::runtime::{
    RegisteredTool, ToolExecutionContext, ToolExecutionError, ToolExecutor, ToolExecutorFuture,
};
use merry::{AgentLoopConfig, FileSessionStore};
use std::{
    io,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::io::AsyncWrite;

fn completing_provider(text: &str) -> ScriptedProvider {
    ScriptedProvider::new(vec![vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    })]])
}

fn incomplete_provider() -> ScriptedProvider {
    ScriptedProvider::new(vec![vec![Err(ModelError::Cancelled)]])
}

fn infrastructure_error_provider(tool_name: &str) -> ScriptedProvider {
    ScriptedProvider::new(vec![vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new("call-runtime-settlement-error").expect("valid call id"),
                ToolName::new(tool_name).expect("valid tool name"),
                ToolArguments::try_from(serde_json::json!({})).expect("valid tool arguments"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
    })]])
}

struct InfrastructureErrorExecutor;

impl ToolExecutor for InfrastructureErrorExecutor {
    fn execute<'a>(
        &'a self,
        _call: merry::events::PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async {
            Err(ToolExecutionError::infrastructure(
                "temporary executor outage",
            ))
        })
    }
}

fn infrastructure_error_tool(tool_name: &str) -> RegisteredTool {
    let schema = schemars::Schema::try_from(serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    }))
    .expect("test tool schema should be valid");
    let spec = ToolSpec::new(
        ToolName::new(tool_name).expect("valid tool name"),
        "Exercise runtime settlement failure",
        ToolInputSchema::new(schema).expect("valid tool input schema"),
    )
    .expect("valid tool spec");
    RegisteredTool::read_only(spec, Arc::new(InfrastructureErrorExecutor))
}

fn fake_process_backend() -> ActionProcessBackend {
    let runner: Arc<dyn ProcessRunner> = Arc::new(FakeProcessRunner::succeeding(""));
    let permissioned_factory = Arc::new(
        merry::process::StaticPermissionedProcessRunnerFactory::new(Arc::clone(&runner)),
    );
    fixed_process_backend(ProcessSession::from_parts(
        merry::process::AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
        runner,
        permissioned_factory,
    ))
}

fn headless_input<'a>(
    session_id: &'a str,
    workspace: &'a Path,
    provider: Arc<dyn ModelProvider>,
) -> HeadlessCodingRuntimeInput<'a> {
    HeadlessCodingRuntimeInput {
        session_id,
        root: workspace,
        provider,
        model: model_name(),
        process_backend: fake_process_backend(),
        extra_tools: Vec::new(),
        automatic_compaction: merry::CompactionConfig::disabled(),
        history_retention: merry::HistoryRetention::default(),
        retry_policy: None,
        context_compaction: None,
        approval_review: None,
        context_window_tokens: None,
        catalog_context_window: None,
        skill_roots: Vec::new(),
        skill_catalog: None,
        global_instructions: None,
        subagents: CodingSubagentsConfig::default(),
        workspace_tool_limits: None,
        workspace_writable: true,
        host_path_policy: merry::paths::HostPathPolicy::new(),
    }
}

fn build_runtime(
    session_id: &SessionId,
    workspace: &Path,
    provider: Arc<dyn ModelProvider>,
) -> CodingSessionHandle {
    build_runtime_with_tools(session_id, workspace, provider, Vec::new())
}

fn build_runtime_with_tools(
    session_id: &SessionId,
    workspace: &Path,
    provider: Arc<dyn ModelProvider>,
    extra_tools: Vec<RegisteredTool>,
) -> CodingSessionHandle {
    let mut input = headless_input(session_id.as_str(), workspace, provider);
    input.extra_tools = extra_tools;
    CodingSessionHandle::from_runtime(build_headless_coding(input).expect("runtime should build"))
}

fn metadata(session_id: &SessionId, workspace: &Path) -> TuiSessionMetadata {
    let mut metadata = TuiSessionMetadata::new(session_id.clone(), workspace.to_path_buf(), 0);
    metadata.headless = true;
    metadata
}

async fn resumed_transcript(
    session_id: &SessionId,
    workspace: &Path,
    store: FileSessionStore,
) -> Vec<SessionTranscriptItem> {
    let resumed = resume_headless_coding(
        headless_input(
            session_id.as_str(),
            workspace,
            Arc::new(completing_provider("unused resumed answer")),
        ),
        store,
    )
    .await
    .expect("persisted session should resume");
    resumed
        .session_transcript()
        .await
        .expect("resumed transcript should be available")
}

fn assert_transcript_contains_user_input(transcript: &[SessionTranscriptItem], expected: &str) {
    assert!(
        transcript.iter().any(|item| matches!(
            item,
            SessionTranscriptItem::UserMessage { text, .. } if text == expected
        )),
        "persisted transcript should contain {expected:?}: {transcript:?}"
    );
}

fn assert_transcript_records_abandoned_tool_call(transcript: &[SessionTranscriptItem]) {
    assert!(
        transcript.iter().any(|item| matches!(
            item,
            SessionTranscriptItem::ToolResult {
                result,
                output: Some(ToolOutput::Text { text }),
                ..
            } if result
                .diagnostic()
                .is_some_and(|d| d.code() == "tool_abandoned_by_run_settlement")
                && text.starts_with("Tool execution was abandoned:")
        )),
        "settlement should record why the pending call never resolved: {transcript:?}"
    );
}

struct FailingWriter {
    kind: io::ErrorKind,
    message: &'static str,
}

impl FailingWriter {
    const fn new(kind: io::ErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }
}

impl AsyncWrite for FailingWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::Error::new(self.kind, self.message)))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::new(self.kind, self.message)))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn runtime_settlement_error_is_persisted_and_partial_state_can_resume() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let store = FileSessionStore::new(temp.path().join("sessions"));
    let session_id = SessionId::new("runtime-settlement-error-save").expect("valid session id");
    let tool_name = "runtime_settlement_failure";
    let runtime = build_runtime_with_tools(
        &session_id,
        &workspace,
        Arc::new(infrastructure_error_provider(tool_name)),
        vec![infrastructure_error_tool(tool_name)],
    );
    let result = run_agent_loop_with_persistence(
        &runtime,
        "retain this partial task",
        Vec::new(),
        async {
            Err(CliError::Unexpected(
                "injected runtime reviewer failure".to_owned(),
            ))
        },
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: true,
            session_store: store.clone(),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
    )
    .await;
    assert!(matches!(
        result,
        Err(CliError::Unexpected(message))
            if message.contains("temporary executor outage")
                && !message.contains("output")
                && !message.contains("reviewer")
    ));

    drop(runtime);
    let transcript = resumed_transcript(&session_id, &workspace, store).await;
    assert_transcript_contains_user_input(&transcript, "retain this partial task");
    assert_transcript_records_abandoned_tool_call(&transcript);
}

#[tokio::test(flavor = "current_thread")]
async fn save_error_precedes_runtime_settlement_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let invalid_store_root = temp.path().join("runtime-error-store-is-a-file");
    std::fs::write(&invalid_store_root, "not a directory")
        .expect("invalid store fixture should be written");
    let session_id = SessionId::new("runtime-error-save-precedence").expect("valid session id");
    let tool_name = "runtime_settlement_save_failure";
    let runtime = build_runtime_with_tools(
        &session_id,
        &workspace,
        Arc::new(infrastructure_error_provider(tool_name)),
        vec![infrastructure_error_tool(tool_name)],
    );
    let mut output = Vec::new();

    let result = run_agent_loop_with_persistence(
        &runtime,
        "save failure must win",
        &mut output,
        async { Ok(()) },
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: false,
            session_store: FileSessionStore::new(invalid_store_root),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
    )
    .await;
    match result {
        Err(CliError::Unexpected(message)) => {
            assert!(message.contains("session runtime-error-save-precedence could not be saved"));
            assert!(message.contains("session store IO error"));
            assert!(!message.contains("temporary executor outage"));
        }
        other => panic!("save failure should precede runtime failure, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn completed_jsonl_broken_pipe_cancels_and_persists_before_error_mapping() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let store = FileSessionStore::new(temp.path().join("sessions"));
    let session_id = SessionId::new("completed-broken-pipe-save").expect("valid session id");
    let provider = completing_provider("completed answer");
    let runtime = build_runtime(&session_id, &workspace, Arc::new(provider.clone()));

    let result = run_agent_loop_with_persistence(
        &runtime,
        "completed task",
        FailingWriter::new(io::ErrorKind::BrokenPipe, "closed JSONL consumer"),
        std::future::ready(Ok(())),
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: true,
            session_store: store.clone(),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
    )
    .await;
    assert!(matches!(result, Err(CliError::BrokenPipe)));

    drop(runtime);
    let transcript = resumed_transcript(&session_id, &workspace, store).await;
    assert_transcript_contains_user_input(&transcript, "completed task");
    assert!(transcript.iter().any(|item| matches!(
        item,
        SessionTranscriptItem::AssistantText { text } if text == "completed answer"
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn incomplete_terminal_run_is_persisted_and_remains_incomplete() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let store = FileSessionStore::new(temp.path().join("sessions"));
    let session_id = SessionId::new("incomplete-terminal-save").expect("valid session id");
    let runtime = build_runtime(&session_id, &workspace, Arc::new(incomplete_provider()));
    let mut output = Vec::new();

    let status = run_agent_loop_with_persistence(
        &runtime,
        "cancel this run",
        &mut output,
        std::future::ready(Ok(())),
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: false,
            session_store: store.clone(),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
    )
    .await
    .expect("an incomplete terminal run should persist");
    assert_eq!(status, RunExitStatus::Incomplete);

    drop(runtime);
    let transcript = resumed_transcript(&session_id, &workspace, store).await;
    assert_transcript_contains_user_input(&transcript, "cancel this run");
}

#[tokio::test(flavor = "current_thread")]
async fn incomplete_human_output_failure_still_persists() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let store = FileSessionStore::new(temp.path().join("sessions"));
    let session_id = SessionId::new("incomplete-output-save").expect("valid session id");
    let runtime = build_runtime(&session_id, &workspace, Arc::new(incomplete_provider()));

    let result = run_agent_loop_with_persistence(
        &runtime,
        "cancel with closed output",
        FailingWriter::new(io::ErrorKind::BrokenPipe, "closed human-output consumer"),
        std::future::ready(Ok(())),
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: false,
            session_store: store.clone(),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
    )
    .await;
    assert!(matches!(result, Err(CliError::BrokenPipe)));

    drop(runtime);
    let transcript = resumed_transcript(&session_id, &workspace, store).await;
    assert_transcript_contains_user_input(&transcript, "cancel with closed output");
}

#[tokio::test(flavor = "current_thread")]
async fn output_error_precedes_reviewer_error_after_persistence() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let store = FileSessionStore::new(temp.path().join("sessions"));
    let session_id = SessionId::new("output-review-ordering").expect("valid session id");
    let runtime = build_runtime(
        &session_id,
        &workspace,
        Arc::new(completing_provider("answer that cannot be presented")),
    );

    let result = run_agent_loop_with_persistence(
        &runtime,
        "ordering task",
        FailingWriter::new(io::ErrorKind::Other, "injected final output failure"),
        std::future::ready(Err(CliError::Unexpected(
            "injected reviewer presentation failure".to_owned(),
        ))),
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: false,
            session_store: store.clone(),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
    )
    .await;
    match result {
        Err(CliError::Unexpected(message)) => {
            assert!(message.contains("injected final output failure"));
            assert!(!message.contains("reviewer"));
        }
        other => panic!("output failure should remain primary, got {other:?}"),
    }

    drop(runtime);
    let transcript = resumed_transcript(&session_id, &workspace, store).await;
    assert_transcript_contains_user_input(&transcript, "ordering task");
}

#[tokio::test(flavor = "current_thread")]
async fn reviewer_settles_before_persistence_and_its_error_is_returned_after_save() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let sessions_dir = temp.path().join("sessions");
    std::fs::write(&sessions_dir, "reviewer has not settled")
        .expect("the store should start invalid");
    let store = FileSessionStore::new(&sessions_dir);
    let session_id = SessionId::new("reviewer-error-save").expect("valid session id");
    let runtime = build_runtime(
        &session_id,
        &workspace,
        Arc::new(completing_provider("completed before reviewer failure")),
    );
    let mut output = Vec::new();

    let result = run_agent_loop_with_persistence(
        &runtime,
        "reviewer failure task",
        &mut output,
        async {
            tokio::fs::remove_file(&sessions_dir)
                .await
                .expect("reviewer settlement should remove the invalid store fixture");
            tokio::fs::create_dir(&sessions_dir)
                .await
                .expect("reviewer settlement should make the store writable");
            Err(CliError::Unexpected(
                "injected reviewer presentation failure".to_owned(),
            ))
        },
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: false,
            session_store: store.clone(),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
    )
    .await;
    assert!(matches!(
        result,
        Err(CliError::Unexpected(message)) if message == "injected reviewer presentation failure"
    ));

    drop(runtime);
    let transcript = resumed_transcript(&session_id, &workspace, store).await;
    assert_transcript_contains_user_input(&transcript, "reviewer failure task");
}

#[tokio::test(flavor = "current_thread")]
async fn save_error_precedes_broken_pipe_and_reviewer_errors() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let invalid_store_root = temp.path().join("store-is-a-file");
    std::fs::write(&invalid_store_root, "not a directory")
        .expect("invalid store fixture should be written");
    let session_id = SessionId::new("save-error-propagation").expect("valid session id");
    let runtime = build_runtime(
        &session_id,
        &workspace,
        Arc::new(completing_provider("completed before save failure")),
    );

    let result = run_agent_loop_with_persistence(
        &runtime,
        "must report save failure",
        FailingWriter::new(io::ErrorKind::BrokenPipe, "closed human-output consumer"),
        std::future::ready(Err(CliError::Unexpected(
            "injected reviewer presentation failure".to_owned(),
        ))),
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: false,
            session_store: FileSessionStore::new(invalid_store_root),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
    )
    .await;
    match result {
        Err(CliError::Unexpected(message)) => {
            assert!(message.contains("session save-error-propagation could not be saved"));
            assert!(message.contains("session store IO error"));
        }
        other => panic!("save failure must not become BrokenPipe success, got {other:?}"),
    }
}

/// The shipped orchestration path, end to end: the real permission reviewer is
/// the only thing that settles alongside the runtime.
///
/// The production reviewer only cancels and joins its task on shutdown; it
/// never submits a tool result. A run that fails mid-call is therefore only
/// resumable if settlement itself resolves what the runtime left pending.
#[tokio::test(flavor = "current_thread")]
async fn production_reviewer_shutdown_leaves_a_resumable_session() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let store = FileSessionStore::new(temp.path().join("sessions"));
    let session_id = SessionId::new("production-reviewer-shutdown").expect("valid session id");
    let tool_name = "production_shutdown_failure";
    let runtime = build_runtime_with_tools(
        &session_id,
        &workspace,
        Arc::new(infrastructure_error_provider(tool_name)),
        vec![infrastructure_error_tool(tool_name)],
    );
    let reviewer = HeadlessPermissionReviewer::new();
    // Production hands this source to the permission policy, which keeps the
    // review task alive until shutdown cancels it.
    let _source = reviewer.source();
    let review_task = reviewer.start(ReviewInputChannel::Stdin);

    let result = run_agent_loop_with_persistence(
        &runtime,
        "keep this task resumable",
        Vec::new(),
        async { review_task.finish().await.map_err(unexpected) },
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: false,
            session_store: store.clone(),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
    )
    .await;
    match result {
        Err(CliError::Unexpected(message)) => assert!(
            message.contains("temporary executor outage"),
            "the runtime failure should survive a successful save: {message}"
        ),
        other => panic!("the runtime failure should be reported, got {other:?}"),
    }

    drop(runtime);
    let transcript = resumed_transcript(&session_id, &workspace, store).await;
    assert_transcript_contains_user_input(&transcript, "keep this task resumable");
    assert_transcript_records_abandoned_tool_call(&transcript);
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_run_emits_cancelled_jsonl_result_and_persists_session() {
    struct TriggerCancellationTool {
        cancel_token: CancellationToken,
    }

    impl ToolExecutor for TriggerCancellationTool {
        fn execute<'a>(
            &'a self,
            _call: merry::events::PendingToolCall,
            context: ToolExecutionContext,
        ) -> ToolExecutorFuture<'a> {
            let cancel_token = self.cancel_token.clone();
            Box::pin(async move {
                cancel_token.cancel();
                context.cancellation_token().cancelled().await;
                Err(ToolExecutionError::Cancelled)
            })
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace should be created");
    let store = FileSessionStore::new(temp.path().join("sessions"));
    let session_id = SessionId::new("cancelled-jsonl-persistence").expect("valid session id");
    let tool_name = "trigger_run_cancellation";
    let cancel_token = CancellationToken::new();
    let schema = schemars::Schema::try_from(serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    }))
    .expect("valid schema");
    let spec = ToolSpec::new(
        ToolName::new(tool_name).expect("valid tool name"),
        "Triggers run cancellation during execution",
        ToolInputSchema::new(schema).expect("valid tool input schema"),
    )
    .expect("valid spec");
    let runtime = build_runtime_with_tools(
        &session_id,
        &workspace,
        Arc::new(infrastructure_error_provider(tool_name)),
        vec![RegisteredTool::read_only(
            spec,
            Arc::new(TriggerCancellationTool {
                cancel_token: cancel_token.clone(),
            }),
        )],
    );
    let mut output = Vec::new();

    let status = super::persistence::run_agent_loop_with_persistence(
        &runtime,
        "cancel this task cleanly",
        &mut output,
        async { Ok(()) },
        HeadlessRunPersistence {
            loop_config: AgentLoopConfig::new(DEFAULT_CODING_AGENT_MAX_MODEL_TURNS)
                .expect("valid config"),
            generation: GenerationConfig::default(),
            events_jsonl: true,
            session_store: store.clone(),
            session_id: &session_id,
            metadata: metadata(&session_id, &workspace),
        },
        cancel_token,
    )
    .await
    .expect("cancelled run should settle and persist cleanly");

    assert_eq!(status, RunExitStatus::Incomplete);
    let jsonl = String::from_utf8(output).expect("valid utf8 jsonl");
    let result_line: serde_json::Value = jsonl
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid json line"))
        .find(|value| value["type"] == "agent_loop_result")
        .expect("cancelled JSONL run must emit agent_loop_result");
    assert_eq!(result_line["status"], "cancelled");
    assert_eq!(result_line["session_id"], session_id.as_str());

    drop(runtime);
    let transcript = resumed_transcript(&session_id, &workspace, store).await;
    assert_transcript_contains_user_input(&transcript, "cancel this task cleanly");
}
