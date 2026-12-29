use crate::{
    PermissionReviewMode, RuntimeError, RuntimeModelRole, RuntimeTrustLevel,
    model_config::RuntimeModelConfigs,
    process::AcceptedLocalWorkspaceProcessAdmission,
    runtime::{
        CompactionConfig, Runtime, RuntimeInner,
        state::{
            MemoryState, ModelContextState, PermissionGovernanceState, ProcessExecutionLanes,
            SessionPersistenceState, SubagentState, ToolDispatchState,
        },
        tests::support::model_provider::RecordingModelProvider,
    },
    session::SessionState,
    tool::ToolRegistry,
};
use futures_util::StreamExt;
use merry_core::{
    ErrorInfo, PendingToolCall, RuntimeJournalEvent, RuntimeJournalPayload, SessionId,
    ToolCallArguments, ToolCallId, ToolName,
};
use merry_llm::{
    FinishReason, ModelEvent, ModelName, ModelOutput, ModelResponse, ModelRetryPolicy,
    ModelToolCall, ModelToolCallId, ToolArguments,
};
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    num::NonZeroUsize,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize},
    },
};
use tokio::sync::{Mutex, RwLock};

pub(in crate::runtime::tests) fn trace_output_buffer() -> &'static Arc<StdMutex<Vec<u8>>> {
    #[derive(Clone)]
    struct Buffer(Arc<StdMutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("buffer mutex should not be poisoned")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    static TRACE_OUTPUT: OnceLock<Arc<StdMutex<Vec<u8>>>> = OnceLock::new();
    TRACE_OUTPUT.get_or_init(|| {
        use tracing_subscriber::{fmt, prelude::*};

        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let writer_bytes = Arc::clone(&bytes);
        let subscriber = tracing_subscriber::registry().with(
            fmt::layer()
                .json()
                .with_writer(move || Buffer(Arc::clone(&writer_bytes))),
        );
        tracing::subscriber::set_global_default(subscriber)
            .expect("test tracing subscriber should install once");
        bytes
    })
}

pub(in crate::runtime::tests) async fn capture_traces_for<F, R>(
    trace_marker: &str,
    future: F,
) -> (R, String)
where
    F: Future<Output = R>,
{
    let bytes = Arc::clone(trace_output_buffer());
    let start = bytes
        .lock()
        .expect("buffer mutex should not be poisoned")
        .len();
    let result = future.await;
    let text = {
        let guard = bytes.lock().expect("buffer mutex should not be poisoned");
        String::from_utf8(guard[start..].to_vec()).expect("trace output should be UTF-8")
    };
    let text = text
        .lines()
        .filter(|line| line.contains(trace_marker))
        .collect::<Vec<_>>()
        .join("\n");
    (result, text)
}

pub(in crate::runtime::tests) fn model_configs_with_primary(
    provider: RecordingModelProvider,
) -> RuntimeModelConfigs {
    let mut configs = RuntimeModelConfigs::default();
    configs.insert(
        RuntimeModelRole::Primary,
        Arc::new(provider),
        model_name(),
        ModelRetryPolicy::default(),
    );
    configs
}

pub(in crate::runtime::tests) fn runtime_session(
    session_id: SessionId,
) -> Arc<Mutex<SessionState>> {
    Arc::new(Mutex::new(SessionState::new(session_id)))
}

