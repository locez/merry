use crate::unified_agent::{
    subagent_support::{child_factory, runtime_with_subagents, spawn_one, wait_one},
    support::{
        FakeApplyPatchTool, GatedTool, ProviderStep, ScriptedProvider, await_notified,
        close_session, extract_user_texts, model_name, session_id, start_session_waiting,
        summary_contract, text_event, text_event_with_usage, tool_call, tool_calls_event,
        tool_calls_event_with_usage, turn_req,
    },
};
use merry_core::{AgentRunState, ModelUsage, RuntimeEvent, RuntimeJournalPayload};
use merry_llm::{ModelError, ModelRetryPolicy, ProviderErrorKind};
use merry_runtime::{
    AfterModelDecision, AfterModelStepContext, Agent, AgentConfig, AgentLoopBlockedReason,
    AgentLoopStatus, AgentModelSelection, AgentRunMessage, AgentSettingsUpdate,
    FINAL_OUTPUT_TOOL_NAME, HookRegistry, PermissionActor, Runtime, RuntimeHookHandler,
    RuntimeModelRole, SendSubagentMessageOptions, SendSubagentMessageOutcome, SubagentConfig,
    SubagentManager, SubagentStatusLabel, TurnBudget, TurnRequest, child_agent_config,
    subagent_registered_tools,
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

fn quota_exceeded_step(message: &str) -> ProviderStep {
    ProviderStep::SetupError(ModelError::provider(
        ProviderErrorKind::QuotaExceeded,
        message,
    ))
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn export_live_agent_env_strips_quota_wait_without_mutating_root() {
    let root_retry = ModelRetryPolicy::coding_agent_default().with_quota_wait_enabled(true);
    let comp_retry = ModelRetryPolicy::coding_agent_default().with_quota_wait_enabled(true);
    let appr_retry = ModelRetryPolicy::coding_agent_default().with_quota_wait_enabled(true);
    assert!(root_retry.quota_wait_enabled());

    let provider = Arc::new(ScriptedProvider::new(vec![
        ProviderStep::SetupError(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "root quota reset",
            Some(Duration::from_secs(5)),
        )),
        ProviderStep::Events(vec![Ok(text_event("root waited on quota and recovered"))]),
    ]));
    let sid = session_id("quota-strip-root");
    let mgr = SubagentManager::new(
        sid.clone(),
        SubagentConfig::default(),
        child_factory(|input| {
            Runtime::builder(input.session_id)
                .build()
                .map(|rt| Agent::new(rt, child_agent_config()))
        }),
    );
    let root = Runtime::builder(sid)
        .model_provider(provider.clone(), model_name())
        .model_retry_policy(root_retry)
        .model_provider_for_role_with_retry_and_reasoning(
            RuntimeModelRole::ContextCompaction,
            provider.clone(),
            model_name(),
            comp_retry,
            None,
        )
        .model_provider_for_role_with_retry_and_reasoning(
            RuntimeModelRole::ApprovalReview,
            provider.clone(),
            model_name(),
            appr_retry,
            None,
        )
        .subagent_manager(mgr.clone())
        .build()
        .expect("root builds");

    let live_env = mgr.live_env().await.expect("live env");
    assert!(
        !live_env.primary_retry_policy.quota_wait_enabled(),
        "child primary_retry_policy must have quota_wait stripped"
    );
    assert!(
        !live_env
            .compaction_role
            .as_ref()
            .expect("compaction role")
            .retry_policy
            .quota_wait_enabled(),
        "child compaction_role must have quota_wait stripped"
    );
    assert!(
        !live_env
            .approval_review_role
            .as_ref()
            .expect("approval role")
            .retry_policy
            .quota_wait_enabled(),
        "child approval_review_role must have quota_wait stripped"
    );

    // Exporting a child snapshot must NEVER mutate Root's own retry policy: Root still waits
    // through QuotaExceeded and completes via the second scripted provider response.
    let agent = Agent::new(root.clone(), AgentConfig::default());
    let result = agent
        .run_turn(turn_req("verify root quota wait"))
        .await
        .expect("root turn ok");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(provider.requests().len(), 2);

    // Meanwhile, when quota_wait is disabled (as for children), QuotaExceeded maps cleanly to
    // AgentLoopStatus::Blocked { reason: AgentLoopBlockedReason::QuotaExceeded { diagnostic } }
    // preserving error code `model_quota_exceeded`.
    let no_wait_rt = Runtime::builder(session_id("quota-blocked-status"))
        .model_provider(
            Arc::new(ScriptedProvider::new(vec![quota_exceeded_step(
                "quota exhausted",
            )])),
            model_name(),
        )
        .model_retry_policy(live_env.primary_retry_policy)
        .build()
        .expect("no-wait rt builds");
    let blocked = Agent::new(no_wait_rt, AgentConfig::default())
        .run_turn(turn_req("trigger quota blocked"))
        .await
        .expect("turn returns Blocked rather than Err");
    match blocked.status() {
        AgentLoopStatus::Blocked {
            reason: AgentLoopBlockedReason::QuotaExceeded { diagnostic },
        } => assert_eq!(diagnostic.code(), "model_quota_exceeded"),
        other => panic!("expected Blocked(QuotaExceeded), got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn quota_exceeded_blocks_child_preserves_grandchild_wakes_root_via_watch_and_rolls_up_paths_and_usage()
 {
    let gc_tool = GatedTool::new();
    let gc_tool_for_factory = gc_tool.clone();

    let gc_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event_with_usage(
            vec![tool_call("gc-patch", "apply_patch", json!({}))],
            Some(ModelUsage::new(300, 100)),
        ))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "gc-gate",
            "gc_gate",
            json!({"query": "hold while depth-1 blocks"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event_with_usage(
            "grandchild completed while parent blocked",
            50,
            50,
        ))]),
    ]);

    // Depth-1 lead:
    // Turn 1: spawns depth-2 grandchild with wait="none" (usage 100+20 = 120).
    // Turn 2: hits model_quota_exceeded -> Blocked(QuotaExceeded) while grandchild is still running!
    // Turn 3 (after hot wake): completes with usage 40+10 = 50.
    let d1_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event_with_usage(
            vec![tool_call(
                "d1-spawn",
                "spawn_subagents",
                json!({
                    "tasks": [{ "task": "Run grandchild edit" }],
                    "wait": "none"
                }),
            )],
            Some(ModelUsage::new(100, 20)),
        ))]),
        quota_exceeded_step("rate/quota exhausted for depth-1"),
        ProviderStep::Events(vec![Ok(text_event_with_usage(
            "depth-1 resumed and collected grandchild work",
            40,
            10,
        ))]),
    ]);

    let d1_mgr_slot: Arc<Mutex<Option<SubagentManager>>> = Arc::new(Mutex::new(None));
    let d1_mgr_slot_clone = Arc::clone(&d1_mgr_slot);

    let root_id = session_id("quota-grandchild-root");
    let root_mgr = SubagentManager::new(
        root_id.clone(),
        SubagentConfig::new(4, 2).expect("cfg"),
        child_factory(move |input| {
            let env = input.live_env.expect("live env");
            let gcp = gc_provider.clone();
            let gct = gc_tool_for_factory.clone();
            let d1_mgr = SubagentManager::runtime_controlled_in_tree(
                input.session_id.clone(),
                SubagentConfig::new(4, 2).expect("cfg"),
                child_factory(move |gc_input| {
                    let rt = Runtime::builder(gc_input.session_id)
                        .model_provider(Arc::new(gcp.clone()), model_name())
                        .register_tool(FakeApplyPatchTool::registered("src/from_grandchild.rs"))
                        .register_tool(gct.registered("gc_gate"))
                        .build()?;
                    Ok(Agent::new(rt, child_agent_config()))
                }),
                true,
                1,
                Arc::clone(&env.tree_slot_pool),
                Arc::clone(&env.tree_settle_tx),
            )
            .with_owner_agent_id(input.agent_id.clone());
            *d1_mgr_slot_clone.lock().expect("lock") = Some(d1_mgr.clone());
            let mut builder = Runtime::builder(input.session_id)
                .root_session_id(env.root_session_id)
                .delegation_depth(1)
                .permission_actor(PermissionActor::Subagent {
                    agent_id: input.agent_id.expect("agent id"),
                    display_name: None,
                    role: Some("coder".to_owned()),
                })
                .model_provider(Arc::new(d1_provider.clone()), model_name())
                .subagent_manager(d1_mgr.clone());
            for tool in subagent_registered_tools(d1_mgr)? {
                builder = builder.register_tool(tool);
            }
            Ok(Agent::new(builder.build()?, child_agent_config()))
        }),
    );

    let root_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "root-spawn",
            "spawn_subagents",
            json!({ "tasks": [{ "task": "Run depth-1 lead" }], "wait": "none" }),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("root waiting for lead"))]),
        // Root gets notification when depth-1 hits QuotaExceeded (with active_children == 1).
        ProviderStep::Events(vec![Ok(text_event(
            "root observed blocked lead, waiting for healthy grandchild",
        ))]),
    ]);
    let mut root_builder = Runtime::builder(root_id)
        .model_provider(Arc::new(root_provider), model_name())
        .subagent_manager(root_mgr.clone());
    for tool in subagent_registered_tools(root_mgr.clone()).expect("tools") {
        root_builder = root_builder.register_tool(tool);
    }
    let root_rt = root_builder.build().expect("root builds");
    let root_agent = Agent::new(root_rt.clone(), AgentConfig::default());

    let mut root_run = root_agent
        .start_turn(turn_req("delegate work"))
        .expect("root turn starts");

    // Wait until grandchild reaches `gc_gate` AND depth-1 settles into Blocked(QuotaExceeded).
    await_notified(&gc_tool.entered, "grandchild entered gc_gate").await;
    let blocked_view = timeout(Duration::from_secs(3), async {
        loop {
            let snap = root_mgr.snapshot().await;
            if let Some(first) = snap.first()
                && first.status == SubagentStatusLabel::Blocked
            {
                return first.clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("depth-1 settled into Blocked(QuotaExceeded)");
    assert_eq!(
        blocked_view.diagnostics.as_ref().map(|d| d.code()),
        Some("model_quota_exceeded")
    );
    assert_eq!(
        blocked_view.active_children, 1,
        "Blocked(QuotaExceeded) lead must preserve healthy active grandchild and report active_children == 1"
    );
    assert!(
        root_mgr.has_active_descendants().await,
        "root must still see active grandchild even though depth-1 is terminal Blocked"
    );

    // Release grandchild while depth-1 is Blocked: tree watch must wake Root's ExitAfterTurn!
    gc_tool.release.notify_one();
    let root_result = timeout(Duration::from_secs(5), root_run.result())
        .await
        .expect("Root ExitAfterTurn must wake via tree watch when grandchild finishes")
        .expect("root turn ok");
    assert_eq!(root_result.status(), &AgentLoopStatus::Completed);
    assert!(!root_mgr.has_active_descendants().await);

    // Now hot-wake depth-1: it must recursively aggregate grandchild `changed_paths` AND
    // reconcile delayed grandchild token usage (500 tokens) into Root!
    let wake_out = root_mgr
        .send_message_with_options(
            &blocked_view.agent_id,
            "Finalize after grandchild finished".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake ok");
    assert_eq!(wake_out.outcome, SendSubagentMessageOutcome::Woken);
    let final_d1 = wait_one(&root_mgr, &blocked_view.agent_id, 3).await;
    assert_eq!(final_d1.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        final_d1.agents[0].changed_paths,
        vec!["src/from_grandchild.rs".to_owned()],
        "hot-woken parent must recursively union delayed grandchild changed_paths"
    );
    // Total usage folded into Root must include depth-1 turn 1 (120) + grandchild (400 + 100 = 500) + depth-1 turn 3 (50) = 670!
    let root_usage = root_rt.usage().await.expect("root usage");
    assert_eq!(
        root_usage.total.total_tokens, 670,
        "delayed grandchild usage must NOT evaporate on hot wake"
    );
    root_rt.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn hard_limit_token_budget_cancels_active_grandchild_and_runtime_close_is_unconditional() {
    // 1. TokenBudgetExceeded on depth-1 MUST cancel its active grandchild.
    let gc_tool = GatedTool::new();
    let gc_tool_clone = gc_tool.clone();
    let gc_mgr_slot: Arc<Mutex<Option<SubagentManager>>> = Arc::new(Mutex::new(None));
    let gc_mgr_slot_clone = Arc::clone(&gc_mgr_slot);

    let d1_provider = ScriptedProvider::new(vec![
        // Turn 1 stays under the 50-token cap so `spawn_subagents` actually launches `gc`.
        ProviderStep::Events(vec![Ok(tool_calls_event_with_usage(
            vec![tool_call(
                "d1-spawn",
                "spawn_subagents",
                json!({ "tasks": [{ "task": "Run gc" }], "wait": "none" }),
            )],
            Some(ModelUsage::new(10, 10)),
        ))]),
        // Turn 2 exceeds the 50-token cap while `gc` is active -> trips TokenBudgetExceeded!
        ProviderStep::Events(vec![Ok(tool_calls_event_with_usage(
            vec![tool_call(
                "d1-over-budget",
                "wait_subagents",
                json!({ "ids": ["agent-1.1"] }),
            )],
            Some(ModelUsage::new(100, 100)),
        ))]),
    ]);
    let gc_provider =
        ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
            vec![tool_call("gc-hold", "gc_hold", json!({"query": "wait"}))],
        ))])]);

    let root_id = session_id("hard-limit-cancel-gc");
    let config = SubagentConfig::new(4, 2)
        .expect("cfg")
        .with_max_total_tokens(Some(50))
        .expect("cap");
    let root_mgr = SubagentManager::new(
        root_id.clone(),
        config,
        child_factory(move |input| {
            let env = input.live_env.expect("env");
            let gcp = gc_provider.clone();
            let gct = gc_tool_clone.clone();
            let d1_mgr = SubagentManager::runtime_controlled_in_tree(
                input.session_id.clone(),
                SubagentConfig::new(4, 2).expect("cfg"),
                child_factory(move |gc_input| {
                    let rt = Runtime::builder(gc_input.session_id)
                        .model_provider(Arc::new(gcp.clone()), model_name())
                        .register_tool(gct.registered("gc_hold"))
                        .build()?;
                    Ok(Agent::new(rt, child_agent_config()))
                }),
                true,
                1,
                Arc::clone(&env.tree_slot_pool),
                Arc::clone(&env.tree_settle_tx),
            )
            .with_owner_agent_id(input.agent_id.clone());
            *gc_mgr_slot_clone.lock().expect("lock") = Some(d1_mgr.clone());
            let mut b = Runtime::builder(input.session_id)
                .model_provider(Arc::new(d1_provider.clone()), model_name())
                .subagent_manager(d1_mgr.clone());
            for tool in subagent_registered_tools(d1_mgr)? {
                b = b.register_tool(tool);
            }
            Ok(Agent::new(b.build()?, child_agent_config()))
        }),
    );
    let root_rt = Runtime::builder(root_id)
        .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
        .subagent_manager(root_mgr.clone())
        .build()
        .expect("root builds");

    let d1_id = spawn_one(&root_mgr, "exceed token cap", 4).await;
    let d1_done = wait_one(&root_mgr, &d1_id, 5).await;
    assert_eq!(d1_done.agents[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(
        d1_done.agents[0].diagnostics.as_ref().map(|d| d.code()),
        Some("subagent_token_budget_exceeded")
    );
    assert!(
        !root_mgr.has_active_descendants().await,
        "TokenBudgetExceeded hard limit must cancel active grandchildren"
    );
    let gc_mgr = gc_mgr_slot.lock().expect("lock").clone().expect("gc mgr");
    let gc_snap = gc_mgr.snapshot().await;
    assert_eq!(gc_snap.len(), 1);
    assert_eq!(gc_snap[0].status, SubagentStatusLabel::Cancelled);
    root_rt.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn final_output_tool_waits_for_active_subagent_and_fires_after_model_step_with_actor_and_depth()
 {
    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let (cs, cr) = (Arc::clone(&child_started), Arc::clone(&child_release));

    let observed_contexts: Arc<Mutex<Vec<AfterModelStepContext>>> =
        Arc::new(Mutex::new(Vec::new()));
    let obs_clone = Arc::clone(&observed_contexts);
    let hooks: Arc<dyn RuntimeHookHandler> =
        Arc::new(HookRegistry::new().after_model_step(move |ctx| {
            let obs = Arc::clone(&obs_clone);
            async move {
                obs.lock().expect("lock").push(ctx);
                AfterModelDecision::accept()
            }
        }));

    let parent_provider = ScriptedProvider::new(vec![
        // Turn 1: spawns child (wait=none).
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "sp-fo",
            "spawn_subagents",
            json!({ "tasks": [{ "task": "background child" }], "wait": "none" }),
        )]))]),
        // Turn 2: prematurely calls merry_final_output while child is still active -> waits & preempts!
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "premature-fo",
            FINAL_OUTPUT_TOOL_NAME,
            json!({ "summary": "before child finished" }),
        )]))]),
        // Turn 3: incorporates child result and submits final output.
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "real-fo",
            FINAL_OUTPUT_TOOL_NAME,
            json!({ "summary": "after child finished" }),
        )]))]),
    ]);

    let sid = session_id("final-output-wait-and-hook");
    let child_hooks = Arc::clone(&hooks);
    let mgr = SubagentManager::new(
        sid.clone(),
        SubagentConfig::default(),
        child_factory(move |input| {
            let p = ScriptedProvider::gated_first(
                Arc::clone(&cs),
                Arc::clone(&cr),
                "child result ready",
                &[],
            );
            let rt = Runtime::builder(input.session_id)
                .delegation_depth(1)
                .permission_actor(PermissionActor::Subagent {
                    agent_id: input.agent_id.expect("id"),
                    display_name: None,
                    role: Some("explore".to_owned()),
                })
                .model_provider(Arc::new(p), model_name())
                .hooks(Arc::clone(&child_hooks))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }),
    );
    let mut builder = Runtime::builder(sid)
        .model_provider(Arc::new(parent_provider.clone()), model_name())
        .hooks(hooks)
        .subagent_manager(mgr.clone());
    for tool in subagent_registered_tools(mgr).expect("tools") {
        builder = builder.register_tool(tool);
    }
    let root = builder.build().expect("root builds");
    let agent = Agent::new(
        root,
        AgentConfig::default().with_final_output_contract(summary_contract()),
    );

    let mut run = agent
        .start_turn(turn_req("run with final output"))
        .expect("starts");
    let releaser = tokio::spawn(async move {
        await_notified(&child_started, "child started").await;
        // Wait briefly for parent to submit turn 2 FinalOutput, then release child.
        tokio::task::yield_now().await;
        child_release.notify_one();
    });

    let result = timeout(Duration::from_secs(5), run.result())
        .await
        .expect("turn finishes")
        .expect("turn ok");
    releaser.await.expect("releaser joins");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert!(
        result
            .final_output_json()
            .expect("json")
            .json()
            .contains("after child finished")
    );
    assert!(result.events().iter().any(|ev| matches!(
        &ev.payload,
        RuntimeJournalPayload::ToolCallResolved { result }
            if result.call_id().as_str() == "premature-fo"
    )));

    let contexts = observed_contexts.lock().expect("lock");
    let fo_ctx = contexts
        .iter()
        .find(|ctx| {
            ctx.pending_tool_names
                .iter()
                .any(|t| t.as_str() == FINAL_OUTPUT_TOOL_NAME)
        })
        .expect("AfterModelStep must fire for FinalOutput tool call");
    assert!(fo_ctx.is_final_turn);
    assert_eq!(fo_ctx.actor, PermissionActor::MainAgent);
    assert_eq!(fo_ctx.depth, 0);

    let child_ctx = contexts
        .iter()
        .find(|ctx| matches!(ctx.actor, PermissionActor::Subagent { .. }))
        .expect("AfterModelStep must observe child actor & depth");
    assert_eq!(child_ctx.depth, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn root_fault_pauses_auto_wake_emits_waiting_for_input_and_recovers_with_transactional_peek_ack()
 {
    // Scenario:
    // 1. Root starts an interactive session, spawns a background child.
    // 2. Root's next turn hits QuotaExceeded -> subagent_auto_wake_paused = true.
    // 3. Background child finishes while Root is paused -> unread notification arrives,
    //    Root MUST NOT auto-wake, AND Root emits WaitingForInput (TUI never stalls!).
    // 4. Human switches model on Root and sends "continue":
    //    Step 1 receives BOTH "continue" AND `<subagent-notification>` merged via
    //    append_loop_control_text!
    // 5. After Step 1 succeeds, notification is cleanly acknowledged by `(agent_id, run_epoch)`
    //    so a subsequent turn does not replay it.
    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let (cs, cr) = (Arc::clone(&child_started), Arc::clone(&child_release));

    let root_v1 = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "sp-1",
            "spawn_subagents",
            json!({ "tasks": [{ "task": "background job" }], "wait": "none" }),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("spawned bg job"))]),
        // User asks a follow-up while child runs -> Root hits QuotaExceeded!
        quota_exceeded_step("root hit quota limit"),
    ]);
    let root_v2 = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(text_event("recovered with merged notification"))]),
        ProviderStep::Events(vec![Ok(text_event("clean second human turn"))]),
    ]);

    let (runtime, mgr) = runtime_with_subagents(
        "root-fault-recovery",
        root_v1,
        SubagentConfig::default(),
        child_factory(move |input| {
            let p = ScriptedProvider::gated_first(
                Arc::clone(&cs),
                Arc::clone(&cr),
                "CHILD_RESULT_PAYLOAD",
                &[],
            );
            Runtime::builder(input.session_id)
                .model_provider(Arc::new(p), model_name())
                .build()
                .map(|rt| Agent::new(rt, child_agent_config()))
        }),
    );
    let agent = Agent::new(runtime.clone(), AgentConfig::default());
    let (mut session, input, control) = start_session_waiting(&agent).await;

    // Turn 1: spawn background child and settle back to WaitingForInput.
    input
        .submit("start background work")
        .await
        .expect("submit 1");
    timeout(Duration::from_secs(3), async {
        while let Some(msg) = session.next_message().await.expect("msg") {
            if matches!(
                msg,
                AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput
                })
            ) {
                break;
            }
        }
    })
    .await
    .expect("turn 1 returned to WaitingForInput");
    await_notified(&child_started, "child running").await;

    // Release child right before Turn 2 hits QuotaExceeded, OR release after Turn 2 fails.
    // Let Turn 2 hit QuotaExceeded first.
    input
        .submit("do something while child runs")
        .await
        .expect("submit 2");
    timeout(Duration::from_secs(3), async {
        while let Some(msg) = session.next_message().await.expect("msg") {
            if matches!(
                msg,
                AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput
                })
            ) {
                break;
            }
        }
    })
    .await
    .expect("QuotaExceeded turn must return to WaitingForInput (TUI not stuck)");

    // Now let the child complete while Root is paused!
    child_release.notify_one();
    let snap_done = timeout(Duration::from_secs(3), async {
        loop {
            let snap = mgr.snapshot().await;
            if snap
                .first()
                .is_some_and(|s| s.status == SubagentStatusLabel::Completed)
            {
                return snap;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child completed");
    assert_eq!(snap_done[0].status, SubagentStatusLabel::Completed);

    // Wait briefly by yielding: Root MUST NOT auto-wake while paused, and notifications stay unread.
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(root_v2.requests().is_empty());

    // Switch Root model via live settings update (simulating `/model`) and submit human "continue".
    control
        .update_settings(AgentSettingsUpdate::default().with_primary_model(
            AgentModelSelection::new(
                Arc::new(root_v2.clone()),
                model_name(),
                ModelRetryPolicy::disabled(),
            ),
        ))
        .await
        .expect("update_settings ok");
    input
        .submit("HUMAN_CONTINUE_PROMPT")
        .await
        .expect("submit 3");

    let saw_recovered = timeout(Duration::from_secs(3), async {
        let mut got_text = false;
        while let Some(msg) = session.next_message().await.expect("msg") {
            match msg {
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                    if text == "recovered with merged notification" =>
                {
                    got_text = true;
                }
                AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                }) if got_text => return true,
                _ => {}
            }
        }
        false
    })
    .await
    .expect("recovered turn completed");
    assert!(saw_recovered);

    // Step 1 on root_v2 MUST contain BOTH the human prompt AND the merged unread notification!
    let v2_reqs = root_v2.requests();
    assert_eq!(v2_reqs.len(), 1);
    let step1_texts = extract_user_texts(&v2_reqs[0]);
    assert!(
        step1_texts
            .iter()
            .any(|t| t.contains("HUMAN_CONTINUE_PROMPT")),
        "step 1 must carry human input: {step1_texts:?}"
    );
    assert!(
        step1_texts
            .iter()
            .any(|t| t.contains("<subagent-notification>") && t.contains("CHILD_RESULT_PAYLOAD")),
        "step 1 must merge unread subagent notification via append_loop_control_text: {step1_texts:?}"
    );

    // Next human turn must NOT replay the already-acknowledged notification.
    input.submit("SECOND_CLEAN_PROMPT").await.expect("submit 4");
    timeout(Duration::from_secs(3), async {
        let mut got_text = false;
        while let Some(msg) = session.next_message().await.expect("msg") {
            match msg {
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                    if text == "clean second human turn" =>
                {
                    got_text = true;
                }
                AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput,
                }) if got_text => break,
                _ => {}
            }
        }
    })
    .await
    .expect("second human turn completed");

    let v2_reqs = root_v2.requests();
    assert_eq!(v2_reqs.len(), 2);
    let step2_texts = extract_user_texts(&v2_reqs[1]);
    assert!(
        !step2_texts
            .iter()
            .any(|t| t.contains("<subagent-notification>")),
        "acknowledged notification must not replay: {step2_texts:?}"
    );

    close_session(&mut session, &control).await;
}

