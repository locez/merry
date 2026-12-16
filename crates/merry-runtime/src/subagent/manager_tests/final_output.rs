use super::*;
use crate::{
    FINAL_OUTPUT_TOOL_NAME, FileSessionStore, FinalOutputContract, SendSubagentMessageOptions,
    SendSubagentMessageOutcome, StructuredOutputConfig, StructuredOutputMode,
    SubagentMessageDelivery, SubagentPersistencePolicy, SubagentToolStatusView,
    subagent::{
        PersistedSubagentRecord, completion_notification_text, events::PersistedFinalOutputContract,
    },
};
use merry_core::ToolInputSchema;
use schemars::Schema;
use serde_json::json;
use tokio::sync::oneshot;

fn verdict_schema() -> ToolInputSchema {
    let schema = Schema::try_from(json!({
        "type": "object",
        "properties": {
            "verdict": {
                "type": "string",
                "description": "Final verdict string."
            },
            "count": {
                "type": "integer",
                "description": "Verified item count."
            }
        },
        "required": ["verdict", "count"],
        "additionalProperties": false
    }))
    .expect("valid JSON schema");
    ToolInputSchema::new(schema).expect("valid tool input schema")
}

fn verdict_contract() -> FinalOutputContract {
    FinalOutputContract::new(verdict_schema()).expect("valid final output contract")
}

fn tool_call_event(call_id: &str, tool: &str, args: serde_json::Value) -> ModelEvent {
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

fn text_event(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    }
}

struct ProviderChildFactory {
    provider: Arc<dyn ModelProvider>,
    with_noop_tool: bool,
}

impl ProviderChildFactory {
    fn new(provider: Arc<dyn ModelProvider>, with_noop_tool: bool) -> Self {
        Self {
            provider,
            with_noop_tool,
        }
    }
}

impl ChildAgentFactory for ProviderChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        let mut builder = Runtime::builder(input.session_id)
            .task_anchor(input.task_anchor)
            .model_provider(
                Arc::clone(&self.provider),
                ModelName::new("fake/final-output-child").expect("valid model"),
            );
        if self.with_noop_tool {
            builder = builder.register_tool(noop_read_only_tool(
                ToolName::new("inspect_item").expect("valid tool"),
            ));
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

async fn spawn_and_wait_single(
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

#[tokio::test(flavor = "current_thread")]
async fn final_output_contract_succeeds_with_pure_json_and_truncates_oversized_notification() {
    let expected = json!({"verdict": "approved", "count": 3});
    let provider = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(
        tool_call_event("fo-1", FINAL_OUTPUT_TOOL_NAME, expected.clone()),
    )]]));
    let manager = SubagentManager::new(
        SessionId::new("fo-pure-json-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider.clone(), true)),
    );

    let task = SubagentTaskSpec::new("Produce structured verdict.", None)
        .expect("task")
        .with_final_output_contract(Some(verdict_contract()));
    let (agent_id, status) = spawn_and_wait_single(&manager, task).await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    let result = status.result.as_ref().expect("result must be present");
    assert!(result.conclusion.is_empty());
    assert_eq!(result.structured_output.as_ref(), Some(&expected));
    assert!(
        status.raw_output_bytes > 0,
        "pure structured output must contribute to raw_output_bytes"
    );

    let tool_view = SubagentToolStatusView::from(status.clone());
    assert_eq!(tool_view.conclusion, None);
    assert_eq!(tool_view.structured_output.as_ref(), Some(&expected));

    let notification = completion_notification_text(std::slice::from_ref(&status));
    assert!(
        !notification.contains("conclusion:\n"),
        "empty conclusion must not emit a blank conclusion header: {notification}"
    );
    assert!(notification.contains("structured_output:\n{\"count\":3,\"verdict\":\"approved\"}\n"));

    // Oversized structured JSON triggers safe UTF-8 truncation and wait_subagents hint.
    let mut oversized = status.clone();
    oversized.result = Some(crate::SubagentResultView {
        conclusion: String::new(),
        structured_output: Some(json!({"verdict": "中".repeat(4000), "count": 9})),
    });
    let truncated_note = completion_notification_text(&[oversized]);
    assert!(truncated_note.contains("structured_output:\n"));
    assert!(truncated_note.contains(&format!(
        "...[truncated; call wait_subagents(agent_ids=[\"{}\"]) to read full output]",
        agent_id.as_str()
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn final_output_contract_retries_invalid_arguments_and_succeeds() {
    let valid = json!({"verdict": "fixed", "count": 2});
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        // Missing required `count` field.
        vec![Ok(tool_call_event(
            "fo-bad-missing",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"verdict": "missing-count"}),
        ))],
        // Wrong type for `count` (string instead of integer).
        vec![Ok(tool_call_event(
            "fo-bad-type",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"verdict": "wrong-type", "count": "two"}),
        ))],
        vec![Ok(tool_call_event(
            "fo-good",
            FINAL_OUTPUT_TOOL_NAME,
            valid.clone(),
        ))],
    ]));
    let manager = SubagentManager::new(
        SessionId::new("fo-retry-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider.clone(), true)),
    );

    let task = SubagentTaskSpec::new("Validate and return verdict.", None)
        .expect("task")
        .with_final_output_contract(Some(verdict_contract()));
    let (_, status) = spawn_and_wait_single(&manager, task).await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    assert_eq!(provider.recorded_requests().len(), 3);
    assert_eq!(status.result.and_then(|r| r.structured_output), Some(valid));
}