pub(in crate::runtime::tests) fn runtime_inner_with(
    session_id: SessionId,
    event_buffer_size: NonZeroUsize,
    model_configs: RuntimeModelConfigs,
) -> RuntimeInner {
    let session = runtime_session(session_id.clone());
    let trajectory = crate::trajectory::RuntimeObservability::new(session_id.clone(), Vec::new());
    let write_lock = Arc::new(Mutex::new(()));
    let subagent_event_sink = crate::subagent::SubagentEventSink::new(
        Arc::clone(&session),
        None,
        Arc::clone(&write_lock),
        Arc::clone(&trajectory),
        64,
    );
    RuntimeInner {
        session_id: session_id.clone(),
        root_session_id: session_id.clone(),
        delegation_depth: std::sync::atomic::AtomicU8::new(0),
        session,
        active_step: Arc::new(AtomicBool::new(false)),
        active_step_released: Arc::new(tokio::sync::Notify::new()),
        closed: AtomicBool::new(false),
        event_buffer_size,
        capabilities: crate::RuntimeCapabilities::default(),
        workspace_root: None,
        workspace_writable: AtomicBool::new(false),
        session_handoff_supported: false,
        trajectory,
        persistence: SessionPersistenceState {
            store: None,
            write_lock,
            reservation: StdMutex::new(None),
            history_retention: crate::HistoryRetention::default(),
            history_retention_explicit: false,
            compaction_stage_pause: None,
        },
        media: {
            let blobs = crate::media::default_media_blob_store(None);
            crate::runtime::state::MediaState {
                file_cache: Arc::new(crate::DefaultProviderFileCache::new(
                    session_id.clone(),
                    Arc::clone(&blobs),
                )),
                blob_store: blobs,
                processor: Arc::new(crate::DefaultMediaProcessor),
            }
        },
        models: ModelContextState {
            prompt_cache_key: session_id,
            configs: model_configs,
            role_overrides: std::sync::RwLock::new(BTreeMap::new()),
            live_generation_config: std::sync::RwLock::new(merry_llm::GenerationConfig::default()),
            settings_epoch: AtomicU64::new(0),
            automatic_compaction: RwLock::new(CompactionConfig::default()),
            context_window_tokens: RwLock::new(None),
            prompt_profile: crate::PromptProfile::default(),
            progress_commentary: false,
        },
        memory: MemoryState {
            durable: None,
            maintenance_enabled: false,
            frozen_context: None,
            close_token: tokio_util::sync::CancellationToken::new(),
            maintenance_tasks: std::sync::Mutex::new(Vec::new()),
        },
        tools: ToolDispatchState {
            registry: ToolRegistry::default(),
            admission: None,
            max_parallel_calls: AtomicUsize::new(4),
            batch_active: AtomicBool::new(false),
            allow_low_risk_workspace_patches: false,
            allow_permissioned_network_tools: false,
            hook_handler: None,
            bridge_hook_subscriptions: crate::HookSubscriptions::none(),
        },
        process_lanes: RwLock::new(ProcessExecutionLanes::default()),
        background_control: None,
        background_cursors: crate::process_background_tool::ModelBackgroundCursorTable::default(),
        permissions: PermissionGovernanceState {
            trust_level: RuntimeTrustLevel::Agent,
            governance: crate::LivePermissionGovernance::new(
                PermissionReviewMode::DefaultForTrust,
                None,
                crate::PermissionReviewRules::default(),
                crate::SessionReviewGuidance::new(),
                crate::WorkspaceReviewNotes::new(),
            ),
            review_workspace_root: None,
            actor: crate::PermissionActor::MainAgent,
            recorded_decisions: RwLock::new(VecDeque::new()),
            session_permissions: crate::ProcessSessionPermissions::new(),
        },
        subagents: SubagentState {
            manager: None,
            activity_hub: Arc::new(crate::SubagentActivityHub::new()),
            event_sink: subagent_event_sink,
        },
        tree_settle_tx: Arc::new(tokio::sync::watch::channel(0).0),
        slot_controller: std::sync::Mutex::new(None),
        pending_handoff: std::sync::Mutex::new(
            crate::runtime::state::PendingHandoffLatch::default(),
        ),
        wait_tracker: Arc::new(crate::runtime::ExternalWaitTracker::new()),
    }
}

pub(in crate::runtime::tests) fn runtime_inner() -> RuntimeInner {
    runtime_inner_with(
        SessionId::new("runtime-send-test").expect("valid session id"),
        NonZeroUsize::new(1).expect("non-zero buffer"),
        RuntimeModelConfigs::default(),
    )
}

pub(in crate::runtime::tests) fn session_id(value: &str) -> SessionId {
    SessionId::new(value).expect("valid session id")
}

pub(in crate::runtime::tests) fn model_name() -> ModelName {
    ModelName::new("fake/model").expect("valid model name")
}

pub(in crate::runtime::tests) fn named_model(value: &str) -> ModelName {
    ModelName::new(value).expect("valid model name")
}

pub(in crate::runtime::tests) fn accepted_local_workspace_process_admission()
-> AcceptedLocalWorkspaceProcessAdmission {
    AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace()
}

pub(in crate::runtime::tests) fn completed_event() -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::text("model result")],
            FinishReason::Stop,
            None,
        ),
    }
}

pub(in crate::runtime::tests) fn completed_event_with(
    outputs: Vec<ModelOutput>,
    finish_reason: FinishReason,
) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(outputs, finish_reason, None),
    }
}

pub(in crate::runtime::tests) fn permission_review_completed_event(
    decision: &str,
    rationale: &str,
) -> ModelEvent {
    let output = format!(
        r#"{{"schema_version":"permission_review.v1","decision":"{decision}","risk":"low","user_authorization":"high","rationale":"{rationale}"}}"#
    );
    completed_event_with(vec![ModelOutput::text(&output)], FinishReason::Stop)
}

