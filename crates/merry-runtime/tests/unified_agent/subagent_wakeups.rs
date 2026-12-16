use crate::unified_agent::{
    subagent_support::{child_factory, runtime_with_subagents, spawn_one, wait_one},
    support::{
        GatedTool, ProviderStep, ScriptedProvider, await_notified, close_session,
        extract_user_texts, model_name, query_tool_spec, run_text_turn, session_id,
        start_session_waiting, summary_contract, text_event, text_event_with_usage, tool_call,
        tool_calls_event, turn_req,
    },
};
use merry_core::{
    RuntimeEvent, RuntimeJournalPayload, SubagentActivityPhase, ToolCallResultStatus,
};
use merry_llm::{GenerationConfig, ModelName, ModelRetryPolicy, ReasoningEffort};
use merry_runtime::{
    Agent, AgentConfig, AgentLoopStatus, AgentModelSelection, AgentRunMessage, AgentSettingsUpdate,
    FINAL_OUTPUT_TOOL_NAME, FileSessionStore, RegisteredTool, Runtime, RuntimeError,
    SendSubagentMessageOptions, SendSubagentMessageOutcome, SubagentConfig, SubagentManager,
    SubagentStatusLabel, child_agent_config,
};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

#[tokio::test(flavor = "current_thread")]
async fn subagent_hot_wake_applies_settings_in_place_without_rebuilding_child() {
    let provider_v1 = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        text_event_with_usage("turn 1 on v1", 10, 5),
    )])]);
    let provider_v2 = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
        text_event_with_usage("turn 2 on v2", 12, 6),
    )])]);
    let build_count = Arc::new(AtomicUsize::new(0));
    let (p1, bc) = (provider_v1.clone(), Arc::clone(&build_count));
    let parent_id = session_id("hot-wake-settings-parent");
    let mgr = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        child_factory(move |input| {
            bc.fetch_add(1, Ordering::SeqCst);
            let rt = Runtime::builder(input.session_id)
                .model_provider(
                    Arc::new(p1.clone()),
                    ModelName::new("model-v1").expect("valid"),
                )
                .register_tool(RegisteredTool::read_only(
                    query_tool_spec("probe"),
                    Arc::new(GatedTool::new()),
                ))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }),
    );
    let parent_rt = Runtime::builder(parent_id)
        .model_provider(
            Arc::new(provider_v1),
            ModelName::new("model-v1").expect("valid"),
        )
        .subagent_manager(mgr.clone())
        .build()
        .expect("parent builds");
    let parent_agent = Agent::new(parent_rt, AgentConfig::default());

    let agent_id = spawn_one(&mgr, "Initial pass.", 4).await;
    let first = wait_one(&mgr, &agent_id, 2).await;
    assert_eq!(first.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(build_count.load(Ordering::SeqCst), 1);

    parent_agent
        .apply_settings(
            AgentSettingsUpdate::default()
                .with_primary_model(AgentModelSelection::new(
                    Arc::new(provider_v2.clone()),
                    ModelName::new("model-v2").expect("valid"),
                    ModelRetryPolicy::disabled(),
                ))
                .with_generation_config(
                    GenerationConfig::default()
                        .with_reasoning_effort(Some(ReasoningEffort::new("high").expect("valid"))),
                ),
        )
        .await
        .expect("parent apply_settings succeeds");

    let woke = mgr
        .send_message_with_options(
            &agent_id,
            "Second pass on v2.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake succeeds");
    assert_eq!(woke.outcome, SendSubagentMessageOutcome::Woken);

    let second = wait_one(&mgr, &agent_id, 2).await;
    assert_eq!(second.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        second.agents[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("turn 2 on v2")
    );
    assert_eq!(build_count.load(Ordering::SeqCst), 1);
    let v2_reqs = provider_v2.requests();
    assert_eq!(v2_reqs.len(), 1);
    assert_eq!(v2_reqs[0].model().as_str(), "model-v2");
    assert_eq!(
        v2_reqs[0]
            .generation()
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("high")
    );
    mgr.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn session_idle_subagent_wakeup_dispatches_follow_up_turn() {
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "sp-1",
            "spawn_subagents",
            json!({"tasks": [{"task": "quick child"}]}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("spawned child, going idle"))]),
        ProviderStep::Events(vec![Ok(text_event("handled child completion"))]),
    ]);
    let (runtime, _mgr) = runtime_with_subagents(
        "idle-subagent-wakeup",
        provider,
        SubagentConfig::default(),
        child_factory(|input| {
            let p = ScriptedProvider::text_steps(&["fast child result"]);
            Runtime::builder(input.session_id)
                .model_provider(Arc::new(p), model_name())
                .build()
                .map(|rt| Agent::new(rt, child_agent_config()))
        }),
    );
    let agent = Agent::new(runtime, AgentConfig::default());
    let (mut session, input, control) = start_session_waiting(&agent).await;
    input
        .submit("spawn background child")
        .await
        .expect("submit");

    let saw_handled = timeout(Duration::from_secs(3), async {
        while let Some(msg) = session.next_message().await.expect("msg") {
            if let AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. }) = msg
                && text == "handled child completion"
            {
                return true;
            }
        }
        false
    })
    .await
    .expect("session wakes on subagent completion");
    assert!(saw_handled);
    close_session(&mut session, &control).await;
}

