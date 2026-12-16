use crate::unified_agent::{
    subagent_support::{
        BlockedFirstBuildFactory, child_factory, spawn_one, spawn_three_level_hierarchy,
        start_blocked_cold_wake, wait_one,
    },
    support::{
        FailingInfraTool, FakeApplyPatchTool, GatedTool, ProviderStep, ScriptedProvider,
        StuckBeforeModelHook, await_notified, extract_user_texts, model_name, query_tool_spec,
        session_id, text_event, tool_call, tool_calls_event, tool_calls_event_with_usage,
    },
};
use merry_core::ModelUsage;
use merry_runtime::{
    Agent, AgentConfig, FileSessionStore, LoadedSession, RegisteredTool, Runtime,
    SendSubagentMessageOptions, SendSubagentMessageOutcome, SubagentConfig, SubagentManager,
    SubagentStatusLabel, SubagentTaskSpec, ToolFailurePolicy, WaitMode, child_agent_config,
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

/// Multi-threaded test: `SubagentManager::cancel()` flushes child journal BEFORE returning,
/// preserves `turns_used`, `tool_calls`, `changed_paths`, and `ModelUsage`, and an immediate
/// hot-wake succeeds without permit/lock collision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_flushes_child_journal_preserves_stats_usage_and_hot_wake_does_not_collide() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let gated = GatedTool::new();
    let child_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event_with_usage(
            vec![tool_call("c-patch", "apply_patch", json!({}))],
            Some(ModelUsage::new(120, 40)),
        ))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c-step2",
            "slow_tool",
            json!({"query": "wait here"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("hot wake succeeded after cancel"))]),
    ]);
    let child_session_id = Arc::new(Mutex::new(None));
    let (cp, g, csid) = (child_provider, gated.clone(), Arc::clone(&child_session_id));
    let parent_id = session_id("cancel-flush-parent");
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        child_factory(move |input| {
            *csid.lock().expect("lock") = Some(input.session_id.clone());
            let mut builder = Runtime::builder(input.session_id)
                .model_provider(Arc::new(cp.clone()), model_name())
                .register_tool(FakeApplyPatchTool::registered("src/edited.rs"))
                .register_tool(g.registered("slow_tool"));
            if let Some(child_store) = input.session_store {
                builder = builder.session_store(child_store);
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

    let agent_id = spawn_one(&manager, "patch then stall", 6).await;
    await_notified(&gated.entered, "child reached step 2 slow tool").await;

    let cancelled = timeout(
        Duration::from_secs(5),
        manager.cancel(std::slice::from_ref(&agent_id)),
    )
    .await
    .expect("cancel completes")
    .expect("cancel ok");
    let view = &cancelled.agents[0];
    assert_eq!(view.status, SubagentStatusLabel::Cancelled);
    assert!(view.turns_used >= 2);
    assert!(view.tool_calls >= 1);
    assert_eq!(view.changed_paths, vec!["src/edited.rs".to_owned()]);
    assert_eq!(view.usage, Some(ModelUsage::new(120, 40)));

    let saved_child_id = child_session_id
        .lock()
        .expect("lock")
        .clone()
        .expect("child session id recorded");
    let child_store = store.subagents_store(&session_id("cancel-flush-parent"));
    let loaded = LoadedSession::load(&child_store, &saved_child_id)
        .await
        .expect("child journal already flushed on disk");
    let check_rt = Runtime::builder(saved_child_id)
        .with_loaded_session(loaded)
        .build()
        .expect("reloaded child builds");
    assert!(
        !check_rt
            .session_transcript()
            .await
            .expect("transcript")
            .is_empty()
    );

    let wake = manager
        .send_message_with_options(
            &agent_id,
            "continue after cancel".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake succeeds");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);

    let waited = wait_one(&manager, &agent_id, 5).await;
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        waited.agents[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("hot wake succeeded after cancel")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn child_producer_failure_preserves_real_error_in_diagnostics() {
    let manager = SubagentManager::new(
        session_id("error-preserve-parent"),
        SubagentConfig::default(),
        child_factory(|input| {
            let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
                tool_calls_event(vec![tool_call(
                    "boom-call",
                    "fatal_infra",
                    json!({"query": "crash"}),
                )]),
            )])]);
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(provider), model_name())
                .register_tool(RegisteredTool::read_only(
                    query_tool_spec("fatal_infra"),
                    Arc::new(FailingInfraTool::with_message(
                        "unique_storage_corruption_error",
                    )),
                ))
                .build()?;
            Ok(Agent::new(
                rt,
                AgentConfig::default()
                    .with_tool_failure_policy(ToolFailurePolicy::AbortOnInfrastructure),
            ))
        }),
    );
    let agent_id = spawn_one(&manager, "trigger producer error", 4).await;
    let waited = wait_one(&manager, &agent_id, 2).await;
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Failed);
    let diag = waited.agents[0].diagnostics.as_ref().expect("diagnostics");
    assert_eq!(diag.code(), "subagent_stream_error");
    assert!(diag.message().contains("unique_storage_corruption_error"));
    assert!(!diag.message().contains("agent run is closed"));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn cancel_stuck_child_converges_within_cancel_grace() {
    let entered = Arc::new(Notify::new());
    let en = Arc::clone(&entered);
    let manager = SubagentManager::new(
        session_id("stuck-cancel-parent"),
        SubagentConfig::default(),
        child_factory(move |input| {
            let rt = Runtime::builder(input.session_id)
                .model_provider(
                    Arc::new(ScriptedProvider::text_steps(&["never reached"])),
                    model_name(),
                )
                .hooks(Arc::new(StuckBeforeModelHook::always(Arc::clone(&en))))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }),
    );
    let agent_id = spawn_one(&manager, "hang inside hook", 4).await;
    entered.notified().await;
    tokio::task::yield_now().await;

    let start = tokio::time::Instant::now();
    let cancelled = manager
        .cancel(&[agent_id])
        .await
        .expect("cancel converges within grace");
    let elapsed = start.elapsed();

    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);
    let diag = cancelled.agents[0]
        .diagnostics
        .as_ref()
        .expect("diagnostic");
    assert_eq!(diag.code(), "subagent_cancelled");
    assert!(diag.message().contains("timed out"));
    assert!(elapsed >= Duration::from_secs(5) && elapsed < Duration::from_secs(6));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_epoch1_pre_start_cleanup_never_kills_epoch2() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());

    for epoch1_returns_err in [true, false] {
        let (ep1_entered_tx, ep1_entered_rx) = std::sync::mpsc::channel();
        let (ep1_release_tx, ep1_release_rx) = std::sync::mpsc::channel();
        let ep2_tool = GatedTool::new();
        let ep2_provider = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "ep2-work",
                "ep2_tool",
                json!({"query": "stay alive"}),
            )]))]),
            ProviderStep::Events(vec![Ok(text_event("epoch 2 survived stale cleanup"))]),
        ]);
        let (p2, t2) = (ep2_provider, ep2_tool.clone());
        let parent_id = session_id(&format!("stale-epoch1-parent-{epoch1_returns_err}"));
        let manager = SubagentManager::new(
            parent_id.clone(),
            SubagentConfig::default(),
            Arc::new(BlockedFirstBuildFactory::new(
                ep1_entered_tx,
                ep1_release_rx,
                epoch1_returns_err.then_some("late epoch 1 factory failure"),
                move |input| {
                    let rt = Runtime::builder(input.session_id)
                        .model_provider(Arc::new(p2.clone()), model_name())
                        .register_tool(t2.registered("ep2_tool"))
                        .build()?;
                    Ok(Agent::new(rt, child_agent_config()))
                },
            )),
        );
        let _parent_rt = Runtime::builder(parent_id)
            .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
            .session_store(store.clone())
            .subagent_manager(manager.clone())
            .build()
            .expect("parent builds");

        let spawn_mgr = manager.clone();
        let spawn_task = tokio::spawn(async move {
            spawn_mgr
                .spawn(
                    vec![SubagentTaskSpec::new("slow epoch 1 build", Some(4)).expect("spec")],
                    None,
                    CancellationToken::new(),
                )
                .await
        });
        tokio::task::spawn_blocking(move || {
            ep1_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("epoch 1 entered factory");
        })
        .await
        .expect("join");

        let agent_id = manager
            .snapshot()
            .await
            .into_iter()
            .next()
            .expect("agent registered")
            .agent_id;
        let cancelled = manager
            .cancel(std::slice::from_ref(&agent_id))
            .await
            .expect("cancel epoch 1");
        assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);

        let wake = manager
            .send_message_with_options(
                &agent_id,
                "start epoch 2 now".to_owned(),
                SendSubagentMessageOptions::default(),
            )
            .await
            .expect("cold wake epoch 2");
        assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);
        await_notified(&ep2_tool.entered, "epoch 2 entered gated tool").await;

        let _ = ep1_release_tx.send(());
        timeout(Duration::from_secs(2), spawn_task)
            .await
            .expect("spawn_task finishes")
            .expect("join")
            .expect("spawn ok");

        let mid = manager
            .snapshot()
            .await
            .into_iter()
            .find(|a| a.agent_id == agent_id)
            .expect("agent exists");
        assert_eq!(mid.status, SubagentStatusLabel::Running);

        ep2_tool.release.notify_one();
        let waited = wait_one(&manager, &agent_id, 2).await;
        assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
        assert_eq!(
            waited.agents[0]
                .result
                .as_ref()
                .map(|r| r.conclusion.as_str()),
            Some("epoch 2 survived stale cleanup")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cascade_cancel_allows_immediate_hot_wake_and_acknowledges() {
    let grand_tool = GatedTool::new();
    let grand_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "gc-hold",
            "gc_tool",
            json!({"query": "wait"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("grandchild hot woke cleanly"))]),
    ]);
    let (gp, gt) = (grand_provider, grand_tool.clone());
    let (root_mgr, grand_mgr, _mid_sid, child_id, gc_id) = spawn_three_level_hierarchy(
        "cascade-hot-wake-root",
        None,
        child_factory(move |input| {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(gp.clone()), model_name())
                .register_tool(gt.registered("gc_tool"))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }),
        &grand_tool,
    )
    .await;

    let cancelled = timeout(Duration::from_secs(5), root_mgr.cancel(&[child_id]))
        .await
        .expect("root cancel completes")
        .expect("root cancel ok");
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);

    let default_wait = grand_mgr
        .wait_default(WaitMode::All, Some(Duration::from_secs(1)))
        .await
        .expect("wait_default ok");
    assert!(default_wait.agents.is_empty());

    let wake = grand_mgr
        .send_message_with_options(
            &gc_id,
            "resume grandchild immediately".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("grandchild hot wake");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);
    let waited = wait_one(&grand_mgr, &gc_id, 3).await;
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        waited.agents[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("grandchild hot woke cleanly")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cascade_cancel_preserves_persisted_turns_tools_and_changed_paths() {
    let temp = tempfile::tempdir().expect("tempdir");
    let middle_store = FileSessionStore::new(temp.path());
    let grand_tool = GatedTool::new();
    let grand_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "gc-patch",
            "apply_patch",
            json!({}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "gc-hold",
            "gc_tool",
            json!({"query": "wait"}),
        )]))]),
    ]);
    let (gp, gt) = (grand_provider, grand_tool.clone());
    let (root_mgr, _grand_mgr, middle_sid, child_id, gc_id) = spawn_three_level_hierarchy(
        "cascade-persist-root",
        Some(middle_store.clone()),
        child_factory(move |input| {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(gp.clone()), model_name())
                .register_tool(FakeApplyPatchTool::registered("src/lib.rs"))
                .register_tool(gt.registered("gc_tool"))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }),
        &grand_tool,
    )
    .await;

    let cancelled = timeout(Duration::from_secs(5), root_mgr.cancel(&[child_id]))
        .await
        .expect("cancel completes")
        .expect("cancel ok");
    assert_eq!(cancelled.agents[0].status, SubagentStatusLabel::Cancelled);

    let loaded = LoadedSession::load(&middle_store, &middle_sid)
        .await
        .expect("middle session persisted on disk");
    let restored_mgr = SubagentManager::new(
        middle_sid.clone(),
        SubagentConfig::default(),
        child_factory(|input| {
            Runtime::builder(input.session_id)
                .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
                .build()
                .map(|rt| Agent::new(rt, child_agent_config()))
        }),
    );
    let _restored_rt = Runtime::builder(middle_sid)
        .with_loaded_session(loaded)
        .subagent_manager(restored_mgr.clone())
        .build()
        .expect("restored runtime builds");
    let persisted_gc = restored_mgr
        .snapshot()
        .await
        .into_iter()
        .find(|a| a.agent_id == gc_id)
        .expect("grandchild restored");
    assert_eq!(persisted_gc.status, SubagentStatusLabel::Cancelled);
    assert!(persisted_gc.turns_used >= 2);
    assert!(persisted_gc.tool_calls >= 1);
    assert_eq!(persisted_gc.changed_paths, vec!["src/lib.rs".to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_wake_rollback_clears_buffer_and_wakes_concurrent_wait() {
    let temp = tempfile::tempdir().expect("tempdir");
    let wake_provider = ScriptedProvider::text_steps(&["clean second wake"]);
    let wp = wake_provider.clone();
    let (manager, _parent_rt, agent_id, wake_task, release_tx) = start_blocked_cold_wake(
        "cold-wake-rollback-parent",
        SubagentConfig::default(),
        FileSessionStore::new(temp.path()),
        "synthetic cold-wake build error",
        move |input| {
            Runtime::builder(input.session_id)
                .model_provider(Arc::new(wp.clone()), model_name())
                .build()
                .map(|rt| Agent::new(rt, child_agent_config()))
        },
    )
    .await;

    let buffered = manager
        .send_message_with_options(
            &agent_id,
            "STALE_BUFFERED_ON_FAILED_WAKE".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("buffer accepted");
    assert_eq!(buffered.outcome, SendSubagentMessageOutcome::Accepted);

    let (wait_mgr, wait_id) = (manager.clone(), agent_id.clone());
    let wait_task = tokio::spawn(async move {
        wait_mgr
            .wait(&[wait_id], WaitMode::All, Some(Duration::from_secs(5)))
            .await
    });
    tokio::task::yield_now().await;

    let _ = release_tx.send(());
    assert!(wake_task.await.expect("wake joins").is_err());
    let wait_out = timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("concurrent wait wakes immediately")
        .expect("join")
        .expect("wait ok");
    assert_eq!(wait_out.agents[0].status, SubagentStatusLabel::Cancelled);

    let wake2 = manager
        .send_message_with_options(
            &agent_id,
            "CLEAN_SECOND_WAKE_PROMPT".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("second wake ok");
    assert_eq!(wake2.outcome, SendSubagentMessageOutcome::Woken);
    let final_wait = wait_one(&manager, &agent_id, 2).await;
    assert_eq!(final_wait.agents[0].status, SubagentStatusLabel::Completed);
    let all_text = wake_provider
        .requests()
        .iter()
        .flat_map(extract_user_texts)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("CLEAN_SECOND_WAKE_PROMPT"));
    assert!(!all_text.contains("STALE_BUFFERED_ON_FAILED_WAKE"));
}

#[tokio::test]
async fn cold_wake_rollback_starts_queued_sibling_under_single_thread_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (manager, _parent_rt, _agent1, wake_task, release_tx) = start_blocked_cold_wake(
        "cold-wake-slot-parent",
        SubagentConfig::new(1, 1).expect("max_threads = 1"),
        FileSessionStore::new(temp.path()),
        "failed cold wake",
        |input| {
            let p = ScriptedProvider::text_steps(&["queued sibling ran after rollback"]);
            Runtime::builder(input.session_id)
                .model_provider(Arc::new(p), model_name())
                .build()
                .map(|rt| Agent::new(rt, child_agent_config()))
        },
    )
    .await;

    let agent2 = spawn_one(&manager, "queued sibling", 4).await;
    assert_eq!(
        manager
            .snapshot()
            .await
            .into_iter()
            .find(|a| a.agent_id == agent2)
            .expect("agent2")
            .status,
        SubagentStatusLabel::Queued
    );

    let _ = release_tx.send(());
    assert!(wake_task.await.expect("wake joins").is_err());
    let sibling_out = wait_one(&manager, &agent2, 2).await;
    assert_eq!(sibling_out.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        sibling_out.agents[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("queued sibling ran after rollback")
    );
}