pub(in crate::runtime::tests) fn event_kind_names(
    events: &[RuntimeJournalEvent],
) -> Vec<&'static str> {
    events
        .iter()
        .filter(|event| {
            !matches!(
                event.payload,
                RuntimeJournalPayload::ModelOutputRateUpdated { .. }
            )
        })
        .map(|event| match event.payload {
            RuntimeJournalPayload::SessionStarted => "SessionStarted",
            RuntimeJournalPayload::StepStarted => "StepStarted",
            RuntimeJournalPayload::ModelRetryAttemptStarted { .. } => "ModelRetryAttemptStarted",
            RuntimeJournalPayload::ModelRetryScheduled { .. } => "ModelRetryScheduled",
            RuntimeJournalPayload::ModelRetryExhausted { .. } => "ModelRetryExhausted",
            RuntimeJournalPayload::CompactionStarted => "CompactionStarted",
            RuntimeJournalPayload::CompactionCompleted { .. } => "CompactionCompleted",
            RuntimeJournalPayload::SessionUsageUpdated { .. } => "SessionUsageUpdated",
            RuntimeJournalPayload::StepCompleted => "StepCompleted",
            RuntimeJournalPayload::Cancelled { .. } => "Cancelled",
            RuntimeJournalPayload::Failed { .. } => "Failed",
            RuntimeJournalPayload::AssistantOutputDelta { .. } => "AssistantOutputDelta",
            RuntimeJournalPayload::ReasoningOutputDelta { .. } => "ReasoningOutputDelta",
            RuntimeJournalPayload::AssistantOutputRecorded { .. } => "AssistantOutputRecorded",
            RuntimeJournalPayload::ToolCallPending { .. } => "ToolCallPending",
            RuntimeJournalPayload::BridgeToolCallRequested { .. } => "BridgeToolCallRequested",
            RuntimeJournalPayload::ToolCallResolved { .. } => "ToolCallResolved",
            RuntimeJournalPayload::SkillUsed { .. } => "SkillUsed",
            _ => "Unknown",
        })
        .collect()
}

pub(in crate::runtime::tests) fn failed_code(events: &[RuntimeJournalEvent]) -> Option<&str> {
    events.iter().find_map(|event| match &event.payload {
        RuntimeJournalPayload::Failed { diagnostic } => Some(diagnostic.code()),
        _ => None,
    })
}

pub(in crate::runtime::tests) async fn collect_step(
    runtime: &Runtime,
    text: &str,
    context: crate::StepContext,
) -> Vec<RuntimeJournalEvent> {
    runtime
        .step(
            crate::StepInput::user_text(text).expect("valid step input"),
            context,
        )
        .expect("step should start")
        .collect()
        .await
}

pub(in crate::runtime::tests) trait RuntimeSessionStateTestExt {
    fn record_test_user_message_body(&mut self, text: &str) -> Result<(), RuntimeError>;
    fn record_test_tool_call_pending(
        &mut self,
        call: PendingToolCall,
    ) -> Result<RuntimeJournalEvent, ErrorInfo>;
}

impl RuntimeSessionStateTestExt for SessionState {
    fn record_test_user_message_body(&mut self, text: &str) -> Result<(), RuntimeError> {
        let turn_id = self.begin_model_turn()?;
        self.record_user_message_body(turn_id, text)?;
        self.close_model_response(turn_id, false)
    }

    fn record_test_tool_call_pending(
        &mut self,
        call: PendingToolCall,
    ) -> Result<RuntimeJournalEvent, ErrorInfo> {
        let turn_id = self
            .begin_model_turn()
            .map_err(runtime_test_turn_diagnostic)?;
        let event = self.record_tool_call_pending(turn_id, call)?;
        self.close_model_response(turn_id, true)
            .map_err(runtime_test_turn_diagnostic)?;
        Ok(event)
    }
}

pub(in crate::runtime::tests) fn runtime_test_turn_diagnostic(error: RuntimeError) -> ErrorInfo {
    ErrorInfo::new("test_model_turn", &error.to_string())
        .expect("test model turn diagnostic should be valid")
}

pub(in crate::runtime::tests) fn pending_tool_call(id: &str) -> PendingToolCall {
    PendingToolCall::new(
        ToolCallId::new(id).expect("valid tool call id"),
        ToolName::new("lookup").expect("valid tool name"),
        ToolCallArguments::new(Default::default()),
    )
}

pub(in crate::runtime::tests) fn model_tool_call(id: &str) -> ModelToolCall {
    ModelToolCall::new(
        ModelToolCallId::new(id).expect("valid model tool call id"),
        ToolName::new("lookup").expect("valid tool name"),
        ToolArguments::new(Default::default()),
    )
}
