use super::{
    EVENT_TIMEOUT, HandoffHarness, RecordingProvider, runtime_builder, text_response,
    tool_call_output, tool_response, wait_for_event_until, wait_for_plan_approved,
    wait_for_plan_review_pause, wait_for_waiting, write_workspace_plan,
};
use merry_core::{
    AgentRunState, ApprovalScope, PlanDocumentStatus, PlanModeState, PlanReviewDecision,
    RuntimeEvent, SessionId, ToolInputSchema, ToolName, ToolSpec,
};
use merry_llm::ModelName;
use merry_runtime::{
    AfterToolCallContext, AfterToolDecision, Agent, ChannelPermissionAdmissionSource,
    ChildAgentFactory, ChildAgentInput, FileSessionStore, HookFuture, HookSubscriptions,
    PermissionReviewMode, RegisteredTool, Runtime, RuntimeError, RuntimeHookHandler,
    RuntimeModelRole, SubagentConfig, SubagentManager, SubagentTaskSpec, ToolActionKind,
    ToolExecutionContext, ToolExecutionOutcome, ToolExecutor, ToolExecutorFuture, ToolHookFilter,
    child_agent_config,
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tempfile::tempdir;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

struct ImmediateChildFactory;

impl ChildAgentFactory for ImmediateChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        let provider = Arc::new(RecordingProvider::new(
            "bg-child-provider",
            vec![text_response("bg child done")],
        ));
        let rt = Runtime::builder(input.session_id)
            .model_provider(provider, ModelName::new("test/child").expect("child model"))
            .build()?;
        Ok(Agent::new(rt, child_agent_config()))
    }
}

fn immediate_subagent_manager(parent_id: SessionId) -> SubagentManager {
    SubagentManager::new(
        parent_id,
        SubagentConfig::default(),
        Arc::new(ImmediateChildFactory),
    )
}

struct CountingSideEffectTool(Arc<AtomicUsize>);

impl ToolExecutor for CountingSideEffectTool {
    fn execute(
        &self,
        _call: merry_core::PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'_> {
        let count = Arc::clone(&self.0);
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(ToolExecutionOutcome::succeeded_text("ran"))
        })
    }
}

fn side_effect_registered_tool(counter: Arc<AtomicUsize>) -> RegisteredTool {
    let spec = ToolSpec::new(
        ToolName::new("side_effect_tool").expect("name"),
        "Trailing batch execution probe",
        serde_json::from_value::<ToolInputSchema>(json!({ "type": "object", "properties": {} }))
            .expect("schema"),
    )
    .expect("spec");
    RegisteredTool::new(
        spec,
        Arc::new(CountingSideEffectTool(counter)),
        ToolActionKind::ReadOnly,
    )
}