#[tokio::test(flavor = "current_thread")]
async fn final_output_contract_blocks_with_missing_diagnostic_when_plain_text_exhausts_retries() {
    // Child config allows 2 retries after initial plain-text attempt (3 turns total).
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(text_event("plain text attempt 1"))],
        vec![Ok(text_event("plain text attempt 2"))],
        vec![Ok(text_event("plain text attempt 3"))],
    ]));
    let manager = SubagentManager::new(
        SessionId::new("fo-missing-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider.clone(), true)),
    );

    let task = SubagentTaskSpec::new("Must call final output.", None)
        .expect("task")
        .with_final_output_contract(Some(verdict_contract()));
    let (_, status) = spawn_and_wait_single(&manager, task).await;

    assert_eq!(status.status, SubagentStatusLabel::Blocked);
    assert_eq!(provider.recorded_requests().len(), 3);
    assert_eq!(status.result, None);
    let diag = status.diagnostics.expect("blocked diagnostic present");
    assert_eq!(diag.code(), "subagent_final_output_missing");
    assert!(diag.message().contains("send_subagent_message"));
}

#[tokio::test(flavor = "current_thread")]
async fn final_output_contract_rejects_invalid_native_mode_with_tools_fail_closed() {
    let provider = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(text_event(
        "should not execute",
    ))]]));
    let manager = SubagentManager::new(
        SessionId::new("fo-native-invalid-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider.clone(), true)),
    );
    let native_contract = FinalOutputContract::with_config(
        verdict_schema(),
        StructuredOutputConfig::new().with_mode(StructuredOutputMode::NativeSchema),
    )
    .expect("native contract builds");

    let task = SubagentTaskSpec::new("Invalid native mode with tools.", None)
        .expect("task")
        .with_final_output_contract(Some(native_contract));
    let (_, status) = spawn_and_wait_single(&manager, task).await;

    assert_eq!(status.status, SubagentStatusLabel::Failed);
    assert_eq!(
        status.diagnostics.as_ref().map(|d| d.code()),
        Some("subagent_stream_start_error")
    );
    assert!(provider.recorded_requests().is_empty());
}

struct GatedFinalOutputProvider {
    name: merry_core::ProviderName,
    capabilities: ModelCapabilities,
    turn: AtomicUsize,
    entered_turn1: StdMutex<Option<oneshot::Sender<()>>>,
    release_turn1: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
    recorded: StdMutex<Vec<ModelRequest>>,
}