#[tokio::test(flavor = "current_thread")]
async fn dual_channels_keep_high_frequency_usage_out_of_retained_events_and_lifecycle_channel() {
    let child_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event_with_usage(
            vec![tool_call("c1", "noop", json!({}))],
            Some(ModelUsage::new(100, 25)),
        ))]),
        ProviderStep::Events(vec![Ok(text_event_with_usage("child done", 50, 25))]),
    ]);
    let parent_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "sp-u",
            "spawn_subagents",
            json!({ "tasks": [{ "task": "emit usage" }], "wait": "all" }),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("parent done"))]),
    ]);

    struct Noop;
    impl merry_runtime::ToolExecutor for Noop {
        fn execute<'a>(
            &'a self,
            _call: merry_core::PendingToolCall,
            _ctx: merry_runtime::ToolExecutionContext,
        ) -> merry_runtime::ToolExecutorFuture<'a> {
            Box::pin(async { Ok(merry_runtime::ToolExecutionOutcome::succeeded_text("ok")) })
        }
    }

    let (runtime, _mgr) = runtime_with_subagents(
        "dual-channel-usage",
        parent_provider,
        SubagentConfig::default(),
        child_factory(move |input| {
            let schema = schemars::Schema::try_from(json!({"type": "object"})).expect("schema");
            let spec = merry_core::ToolSpec::new(
                merry_core::ToolName::new("noop").expect("name"),
                "noop",
                merry_core::ToolInputSchema::new(schema).expect("schema"),
            )
            .expect("spec");
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(child_provider.clone()), model_name())
                .register_tool(merry_runtime::RegisteredTool::read_only(
                    spec,
                    Arc::new(Noop),
                ))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }),
    );

    let agent = Agent::new(runtime.clone(), AgentConfig::default());
    let result = agent
        .run_turn(
            TurnRequest::new(
                merry_runtime::StepInput::user_text("run").expect("input"),
                merry_runtime::StepContext::default(),
            )
            .with_budget(TurnBudget::default().with_max_model_turns(4)),
        )
        .await
        .expect("turn ok");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);

    // Subagent `SessionUsageUpdated` events go over the overwrite `watch` channel and MUST NOT
    // enter `retained_events` (while parent's cumulative usage reflects the folded child tokens).
    let subagent_usage_events = result
        .events()
        .iter()
        .filter(|e| matches!(e.payload, RuntimeJournalPayload::SessionUsageUpdated { .. }))
        .count();
    assert_eq!(
        subagent_usage_events, 0,
        "subagent SessionUsageUpdated must not pollute retained_events"
    );
    assert_eq!(
        runtime.usage().await.expect("usage").total.total_tokens,
        200
    );
    // Lifecycle events (SubagentSpawned, SubagentStarted, SubagentCompleted) still land intact!
    assert!(
        result
            .events()
            .iter()
            .any(|e| matches!(e.payload, RuntimeJournalPayload::SubagentCompleted { .. }))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn runtime_close_unconditionally_cancels_active_grandchildren_under_blocked_parent() {
    let gc_tool = GatedTool::new();
    let gc_tool_clone = gc_tool.clone();

    let d1_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "d1-sp",
            "spawn_subagents",
            json!({ "tasks": [{ "task": "Run blocking gc" }], "wait": "none" }),
        )]))]),
        quota_exceeded_step("depth-1 quota exhausted"),
    ]);
    let gc_provider =
        ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
            vec![tool_call("gc-hold", "gc_hold", json!({"query": "wait"}))],
        ))])]);

    let root_id = session_id("unconditional-close-root");
    let root_mgr = SubagentManager::new(
        root_id.clone(),
        SubagentConfig::new(4, 2).expect("cfg"),
        child_factory(move |input| {
            let env = input.live_env.expect("env");
            let gcp = gc_provider.clone();
            let gct = gc_tool_clone.clone();
            let d1_mgr = SubagentManager::runtime_controlled_in_tree(
                input.session_id.clone(),
                SubagentConfig::new(4, 2).expect("cfg"),
                child_factory(move |gc_input| {
                    let rt = Runtime::builder(gc_input.session_id)
                        .model_provider(Arc::new(gcp.clone()), model_name())
                        .register_tool(gct.registered("gc_hold"))
                        .build()?;
                    Ok(Agent::new(rt, child_agent_config()))
                }),
                true,
                1,
                Arc::clone(&env.tree_slot_pool),
                Arc::clone(&env.tree_settle_tx),
            )
            .with_owner_agent_id(input.agent_id.clone());
            let mut b = Runtime::builder(input.session_id)
                .model_provider(Arc::new(d1_provider.clone()), model_name())
                .subagent_manager(d1_mgr.clone());
            for tool in subagent_registered_tools(d1_mgr)? {
                b = b.register_tool(tool);
            }
            Ok(Agent::new(b.build()?, child_agent_config()))
        }),
    );
    let root_rt = Runtime::builder(root_id)
        .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
        .subagent_manager(root_mgr.clone())
        .build()
        .expect("root builds");

    let d1_id = spawn_one(&root_mgr, "spawn gc then hit quota", 4).await;
    await_notified(&gc_tool.entered, "grandchild running").await;
    let d1_done = wait_one(&root_mgr, &d1_id, 3).await;
    assert_eq!(d1_done.agents[0].status, SubagentStatusLabel::Blocked);
    assert!(root_mgr.has_active_descendants().await);

    // Runtime::close() must unconditionally cancel active grandchildren in bounded time
    // (never waiting on `has_active_descendants()`).
    timeout(Duration::from_secs(3), root_rt.close())
        .await
        .expect("Runtime::close must not wait on healthy active grandchildren")
        .expect("Runtime::close succeeds");
    assert!(!root_mgr.has_active_descendants().await);
}