#[tokio::test]
async fn session_ignores_stale_subagent_wakeup_after_wait_acknowledges_completion() {
    let provider = ScriptedProvider::new(Vec::new());
    let sid = session_id("stale-subagent-wakeup");
    let manager = SubagentManager::new(
        sid.clone(),
        SubagentConfig::default(),
        child_factory(|input| {
            Runtime::builder(input.session_id)
                .task_anchor(input.task_anchor)
                .build()
                .map(|rt| Agent::new(rt, child_agent_config()))
        }),
    );
    let agent_id = spawn_one(&manager, "Complete before session.", 1).await;
    let wait = wait_one(&manager, &agent_id, 1).await;
    assert!(wait.terminal);

    let runtime = Runtime::builder(sid)
        .model_provider(Arc::new(provider.clone()), model_name())
        .subagent_manager(manager)
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    let (mut events, _input, control) = start_session_waiting(&agent).await;

    let unexpected = timeout(Duration::from_millis(100), events.next_event()).await;
    assert!(unexpected.is_err());
    assert!(provider.requests().is_empty());
    control.close().await.expect("session closes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_after_turn_waits_for_background_subagent_without_dropping_notification() {
    for iter in 0..12 {
        let child_started = Arc::new(Notify::new());
        let child_release = Arc::new(Notify::new());
        let (cs, cr) = (Arc::clone(&child_started), Arc::clone(&child_release));
        let parent_provider = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "spawn-bg",
                "spawn_subagents",
                json!({ "wait": "none", "tasks": [{"task": "gated bg job"}] }),
            )]))]),
            ProviderStep::Events(vec![Ok(text_event("waiting for child"))]),
            ProviderStep::Events(vec![Ok(text_event("incorporated child notification"))]),
        ]);
        let (parent_rt, _mgr) = runtime_with_subagents(
            &format!("exit-bg-subagent-{iter}"),
            parent_provider.clone(),
            SubagentConfig::default(),
            child_factory(move |input| {
                let p = ScriptedProvider::gated_first(
                    Arc::clone(&cs),
                    Arc::clone(&cr),
                    "child finished right at boundary",
                    &[],
                );
                Runtime::builder(input.session_id)
                    .model_provider(Arc::new(p), model_name())
                    .build()
                    .map(|rt| Agent::new(rt, child_agent_config()))
            }),
        );
        let parent_agent = Agent::new(parent_rt, AgentConfig::default());
        let mut run = parent_agent
            .start_turn(turn_req("spawn background work"))
            .expect("turn starts");
        let mut released = false;
        while let Some(msg) = timeout(Duration::from_secs(5), run.next_message())
            .await
            .expect("turn must not hang")
            .expect("healthy stream")
        {
            if !released
                && matches!(
                    &msg,
                    AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                        if text.contains("waiting for child")
                )
            {
                released = true;
                child_release.notify_one();
            }
        }
        let result = run.result().await.expect("turn succeeds");
        assert_eq!(result.status(), &AgentLoopStatus::Completed);
        assert_eq!(
            result.final_output(),
            Some("incorporated child notification")
        );
        let reqs = parent_provider.requests();
        assert_eq!(reqs.len(), 3);
        assert!(
            extract_user_texts(&reqs[2])
                .iter()
                .any(|t| t.contains("<subagent-notification>"))
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn deferred_user_input_preempts_final_output_tool_until_processed() {
    let parent_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "premature-final",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "premature before user request"}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "real-final",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"summary": "handled deferred user request"}),
        )]))]),
    ]);
    let parent_id = session_id("deferred-final-output");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        child_factory(|input| {
            let p = ScriptedProvider::text_steps(&["background child ready"]);
            Runtime::builder(input.session_id)
                .model_provider(Arc::new(p), model_name())
                .build()
                .map(|rt| Agent::new(rt, child_agent_config()))
        }),
    );
    let parent_rt = Runtime::builder(parent_id)
        .model_provider(Arc::new(parent_provider.clone()), model_name())
        .subagent_manager(manager.clone())
        .build()
        .expect("parent runtime builds");
    let mut activity_rx = parent_rt.subscribe_subagent_activity();

    let child_id = spawn_one(&manager, "pre-turn child", 2).await;
    timeout(
        Duration::from_secs(2),
        activity_rx.wait_for(|snaps| {
            snaps
                .iter()
                .any(|s| s.subagent_id == child_id && s.phase == SubagentActivityPhase::Completed)
        }),
    )
    .await
    .expect("child completes")
    .expect("channel open");

    let agent = Agent::new(
        parent_rt,
        AgentConfig::default().with_final_output_contract(summary_contract()),
    );
    let result = run_text_turn(&agent, "ORIGINAL_DEFERRED_USER_REQUEST")
        .await
        .expect("turn succeeds");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(result.model_turns_run(), 2);
    assert!(
        result
            .final_output_json()
            .expect("json")
            .json()
            .contains("handled deferred user request")
    );
    let reqs = parent_provider.requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        extract_user_texts(&reqs[0])
            .iter()
            .any(|t| t.contains("<subagent-notification>"))
    );
    assert!(
        extract_user_texts(&reqs[1])
            .iter()
            .any(|t| t.contains("ORIGINAL_DEFERRED_USER_REQUEST"))
    );
    assert!(result.events().iter().any(|ev| {
        matches!(
            &ev.payload,
            RuntimeJournalPayload::ToolCallResolved { result }
                if result.call_id().as_str() == "premature-final"
                    && result.status() == ToolCallResultStatus::Failed
        )
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_message_during_draining_or_run_closed_wakes_without_losing_message() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());

    for iter in 0..8 {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let child_provider = ScriptedProvider::gated_first(
            Arc::clone(&started),
            Arc::clone(&release),
            "epoch 1 done",
            &["post-drain message processed"],
        );
        let cp = child_provider.clone();
        let parent_id = session_id(&format!("draining-race-parent-{iter}"));
        let manager = SubagentManager::new(
            parent_id.clone(),
            SubagentConfig::default(),
            child_factory(move |input| {
                let mut builder = Runtime::builder(input.session_id)
                    .model_provider(Arc::new(cp.clone()), model_name());
                if let Some(s) = input.session_store {
                    builder = builder.session_store(s);
                }
                Ok(Agent::new(builder.build()?, child_agent_config()))
            }),
        );
        let _parent_rt = Runtime::builder(parent_id)
            .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
            .session_store(store.clone())
            .subagent_manager(manager.clone())
            .build()
            .expect("parent builds");

        let agent_id = spawn_one(&manager, "finish and flush", 4).await;
        await_notified(&started, "child entered epoch 1 provider").await;
        let mut inspect = manager.inspect(&agent_id).await.expect("inspect exists");
        release.notify_one();

        let mut saw_assistant = false;
        while let Ok(Ok(ev)) = timeout(Duration::from_secs(2), inspect.events.recv()).await {
            if matches!(ev, RuntimeEvent::AssistantMessage { ref text, .. } if text.contains("epoch 1 done"))
            {
                saw_assistant = true;
                break;
            }
        }
        assert!(saw_assistant);

        let send_out = timeout(
            Duration::from_secs(5),
            manager.send_message_with_options(
                &agent_id,
                format!("FOLLOW_UP_ITER_{iter}"),
                SendSubagentMessageOptions::default(),
            ),
        )
        .await
        .expect("send must not hang")
        .expect("send ok");
        assert!(matches!(
            send_out.outcome,
            SendSubagentMessageOutcome::Accepted | SendSubagentMessageOutcome::Woken
        ));

        let waited = wait_one(&manager, &agent_id, 5).await;
        assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
        assert_eq!(
            waited.agents[0]
                .result
                .as_ref()
                .map(|r| r.conclusion.as_str()),
            Some("post-drain message processed")
        );
        assert!(child_provider.requests().iter().any(|r| {
            extract_user_texts(r)
                .iter()
                .any(|t| t.contains(&format!("FOLLOW_UP_ITER_{iter}")))
        }));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn wake_clears_stale_notification_and_rejects_control_only_input() {
    let ep2_started = Arc::new(Notify::new());
    let ep2_release = Arc::new(Notify::new());
    let child_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(text_event("EPOCH_1_RESULT"))]),
        ProviderStep::Gated {
            started: Arc::clone(&ep2_started),
            release: Arc::clone(&ep2_release),
            events: vec![Ok(text_event("EPOCH_2_RESULT"))],
        },
    ]);
    let cp = child_provider.clone();
    let parent_provider = ScriptedProvider::text_steps(&[
        "parent initial step",
        "parent received epoch 2 notification",
    ]);
    let parent_id = session_id("wake-stale-notif-parent");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        child_factory(move |input| {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(cp.clone()), model_name())
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }),
    );
    let parent_rt = Runtime::builder(parent_id)
        .model_provider(Arc::new(parent_provider.clone()), model_name())
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");
    let mut activity_rx = parent_rt.subscribe_subagent_activity();

    let agent_id = spawn_one(&manager, "run epoch 1", 4).await;
    timeout(
        Duration::from_secs(2),
        activity_rx.wait_for(|snaps| {
            snaps.iter().any(|s| {
                s.subagent_id == agent_id
                    && s.run_epoch == 1
                    && s.phase == SubagentActivityPhase::Completed
            })
        }),
    )
    .await
    .expect("epoch 1 completed")
    .expect("activity open");

    let err = manager
        .send_message_with_options(
            &agent_id,
            "\x07\0\x1b".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect_err("control-only input rejected");
    assert!(matches!(
        err,
        RuntimeError::InvalidSubagentSelection {
            operation: "send_subagent_message"
        }
    ));

    let wake = manager
        .send_message_with_options(
            &agent_id,
            "run epoch 2".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake succeeds");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);
    await_notified(&ep2_started, "epoch 2 started").await;

    let parent_agent = Agent::new(parent_rt, AgentConfig::default());
    let mut parent_run = parent_agent
        .start_turn(turn_req("PARENT_DIRECT_PROMPT"))
        .expect("parent turn starts");
    let mut released_ep2 = false;
    while let Some(msg) = timeout(Duration::from_secs(3), parent_run.next_message())
        .await
        .expect("parent turn must not hang")
        .expect("healthy stream")
    {
        if !released_ep2
            && matches!(
                &msg,
                AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                    if text.contains("parent initial step")
            )
        {
            released_ep2 = true;
            ep2_release.notify_one();
        }
    }
    let result = parent_run.result().await.expect("parent completes");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(
        result.final_output(),
        Some("parent received epoch 2 notification")
    );
    let reqs = parent_provider.requests();
    assert_eq!(reqs.len(), 2);
    let req1 = extract_user_texts(&reqs[0]).join("\n");
    assert!(req1.contains("PARENT_DIRECT_PROMPT") && !req1.contains("EPOCH_1_RESULT"));
    assert!(
        extract_user_texts(&reqs[1])
            .join("\n")
            .contains("EPOCH_2_RESULT")
    );
}