#[tokio::test(flavor = "current_thread")]
async fn approve_and_handoff_aborts_trailing_batch_tools_and_parks_queued_inputs() {
    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-150000-batch-park.md";
    write_workspace_plan(workspace.path(), plan_rel, "# Batch Park Plan\n\nSteps.\n");

    let side_effect_calls = Arc::new(AtomicUsize::new(0));
    let (perm_source, perm_rx) = ChannelPermissionAdmissionSource::channel(2);
    let provider = Arc::new(RecordingProvider::new(
        "batch-park-provider",
        vec![
            tool_response(vec![tool_call_output(
                "c-review",
                "exit_plan_mode",
                json!({ "file_path": plan_rel }),
            )]),
            tool_response(vec![
                tool_call_output(
                    "c-handoff",
                    "exit_plan_mode",
                    json!({ "action": "approve_and_handoff" }),
                ),
                tool_call_output("c-trailing", "side_effect_tool", json!({})),
            ]),
            text_response("UNEXPECTED_QUEUED_TURN_RACE"),
        ],
    ));
    let runtime = runtime_builder("session-batch-park", provider.clone(), workspace.path())
        .permission_review_mode(PermissionReviewMode::HostDecisionOnly)
        .permission_admission_source(Arc::new(perm_source))
        .register_tool(side_effect_registered_tool(Arc::clone(&side_effect_calls)))
        .build()
        .expect("runtime builds");
    runtime.set_plan_mode(true, false).await.expect("arm plan");
    let mut h = HandoffHarness::start(runtime, provider.clone(), Some(perm_rx));

    h.input.submit("Draft plan.").await.expect("submit");
    let _ = wait_for_plan_review_pause(&mut h.events).await;

    h.input.submit("ok").await.expect("verbal ok");
    let perm_req = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
        .await
        .expect("perm timeout")
        .expect("handoff perm");

    h.input
        .queue("queued message that must not race Session A")
        .await
        .expect("queue follow-up");
    perm_req
        .approve_with_scope_and_note(ApprovalScope::Once, "ok", None)
        .expect("approve handoff");

    let mut saw_trailing_skipped = false;
    wait_for_event_until(
        &mut h.events,
        "trailing skipped + waiting",
        |event| match event {
            RuntimeEvent::ToolCallFinished { result, .. }
                if result.call_id().as_str() == "c-trailing" =>
            {
                assert!(
                    result
                        .diagnostic()
                        .expect("settled")
                        .message()
                        .contains("paused")
                );
                saw_trailing_skipped = true;
                None
            }
            RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            } if saw_trailing_skipped => Some(()),
            _ => None,
        },
    )
    .await;
    assert_eq!(side_effect_calls.load(Ordering::SeqCst), 0);

    h.close().await;
    assert_eq!(provider.recorded_requests().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn manual_compaction_while_handoff_parked_keeps_queue_paused_and_emits_waiting() {
    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-150500-compact-park.md";
    write_workspace_plan(workspace.path(), plan_rel, "# Compact Park\n\nSteps.\n");

    let (perm_source, perm_rx) = ChannelPermissionAdmissionSource::channel(2);
    let provider = Arc::new(RecordingProvider::new(
        "compact-park-provider",
        vec![
            text_response("First completed turn."),
            text_response("Second completed turn."),
            tool_response(vec![tool_call_output(
                "c-ho",
                "exit_plan_mode",
                json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
            )]),
            text_response("EXPLICIT_FOLLOWUP_TURN"),
        ],
    ));
    let compact_started = Arc::new(tokio::sync::Notify::new());
    let compact_release = Arc::new(tokio::sync::Notify::new());
    struct GatedCompactor {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    impl merry_llm::ModelProvider for GatedCompactor {
        fn name(&self) -> &merry_core::ProviderName {
            static NAME: std::sync::OnceLock<merry_core::ProviderName> = std::sync::OnceLock::new();
            NAME.get_or_init(|| merry_core::ProviderName::new("gated-compactor").expect("name"))
        }
        fn capabilities(&self) -> &merry_llm::ModelCapabilities {
            static CAPS: std::sync::OnceLock<merry_llm::ModelCapabilities> =
                std::sync::OnceLock::new();
            CAPS.get_or_init(|| {
                merry_llm::ModelCapabilities::new(
                    true,
                    true,
                    false,
                    true,
                    Some(64_000),
                    Some(16_384),
                )
                .expect("caps")
            })
        }
        fn stream_model<'a>(
            &'a self,
            _request: merry_llm::ModelRequest,
            _context: merry_llm::ModelStreamContext,
        ) -> merry_llm::ModelProviderFuture<
            'a,
            Result<merry_llm::ModelEventStream, merry_llm::ModelError>,
        > {
            Box::pin(async move {
                self.started.notify_one();
                self.release.notified().await;
                let events = vec![Ok(merry_llm::ModelEvent::Completed {
                    response: text_response("Compacted checkpoint."),
                })];
                Ok(Box::pin(futures_util::stream::iter(events)) as merry_llm::ModelEventStream)
            })
        }
    }
    let compactor = Arc::new(GatedCompactor {
        started: Arc::clone(&compact_started),
        release: Arc::clone(&compact_release),
    });
    let runtime = runtime_builder("session-compact-park", provider.clone(), workspace.path())
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            compactor,
            ModelName::new("test/compactor").expect("m"),
        )
        .permission_review_mode(PermissionReviewMode::HostDecisionOnly)
        .permission_admission_source(Arc::new(perm_source))
        .build()
        .expect("runtime builds");
    let mut h = HandoffHarness::start(runtime.clone(), provider.clone(), Some(perm_rx));

    wait_for_waiting(&mut h.events).await;
    h.input.submit("Turn 1 context.").await.expect("t1");
    wait_for_waiting(&mut h.events).await;
    h.input.submit("Turn 2 context.").await.expect("t2");
    wait_for_waiting(&mut h.events).await;
    h.control.set_plan_mode(true).await.expect("arm plan");
    h.input.submit("Hand off plan.").await.expect("t3");
    let req = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
        .await
        .expect("perm")
        .expect("req");
    h.input
        .queue("must stay parked after compaction")
        .await
        .expect("queue during active turn");
    req.approve("handoff ok").expect("approve");
    let _ = wait_for_plan_approved(&mut h.events, true).await;

    // Trigger manual compaction while parked, unpause the queue mid-compaction,
    // then release compaction: B1 requires `run_manual_compaction` to re-pause
    // the queue and emit `WaitingForInput` without auto-dispatching.
    let compact_control = h.control.clone();
    let policy = merry_runtime::CitationCompactionPolicy::default()
        .with_retained_model_turns(1)
        .expect("policy");
    let mut compact_task =
        tokio::spawn(async move { compact_control.compact(None, Some(policy)).await });
    timeout(EVENT_TIMEOUT, async {
        tokio::select! {
            () = compact_started.notified() => {}
            res = &mut compact_task => panic!("compaction finished early before starting model: {res:?}"),
        }
    })
    .await
    .expect("compaction started");
    h.input
        .set_paused(false)
        .await
        .expect("unpause during compaction");
    compact_release.notify_one();
    let _ = compact_task
        .await
        .expect("compact join")
        .expect("manual compact");
    wait_for_waiting(&mut h.events).await;

    let queue_snapshot = h.input.snapshot().await.expect("snapshot");
    assert!(
        queue_snapshot.paused,
        "queue must remain paused while handoff_parked"
    );
    assert_eq!(
        provider.recorded_requests().len(),
        3,
        "parked session must not auto-dispatch"
    );

    // Explicit follow-up flush clears `handoff_parked` cleanly via `reset_turn_state`.
    h.input.flush().await.expect("explicit flush");
    wait_for_waiting(&mut h.events).await;
    assert_eq!(provider.recorded_requests().len(), 4);
    h.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn approve_rejects_unsubmitted_plan_after_qa_and_ignores_model_reason() {
    let workspace = tempdir().expect("workspace");
    let final_rel = ".merry/plans/20261217-final-plan.md";
    write_workspace_plan(workspace.path(), final_rel, "# Final Plan\n\nReal.\n");

    let provider = Arc::new(RecordingProvider::new(
        "guardrail-provider",
        vec![
            text_response("Should we use SQLite or Postgres?"),
            tool_response(vec![tool_call_output(
                "c-unseen",
                "exit_plan_mode",
                json!({ "action": "approve", "file_path": final_rel }),
            )]),
            tool_response(vec![tool_call_output(
                "c-submit",
                "exit_plan_mode",
                json!({ "file_path": final_rel }),
            )]),
            tool_response(vec![tool_call_output(
                "c-approve",
                "exit_plan_mode",
                json!({ "action": "approve", "reason": "spoofed\x00note" }),
            )]),
            text_response("approved final plan"),
        ],
    ));
    let runtime = runtime_builder("session-guardrail-qa", provider.clone(), workspace.path())
        .build()
        .expect("runtime builds");
    runtime.set_plan_mode(true, false).await.expect("arm");
    let mut h = HandoffHarness::start(runtime.clone(), provider, None);

    h.input.submit("Design storage.").await.expect("t1");
    wait_for_waiting(&mut h.events).await;

    h.input.submit("Use SQLite.").await.expect("t2");
    let mut saw_unseen_reject = false;
    let mut awaiting_id = None;
    let submitted_id =
        wait_for_event_until(
            &mut h.events,
            "unseen reject + review",
            |event| match event {
                RuntimeEvent::ToolCallFinished { result, .. }
                    if result.call_id().as_str() == "c-unseen" =>
                {
                    assert_eq!(
                        result.diagnostic().expect("unseen fails").code(),
                        "plan_approval_requires_user_response"
                    );
                    saw_unseen_reject = true;
                    None
                }
                RuntimeEvent::PlanApprovalRequested { plan, .. } => {
                    awaiting_id = Some(plan.summary.id);
                    None
                }
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                } => awaiting_id.take(),
                _ => None,
            },
        )
        .await;
    assert!(saw_unseen_reject);

    h.input.submit("ok").await.expect("t3");
    let (plan_id, note) = wait_for_plan_approved(&mut h.events, false).await;
    assert_eq!(plan_id, submitted_id);
    assert_eq!(
        note, None,
        "model reason must never populate Approved {{ note }}"
    );

    let snapshot = runtime.plan_session_snapshot().await;
    assert_eq!(snapshot.plans[0].workspace_path.as_deref(), Some(final_rel));
    assert_eq!(snapshot.plans[0].status, PlanDocumentStatus::Approved);
    h.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn journal_resume_preserves_followup_turn_for_in_place_approval() {
    let workspace = tempdir().expect("workspace");
    let store_dir = tempdir().expect("store");
    let store = FileSessionStore::new(store_dir.path());
    let plan_rel = ".merry/plans/20261217-153000-resume-followup.md";
    write_workspace_plan(workspace.path(), plan_rel, "# Resume Plan\n\nSteps.\n");

    let session_id = SessionId::new("session-resume-followup").expect("id");
    let provider1 = Arc::new(RecordingProvider::new(
        "resume-p1",
        vec![
            tool_response(vec![tool_call_output(
                "c-rev",
                "exit_plan_mode",
                json!({ "file_path": plan_rel }),
            )]),
            text_response("Ready whenever you want me to finalize."),
        ],
    ));
    let rt1 = runtime_builder(session_id.as_str(), provider1.clone(), workspace.path())
        .session_store(store.clone())
        .build()
        .expect("rt1");
    rt1.set_plan_mode(true, false).await.expect("arm");
    let mut h1 = HandoffHarness::start(rt1, provider1, None);
    h1.input.submit("Plan.").await.expect("t1");
    let _ = wait_for_plan_review_pause(&mut h1.events).await;
    h1.input.submit("ok").await.expect("t2");
    wait_for_waiting(&mut h1.events).await;
    h1.close().await;

    let provider2 = Arc::new(RecordingProvider::new(
        "resume-p2",
        vec![
            tool_response(vec![tool_call_output(
                "c-approve-resumed",
                "exit_plan_mode",
                json!({ "action": "approve" }),
            )]),
            text_response("approved after resume"),
        ],
    ));
    let mgr2 = immediate_subagent_manager(session_id.clone());
    let rt2 = runtime_builder(session_id.as_str(), provider2.clone(), workspace.path())
        .subagent_manager(mgr2.clone())
        .resume_from_store(store)
        .await
        .expect("resumed rt2");
    let mut h2 = HandoffHarness::start(rt2.clone(), provider2, None);

    // Wake resumed `rt2` via a loop-control subagent notification (NO new user message!)
    // so in-place `action: "approve"` succeeding strictly proves journal replay restored
    // `received_followup_user_turn_while_active`.
    mgr2.spawn(
        vec![SubagentTaskSpec::new("resume trigger", Some(2)).expect("spec")],
        None,
        CancellationToken::new(),
    )
    .await
    .expect("spawn resume trigger");

    let (_, note) = wait_for_plan_approved(&mut h2.events, false).await;
    assert_eq!(note, None);
    assert_eq!(
        rt2.plan_session_snapshot().await.mode,
        PlanModeState::Inactive
    );
    h2.close().await;
    rt2.shutdown_subagents().await;
}

#[tokio::test(flavor = "current_thread")]
async fn handoff_parking_suppresses_subagent_notifications_for_both_model_and_plan_view() {
    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-153500-subagent-park.md";
    write_workspace_plan(
        workspace.path(),
        plan_rel,
        "# Subagent Park Plan\n\nSteps.\n",
    );

    // Case 1: Model-initiated `approve_and_handoff` with a subagent completing mid-permission-wait.
    {
        let session_id = SessionId::new("session-subagent-park").expect("id");
        let mgr = immediate_subagent_manager(session_id.clone());
        let (perm_source, perm_rx) = ChannelPermissionAdmissionSource::channel(2);
        let provider = Arc::new(RecordingProvider::new(
            "subagent-park-provider",
            vec![
                tool_response(vec![tool_call_output(
                    "c-rev",
                    "exit_plan_mode",
                    json!({ "file_path": plan_rel }),
                )]),
                tool_response(vec![tool_call_output(
                    "c-ho",
                    "exit_plan_mode",
                    json!({ "action": "approve_and_handoff" }),
                )]),
                text_response("UNEXPECTED_SUBAGENT_NOTIFICATION_RACE"),
            ],
        ));
        let runtime = runtime_builder(session_id.as_str(), provider.clone(), workspace.path())
            .permission_review_mode(PermissionReviewMode::HostDecisionOnly)
            .permission_admission_source(Arc::new(perm_source))
            .subagent_manager(mgr.clone())
            .build()
            .expect("builds");
        runtime.set_plan_mode(true, false).await.expect("arm");
        let mut h = HandoffHarness::start(runtime.clone(), provider.clone(), Some(perm_rx));

        h.input.submit("Draft plan.").await.expect("t1");
        let _ = wait_for_plan_review_pause(&mut h.events).await;
        h.input.submit("ok").await.expect("t2");
        let req = timeout(EVENT_TIMEOUT, h.perm_rx().recv())
            .await
            .expect("perm")
            .expect("req");

        mgr.spawn(
            vec![SubagentTaskSpec::new("bg check", Some(2)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn bg child");
        wait_for_event_until(&mut h.events, "bg child complete", |e| {
            matches!(e, RuntimeEvent::SubagentCompleted { .. }).then_some(())
        })
        .await;

        req.approve("proceed to handoff").expect("approve");
        let _ = wait_for_plan_approved(&mut h.events, true).await;
        let _ = h.input.snapshot().await.expect("barrier");
        assert_eq!(provider.recorded_requests().len(), 2);
        h.close().await;
        runtime.shutdown_subagents().await;
    }

    // Case 2: PlanView `Approved { handoff: true }` also parks against late subagent notifications.
    {
        let session_id = SessionId::new("session-planview-park").expect("id");
        let mgr = immediate_subagent_manager(session_id.clone());
        let provider = Arc::new(RecordingProvider::new(
            "planview-park-provider",
            vec![
                tool_response(vec![tool_call_output(
                    "c-rev",
                    "exit_plan_mode",
                    json!({ "file_path": plan_rel }),
                )]),
                text_response("UNEXPECTED_POST_PLANVIEW_HANDOFF_TURN"),
            ],
        ));
        let runtime = runtime_builder(session_id.as_str(), provider.clone(), workspace.path())
            .subagent_manager(mgr.clone())
            .build()
            .expect("builds");
        runtime.set_plan_mode(true, false).await.expect("arm");
        let mut h = HandoffHarness::start(runtime.clone(), provider.clone(), None);

        h.input.submit("Draft plan.").await.expect("t1");
        let plan_id = wait_for_plan_review_pause(&mut h.events).await;
        h.control
            .resolve_plan_review(
                plan_id,
                PlanReviewDecision::Approved {
                    note: None,
                    handoff: true,
                },
            )
            .await
            .expect("resolve");
        mgr.spawn(
            vec![SubagentTaskSpec::new("late bg child", Some(2)).expect("spec")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
        wait_for_event_until(&mut h.events, "late bg child complete", |e| {
            matches!(e, RuntimeEvent::SubagentCompleted { .. }).then_some(())
        })
        .await;
        let _ = h.input.snapshot().await.expect("barrier");
        assert_eq!(provider.recorded_requests().len(), 1);
        h.close().await;
        runtime.shutdown_subagents().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn interrupt_redirect_after_handoff_clears_staged_latch_and_runs_redirected_turn() {
    struct AfterHandoffPauseHook {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl RuntimeHookHandler for AfterHandoffPauseHook {
        fn subscriptions(&self) -> HookSubscriptions {
            HookSubscriptions::none().with_after_tool_call(ToolHookFilter::All)
        }

        fn after_tool_call<'a>(
            &'a self,
            context: AfterToolCallContext,
            cancellation_token: CancellationToken,
        ) -> HookFuture<'a, AfterToolDecision> {
            let entered = Arc::clone(&self.entered);
            let release = Arc::clone(&self.release);
            Box::pin(async move {
                if context.tool_name.as_str() == "exit_plan_mode" {
                    entered.notify_one();
                    tokio::select! {
                        () = release.notified() => {}
                        () = cancellation_token.cancelled() => {}
                    }
                }
                Ok(AfterToolDecision::continue_normally())
            })
        }
    }

    let workspace = tempdir().expect("workspace");
    let plan_rel = ".merry/plans/20261217-154500-redirect-clear.md";
    write_workspace_plan(workspace.path(), plan_rel, "# Redirect Plan\n\nSteps.\n");

    let hook_entered = Arc::new(tokio::sync::Notify::new());
    let hook_release = Arc::new(tokio::sync::Notify::new());
    let side_effect_calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(RecordingProvider::new(
        "redirect-clear-provider",
        vec![
            tool_response(vec![tool_call_output(
                "c-ho",
                "exit_plan_mode",
                json!({ "action": "approve_and_handoff", "file_path": plan_rel }),
            )]),
            tool_response(vec![tool_call_output(
                "c-redirect-tool",
                "side_effect_tool",
                json!({}),
            )]),
            text_response("REDIRECTED_TURN_COMPLETED"),
        ],
    ));
    let runtime = runtime_builder("session-redirect-clear", provider.clone(), workspace.path())
        .permission_review_mode(PermissionReviewMode::FullyTrusted)
        .hooks(Arc::new(AfterHandoffPauseHook {
            entered: Arc::clone(&hook_entered),
            release: Arc::clone(&hook_release),
        }))
        .register_tool(side_effect_registered_tool(Arc::clone(&side_effect_calls)))
        .build()
        .expect("builds");
    runtime.set_plan_mode(true, false).await.expect("arm");
    let mut h = HandoffHarness::start(runtime.clone(), provider, None);

    h.input.submit("Hand off plan.").await.expect("t1");
    timeout(EVENT_TIMEOUT, hook_entered.notified())
        .await
        .expect("after_tool_call hook must fire");

    h.control
        .interrupt(
            merry_runtime::InterruptReason::UserCancel,
            Some(
                merry_runtime::UserMessageInput::text_only("Wait, stay here and run the probe.")
                    .expect("msg"),
            ),
        )
        .await
        .expect("redirect");
    hook_release.notify_one();

    let (mut saw_handoff_committed, mut saw_redirect_done) = (false, false);
    wait_for_event_until(&mut h.events, "redirect completion", |event| match event {
        RuntimeEvent::PlanReviewed {
            decision: PlanReviewDecision::Approved { handoff: true, .. },
            ..
        } => {
            saw_handoff_committed = true;
            None
        }
        RuntimeEvent::AssistantMessage { text, .. }
            if text.contains("REDIRECTED_TURN_COMPLETED") =>
        {
            saw_redirect_done = true;
            None
        }
        RuntimeEvent::AgentRunStateChanged {
            state: AgentRunState::WaitingForInput,
        } if saw_redirect_done => Some(()),
        _ => None,
    })
    .await;
    assert!(saw_handoff_committed);
    assert_eq!(side_effect_calls.load(Ordering::SeqCst), 1);
    assert!(runtime.take_pending_session_handoff().is_none());
    h.close().await;
}