impl ModelProvider for GatedFinalOutputProvider {
    fn name(&self) -> &merry_core::ProviderName {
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
        self.recorded.lock().expect("lock").push(request);
        let turn_idx = self.turn.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if turn_idx == 0 {
                if let Some(tx) = self.entered_turn1.lock().expect("lock").take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_turn1.lock().await.take() {
                    let _ = rx.await;
                }
                let ev = tool_call_event(
                    "fo-premature",
                    FINAL_OUTPUT_TOOL_NAME,
                    json!({"verdict": "draft", "count": 1}),
                );
                return Ok(
                    Box::pin(futures_util::stream::once(async move { Ok(ev) })) as ModelEventStream
                );
            }
            let ev = tool_call_event(
                "fo-revised",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"verdict": "revised", "count": 2}),
            );
            Ok(Box::pin(futures_util::stream::once(async move { Ok(ev) })) as ModelEventStream)
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn steer_intercepts_premature_final_output_and_recomputes() {
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let provider = Arc::new(GatedFinalOutputProvider {
        name: merry_core::ProviderName::new("gated-fo").expect("name"),
        capabilities: ModelCapabilities::new(true, true, false, true, None, None).expect("caps"),
        turn: AtomicUsize::new(0),
        entered_turn1: StdMutex::new(Some(entered_tx)),
        release_turn1: tokio::sync::Mutex::new(Some(release_rx)),
        recorded: StdMutex::new(Vec::new()),
    });
    let manager = SubagentManager::new(
        SessionId::new("fo-steer-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider.clone(), true)),
    );

    let spawned = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Draft a structured verdict.", None)
                    .expect("task")
                    .with_final_output_contract(Some(verdict_contract())),
            ],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = spawned.spawned[0].agent_id.clone();

    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("turn 1 entered")
        .expect("channel open");
    // Ensure ActiveChildRun is mounted before delivering steer directly to Actor.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let is_active = {
                let state = manager.inner.state.lock().await;
                matches!(
                    state.agents.get(&agent_id).map(|a| &a.run_state),
                    Some(crate::subagent::manager::ChildRunState::Active(_))
                )
            };
            if is_active {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child run mounted");

    let steered = manager
        .send_message_with_options(
            &agent_id,
            "Change verdict to revised with count 2.".to_owned(),
            SendSubagentMessageOptions {
                delivery: SubagentMessageDelivery::Steer,
                extra_model_turns: None,
            },
        )
        .await
        .expect("steer delivered");
    assert_eq!(steered.outcome, SendSubagentMessageOutcome::Accepted);

    release_tx.send(()).expect("release turn 1");

    let waited = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait finishes");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        waited.agents[0]
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&json!({"verdict": "revised", "count": 2}))
    );
    assert_eq!(provider.recorded.lock().expect("lock").len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn final_output_contract_persists_fail_closes_on_corruption_and_stays_stable_across_wakes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let parent_id = SessionId::new("fo-wake-parent").expect("session");
    let v1 = json!({"verdict": "turn1", "count": 1});
    let v2 = json!({"verdict": "hot-wake", "count": 2});
    let v3 = json!({"verdict": "cold-wake", "count": 3});

    let provider_live = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_event(
            "fo-t1",
            FINAL_OUTPUT_TOOL_NAME,
            v1.clone(),
        ))],
        vec![Ok(tool_call_event(
            "fo-t2",
            FINAL_OUTPUT_TOOL_NAME,
            v2.clone(),
        ))],
    ]));
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider_live.clone(), true)),
    );
    let _parent = Runtime::builder(parent_id.clone())
        .session_store(store.clone())
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");

    let contract = verdict_contract();
    let (agent_id, status1) = spawn_and_wait_single(
        &manager,
        SubagentTaskSpec::new("Initial structured pass.", None)
            .expect("task")
            .with_persistence(SubagentPersistencePolicy::InheritParent)
            .with_final_output_contract(Some(contract.clone())),
    )
    .await;
    assert_eq!(status1.status, SubagentStatusLabel::Completed);
    assert_eq!(
        status1
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v1)
    );

    // Hot wake must preserve identical FinalOutputContract and tool spec.
    let hot = manager
        .send_message_with_options(
            &agent_id,
            "Recompute structured verdict.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake");
    assert_eq!(hot.outcome, SendSubagentMessageOutcome::Woken);
    let waited_hot = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("hot wait");
    assert_eq!(
        waited_hot.agents[0]
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v2)
    );

    // Persisted record round-trip preserves both `structured_output` and `final_output_contract`.
    let persisted = {
        let state = manager.inner.state.lock().await;
        PersistedSubagentRecord::from_managed(state.agents.get(&agent_id).expect("agent"))
    };
    assert_eq!(persisted.conclusion, None);
    assert_eq!(persisted.structured_output.as_ref(), Some(&v2));
    assert!(persisted.final_output_contract.is_some());
    let wire = serde_json::to_string(&persisted).expect("serialize");
    let decoded: PersistedSubagentRecord = serde_json::from_str(&wire).expect("deserialize");
    assert_eq!(decoded, persisted);

    // Corrupted PersistedFinalOutputContract must fail-closed atomically on hydrate_persisted
    // (preceding valid record in the same batch must not be partially committed).
    let mut corrupted = decoded.clone();
    corrupted.agent_id = SubagentId::new("agent-corrupt").expect("valid id");
    corrupted.final_output_contract = Some(PersistedFinalOutputContract {
        schema: json!({"type": "string"}),
        config: StructuredOutputConfig::default(),
    });
    let bad_mgr = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(FakeChildFactory::new()),
    );
    assert!(
        bad_mgr
            .hydrate_persisted(vec![decoded.clone(), corrupted])
            .is_err(),
        "corrupted persisted final_output_contract must fail closed atomically"
    );
    assert!(bad_mgr.snapshot().await.is_empty());

    // Cold wake on a freshly hydrated manager preserves FinalOutputContract and tool list.
    let provider_cold = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(
        tool_call_event("fo-t3", FINAL_OUTPUT_TOOL_NAME, v3.clone()),
    )]]));
    let resumed_mgr = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider_cold.clone(), true)),
    );
    let _resumed_parent = Runtime::builder(parent_id)
        .session_store(store)
        .subagent_manager(resumed_mgr.clone())
        .build()
        .expect("resumed parent builds");
    resumed_mgr
        .hydrate_persisted(vec![decoded])
        .expect("valid persisted record hydrates");
    let hydrated_snap = resumed_mgr.snapshot().await;
    assert_eq!(
        hydrated_snap[0]
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v2)
    );

    let cold = resumed_mgr
        .send_message_with_options(
            &agent_id,
            "Cold wake structured pass.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("cold wake");
    assert_eq!(cold.outcome, SendSubagentMessageOutcome::Woken);
    let waited_cold = resumed_mgr
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("cold wait");
    assert_eq!(waited_cold.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        waited_cold.agents[0]
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v3)
    );

    // Verify entire tool tables (names, schemas, order) stay byte-identical across
    // initial, hot-wake, and cold-wake runs to preserve prompt/KV cache prefixes.
    let live_reqs = provider_live.recorded_requests();
    let cold_reqs = provider_cold.recorded_requests();
    assert_eq!(live_reqs.len(), 2);
    assert_eq!(cold_reqs.len(), 1);
    assert_eq!(live_reqs[1].tools(), live_reqs[0].tools());
    assert_eq!(cold_reqs[0].tools(), live_reqs[0].tools());
    assert!(
        live_reqs[0]
            .tools()
            .iter()
            .any(|tool| tool == contract.tool_spec()),
        "merry_final_output tool spec must stay present in full tool list"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn unbounded_default_subagent_runs_multi_turn_loop_without_turn_cap() {
    let total_turns = crate::DEFAULT_AGENT_LOOP_MAX_MODEL_TURNS + 2;
    let mut turns: Vec<Vec<Result<ModelEvent, ModelError>>> = (1..total_turns)
        .map(|i| {
            vec![Ok(tool_call_event(
                &format!("step-{i}"),
                "inspect_item",
                json!({}),
            ))]
        })
        .collect();
    turns.push(vec![Ok(text_event("completed beyond 128 turns"))]);
    let provider = Arc::new(FakeModelProvider::new_turns(turns));
    let manager = SubagentManager::new(
        SessionId::new("unbounded-turns-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider.clone(), true)),
    );

    let (_, status) = spawn_and_wait_single(
        &manager,
        SubagentTaskSpec::new("Run >128-turn investigation.", None).expect("task"),
    )
    .await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    assert_eq!(status.turns_used as usize, total_turns);
    assert_eq!(provider.recorded_requests().len(), total_turns);
    assert_eq!(
        status.result.as_ref().map(|r| r.conclusion.as_str()),
        Some("completed beyond 128 turns")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn subagent_final_output_missing_recovers_after_wake_message() {
    let recovered = json!({"verdict": "recovered", "count": 4});
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        // Epoch 1: exhausts initial + 2 retries with plain text -> Blocked.
        vec![Ok(text_event("plain 1"))],
        vec![Ok(text_event("plain 2"))],
        vec![Ok(text_event("plain 3"))],
        // Epoch 2 (hot wake): submits required merry_final_output -> Completed.
        vec![Ok(tool_call_event(
            "fo-recovered",
            FINAL_OUTPUT_TOOL_NAME,
            recovered.clone(),
        ))],
    ]));
    let manager = SubagentManager::new(
        SessionId::new("fo-missing-recover-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider, true)),
    );

    let (agent_id, blocked) = spawn_and_wait_single(
        &manager,
        SubagentTaskSpec::new("Submit verdict via tool.", Some(5))
            .expect("task")
            .with_final_output_contract(Some(verdict_contract())),
    )
    .await;
    assert_eq!(blocked.status, SubagentStatusLabel::Blocked);
    assert_eq!(
        blocked.diagnostics.as_ref().map(|d| d.code()),
        Some("subagent_final_output_missing")
    );

    let woken = manager
        .send_message_with_options(
            &agent_id,
            "Please call merry_final_output now.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("wake succeeds");
    assert_eq!(woken.outcome, SendSubagentMessageOutcome::Woken);

    let waited = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait completes");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        waited.agents[0]
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&recovered)
    );
    // Waking after `subagent_final_output_missing` must preserve explicit `Some(5)` turn cap.
    let state = manager.inner.state.lock().await;
    let task = &state.agents.get(&agent_id).expect("agent exists").task;
    assert_eq!(task.max_model_turns(), Some(5));
    assert!(task.max_model_turns_is_explicit());
}

#[tokio::test(flavor = "current_thread")]
async fn woken_child_failure_or_cancel_does_not_leak_previous_epoch_structured_output() {
    let v1 = json!({"verdict": "epoch-1", "count": 1});
    let (entered_tx, entered_rx) = oneshot::channel();
    let (_release_tx, release_rx) = oneshot::channel::<()>();

    struct TwoEpochProvider {
        name: merry_core::ProviderName,
        capabilities: ModelCapabilities,
        turn: AtomicUsize,
        v1: serde_json::Value,
        entered_turn2: StdMutex<Option<oneshot::Sender<()>>>,
        hold_turn2: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
    }
    impl ModelProvider for TwoEpochProvider {
        fn name(&self) -> &merry_core::ProviderName {
            &self.name
        }
        fn capabilities(&self) -> &ModelCapabilities {
            &self.capabilities
        }
        fn stream_model<'a>(
            &'a self,
            _request: ModelRequest,
            _context: ModelStreamContext,
        ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
            let idx = self.turn.fetch_add(1, Ordering::SeqCst);
            let v1 = self.v1.clone();
            Box::pin(async move {
                if idx == 0 {
                    let ev = tool_call_event("fo-e1", FINAL_OUTPUT_TOOL_NAME, v1);
                    return Ok(Box::pin(futures_util::stream::once(async move { Ok(ev) }))
                        as ModelEventStream);
                }
                if let Some(tx) = self.entered_turn2.lock().expect("lock").take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.hold_turn2.lock().await.take() {
                    let _ = rx.await;
                }
                Ok(Box::pin(futures_util::stream::pending()) as ModelEventStream)
            })
        }
    }

    let provider = Arc::new(TwoEpochProvider {
        name: merry_core::ProviderName::new("two-epoch-fo").expect("name"),
        capabilities: ModelCapabilities::new(true, true, false, true, None, None).expect("caps"),
        turn: AtomicUsize::new(0),
        v1: v1.clone(),
        entered_turn2: StdMutex::new(Some(entered_tx)),
        hold_turn2: tokio::sync::Mutex::new(Some(release_rx)),
    });
    let manager = SubagentManager::new(
        SessionId::new("fo-no-stale-leak-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider, true)),
    );

    let (agent_id, status1) = spawn_and_wait_single(
        &manager,
        SubagentTaskSpec::new("Epoch 1 verdict.", None)
            .expect("task")
            .with_final_output_contract(Some(verdict_contract())),
    )
    .await;
    assert_eq!(status1.status, SubagentStatusLabel::Completed);
    assert_eq!(
        status1
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v1)
    );

    // Wake into epoch 2 -> Running snapshot must already have result cleared.
    let wake = manager
        .send_message_with_options(
            &agent_id,
            "Start epoch 2.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("wake succeeds");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);

    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("epoch 2 running")
        .expect("channel open");
    let running_snap = manager.snapshot().await;
    assert_eq!(running_snap[0].status, SubagentStatusLabel::Running);
    assert_eq!(running_snap[0].result, None);
    assert_eq!(
        SubagentToolStatusView::from(running_snap[0].clone()).structured_output,
        None
    );

    // Cancel epoch 2 -> terminal Cancelled status, tool view, and notification must not leak v1.
    let cancelled = manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel succeeds");
    let cancelled_status = &cancelled.agents[0];
    assert_eq!(cancelled_status.status, SubagentStatusLabel::Cancelled);
    assert_eq!(cancelled_status.result, None);
    let tool_view = SubagentToolStatusView::from(cancelled_status.clone());
    assert_eq!(tool_view.conclusion, None);
    assert_eq!(tool_view.structured_output, None);
    let note = completion_notification_text(std::slice::from_ref(cancelled_status));
    assert!(!note.contains("structured_output:"));
    assert!(!note.contains("epoch-1"));
}

#[tokio::test(flavor = "current_thread")]
async fn native_schema_final_output_succeeds_for_toolless_child_without_duplicating_conclusion() {
    let expected = json!({"verdict": "native-ok", "count": 7});
    let provider = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(text_event(
        r#"{"verdict":"native-ok","count":7}"#,
    ))]]));
    let manager = SubagentManager::new(
        SessionId::new("fo-native-ok-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(ProviderChildFactory::new(provider, false)),
    );
    let native_contract = FinalOutputContract::with_config(
        verdict_schema(),
        StructuredOutputConfig::new().with_mode(StructuredOutputMode::NativeSchema),
    )
    .expect("native contract builds");

    let (_, status) = spawn_and_wait_single(
        &manager,
        SubagentTaskSpec::new("Return native structured JSON.", None)
            .expect("task")
            .with_final_output_contract(Some(native_contract)),
    )
    .await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    let result = status.result.as_ref().expect("result present");
    assert!(
        result.conclusion.is_empty(),
        "native structured output must not duplicate raw JSON into conclusion"
    );
    assert_eq!(result.structured_output.as_ref(), Some(&expected));
    assert!(status.raw_output_bytes > 0);

    let tool_view = SubagentToolStatusView::from(status.clone());
    assert_eq!(tool_view.conclusion, None);
    assert_eq!(tool_view.structured_output.as_ref(), Some(&expected));

    let note = completion_notification_text(std::slice::from_ref(&status));
    assert!(!note.contains("conclusion:\n"));
    assert!(note.contains("structured_output:\n{\"count\":7,\"verdict\":\"native-ok\"}\n"));
}

#[tokio::test(flavor = "current_thread")]
async fn non_completed_persisted_records_drop_stale_result_on_hydrate() {
    let make_record = |id: &str, status: &str| -> PersistedSubagentRecord {
        serde_json::from_value(json!({
            "agent_id": id,
            "task_id": format!("task-{id}"),
            "task": "Stale result probe",
            "status": status,
            "summary": "interrupted or failed",
            "conclusion": "stale text",
            "structured_output": { "verdict": "stale", "count": 1 }
        }))
        .expect("record deserializes")
    };
    let manager = SubagentManager::new(
        SessionId::new("non-completed-hydrate-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(FakeChildFactory::new()),
    );
    manager
        .hydrate_persisted(vec![
            make_record("agent-1", "running"),
            make_record("agent-2", "failed"),
        ])
        .expect("hydrate succeeds");

    let snapshot = manager.snapshot().await;
    assert_eq!(snapshot.len(), 2);
    for view in snapshot {
        assert_ne!(view.status, SubagentStatusLabel::Completed);
        assert_eq!(
            view.result, None,
            "non-Completed hydrated record must never retain stale conclusion/structured_output"
        );
    }
}
