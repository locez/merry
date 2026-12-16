use crate::unified_agent::{
    subagent_support::{child_factory, runtime_with_subagents, spawn_slot_held_pair},
    support::{
        GatedTool, ProviderStep, ScriptedProvider, await_notified, extract_user_texts, model_name,
        read_tool_json, session_id, text_event, tool_call, tool_calls_event, turn_req,
    },
};
use merry_core::{RuntimeEvent, SubagentActivityPhase};
use merry_llm::ModelEvent;
use merry_runtime::{
    Agent, AgentConfig, AgentRunMessage, BeforeModelDecision, HookRegistry, Runtime,
    SendSubagentMessageOptions, SendSubagentMessageOutcome, SendSubagentMessageToolOutput,
    SubagentConfig, SubagentManager, SubagentMessageDelivery, SubagentStatusLabel,
    SubagentTaskSpec, WaitMode, child_agent_config,
};
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "current_thread")]
async fn subagent_interrupt_delivery_redirects_in_place_without_epoch_bump_or_terminal_event() {
    let gated = GatedTool::new();
    let child_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c-slow",
            "slow_probe",
            json!({"query": "old"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("redirected child answer"))]),
    ]);
    let built_runtime = Arc::new(Mutex::new(None));
    let (cp, g, br) = (
        child_provider.clone(),
        gated.clone(),
        Arc::clone(&built_runtime),
    );
    let parent_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "p-send",
            "send_subagent_message",
            json!({
                "agent_id": "agent-1",
                "message": "pivot immediately to task B",
                "delivery": "interrupt",
                "wait": true
            }),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("parent saw redirected child"))]),
    ]);
    let (parent_rt, manager) = runtime_with_subagents(
        "subagent-interrupt-parent",
        parent_provider,
        SubagentConfig::default(),
        child_factory(move |input| {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(cp.clone()), model_name())
                .register_tool(g.registered("slow_probe"))
                .build()?;
            *br.lock().expect("lock") = Some(rt.clone());
            Ok(Agent::new(rt, child_agent_config()))
        }),
    );
    let activity_rx = parent_rt.subscribe_subagent_activity();

    let spawned = manager
        .spawn(
            vec![SubagentTaskSpec::new("Run slow probe.", Some(6)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(spawned.spawned[0].agent_id.as_str(), "agent-1");
    await_notified(&gated.entered, "child entered slow tool").await;

    let parent_agent = Agent::new(parent_rt.clone(), AgentConfig::default());
    let mut parent_run = parent_agent
        .start_turn(turn_req("Redirect child."))
        .expect("parent turn starts");
    let mut terminal_events = Vec::new();
    while let Some(msg) = timeout(Duration::from_secs(2), parent_run.next_message())
        .await
        .expect("parent turn must not hang")
        .expect("healthy stream")
    {
        if let AgentRunMessage::Event(ev @ RuntimeEvent::SubagentCompleted { .. }) = msg {
            terminal_events.push(ev);
        }
    }
    assert_eq!(
        parent_run.result().await.expect("result").final_output(),
        Some("parent saw redirected child")
    );

    let parsed: SendSubagentMessageToolOutput = read_tool_json(&parent_rt, "p-send").await;
    assert_eq!(parsed.outcome, SendSubagentMessageOutcome::Accepted);
    assert_eq!(parsed.status, Some(SubagentStatusLabel::Completed));
    assert_eq!(
        parsed.wait_result.expect("wait_result").agents[0]
            .conclusion
            .as_deref(),
        Some("redirected child answer")
    );

    let snaps = activity_rx.borrow().clone();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].run_epoch, 1);
    assert_eq!(snaps[0].phase, SubagentActivityPhase::Completed);

    let child_rt = built_runtime.lock().expect("lock").clone().expect("built");
    assert!(child_rt.pending_tool_calls().await.is_empty());
    assert_eq!(terminal_events.len(), 1);
    let reqs = child_provider.requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        extract_user_texts(&reqs[1])
            .iter()
            .any(|t| t.contains("pivot immediately to task B"))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn subagent_steer_and_queue_honor_completed_vs_blocked_boundaries() {
    // Part A: Steer + Queue on a completing child.
    let gated = GatedTool::new();
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "c1",
            "work_tool",
            json!({"query": "step1"}),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("step 2 after steer"))]),
        ProviderStep::Events(vec![Ok(text_event("step 3 after queue"))]),
    ]);
    let (p, g) = (provider.clone(), gated.clone());
    let mgr = SubagentManager::new(
        session_id("steer-queue-parent"),
        SubagentConfig::default(),
        child_factory(move |input| {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(p.clone()), model_name())
                .register_tool(g.registered("work_tool"))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }),
    );
    let agent_id = mgr
        .spawn(
            vec![SubagentTaskSpec::new("Run work.", Some(6)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();
    await_notified(&gated.entered, "tool entered").await;

    for (delivery, text) in [
        (SubagentMessageDelivery::Steer, "steer note"),
        (SubagentMessageDelivery::Queue, "after-turn polish"),
    ] {
        let out = mgr
            .send_message_with_options(
                &agent_id,
                text.to_owned(),
                SendSubagentMessageOptions {
                    delivery,
                    extra_model_turns: None,
                },
            )
            .await
            .expect("sent");
        assert_eq!(out.outcome, SendSubagentMessageOutcome::Accepted);
    }
    gated.release.notify_one();

    let waited = mgr
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(2)),
        )
        .await
        .expect("wait");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        waited.agents[0]
            .result
            .as_ref()
            .map(|r| r.conclusion.as_str()),
        Some("step 3 after queue")
    );
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        extract_user_texts(&reqs[1])
            .iter()
            .any(|t| t.contains("steer note"))
    );
    assert!(
        extract_user_texts(&reqs[2])
            .iter()
            .any(|t| t.contains("after-turn polish"))
    );

    // Part B: Queue is NOT consumed when child hits Blocked(MaxModelTurnsReached).
    let (s1_started, s1_release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let blocked_provider = ScriptedProvider::new(vec![
        ProviderStep::Gated {
            started: Arc::clone(&s1_started),
            release: Arc::clone(&s1_release),
            events: vec![Ok(tool_calls_event(vec![tool_call(
                "b1",
                "work_tool",
                json!({"query": "hit-cap"}),
            )]))],
        },
        ProviderStep::Events(vec![Ok(text_event("must not run while blocked"))]),
    ]);
    let bp = blocked_provider.clone();
    let mgr_b = SubagentManager::new(
        session_id("queue-blocked-parent"),
        SubagentConfig::default(),
        child_factory(move |input| {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(bp.clone()), model_name())
                .register_tool(GatedTool::new().registered("work_tool"))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        }),
    );
    let id_b = mgr_b
        .spawn(
            vec![SubagentTaskSpec::new("Hit 1-turn budget.", Some(1)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();
    await_notified(&s1_started, "step 1 started").await;
    mgr_b
        .send_message_with_options(
            &id_b,
            "queued for after-turn only".to_owned(),
            SendSubagentMessageOptions {
                delivery: SubagentMessageDelivery::Queue,
                extra_model_turns: None,
            },
        )
        .await
        .expect("queue accepted");
    s1_release.notify_one();

    let blocked = mgr_b
        .wait(&[id_b], WaitMode::All, Some(Duration::from_secs(2)))
        .await
        .expect("wait");
    assert_eq!(blocked.agents[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(blocked_provider.requests().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn buffered_messages_and_high_volume_text_deltas_do_not_deadlock() {
    let mut delta_events: Vec<Result<ModelEvent, merry_llm::ModelError>> = (0..48)
        .map(|i| {
            Ok(ModelEvent::OutputTextDelta {
                delta: format!("chunk-{i} "),
            })
        })
        .collect();
    delta_events.push(Ok(tool_calls_event(vec![tool_call(
        "c2-tool",
        "hold_tool",
        json!({"query": "step1"}),
    )])));
    let child2_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(delta_events),
        ProviderStep::Events(vec![Ok(text_event("child 2 handled steers"))]),
        ProviderStep::Events(vec![Ok(text_event("child 2 handled queues"))]),
    ]);
    let child2_tool = GatedTool::new();
    let (p2, t2) = (child2_provider.clone(), child2_tool.clone());
    let (manager, slot_tool, c1, c2) = spawn_slot_held_pair(
        "buffered-deltas-no-deadlock",
        ("burst deltas with buffered msgs", 6),
        move |input| {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(p2.clone()), model_name())
                .register_tool(t2.registered("hold_tool"))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        },
    )
    .await;

    for (delivery, text) in [
        (SubagentMessageDelivery::Steer, "STEER_FIRST"),
        (SubagentMessageDelivery::Queue, "QUEUE_FIRST"),
        (SubagentMessageDelivery::Steer, "STEER_SECOND"),
        (SubagentMessageDelivery::Queue, "QUEUE_SECOND"),
    ] {
        let out = manager
            .send_message_with_options(
                &c2,
                text.to_owned(),
                SendSubagentMessageOptions {
                    delivery,
                    extra_model_turns: None,
                },
            )
            .await
            .expect("buffer message");
        assert_eq!(out.outcome, SendSubagentMessageOutcome::Accepted);
    }

    slot_tool.release.notify_one();
    await_notified(
        &child2_tool.entered,
        "child 2 emitted 48 deltas + entered tool",
    )
    .await;
    child2_tool.release.notify_one();

    let waited = timeout(
        Duration::from_secs(2),
        manager.wait(
            &[c1, c2.clone()],
            WaitMode::All,
            Some(Duration::from_secs(2)),
        ),
    )
    .await
    .expect("both complete")
    .expect("wait ok");
    let c2_status = waited.agents.iter().find(|a| a.agent_id == c2).expect("c2");
    assert_eq!(c2_status.status, SubagentStatusLabel::Completed);

    let reqs = child2_provider.requests();
    assert_eq!(reqs.len(), 3);
    let step2 = extract_user_texts(&reqs[1]).join("\n");
    assert!(step2.find("STEER_FIRST").expect("s1") < step2.find("STEER_SECOND").expect("s2"));
    let step3 = extract_user_texts(&reqs[2]).join("\n");
    assert!(step3.find("QUEUE_FIRST").expect("q1") < step3.find("QUEUE_SECOND").expect("q2"));
}

async fn assert_fast_turn_prebuffered_messages_all_delivered(label: &str) {
    let child2_provider = ScriptedProvider::text_steps(&[
        "fast step 1",
        "fast step 2",
        "fast step 3",
        "fast step 4 final",
    ]);
    let p2 = child2_provider.clone();
    let (manager, slot_tool, c1, c2) =
        spawn_slot_held_pair(label, ("fast pure text child", 8), move |input| {
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(p2.clone()), model_name())
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        })
        .await;

    for (delivery, msg) in [
        (SubagentMessageDelivery::Steer, "FAST_STEER_ONE"),
        (SubagentMessageDelivery::Queue, "FAST_QUEUE_ONE"),
        (SubagentMessageDelivery::Queue, "FAST_QUEUE_TWO"),
    ] {
        let out = manager
            .send_message_with_options(
                &c2,
                msg.to_owned(),
                SendSubagentMessageOptions {
                    delivery,
                    extra_model_turns: None,
                },
            )
            .await
            .expect("buffer ok");
        assert_eq!(out.outcome, SendSubagentMessageOutcome::Accepted);
    }

    slot_tool.release.notify_one();
    let waited = timeout(
        Duration::from_secs(3),
        manager.wait(
            &[c1, c2.clone()],
            WaitMode::All,
            Some(Duration::from_secs(3)),
        ),
    )
    .await
    .expect("wait completes")
    .expect("wait ok");
    let c2_view = waited.agents.iter().find(|a| a.agent_id == c2).expect("c2");
    assert_eq!(c2_view.status, SubagentStatusLabel::Completed);

    let all_text = child2_provider
        .requests()
        .iter()
        .flat_map(extract_user_texts)
        .collect::<Vec<_>>()
        .join("\n");
    for expected in ["FAST_STEER_ONE", "FAST_QUEUE_ONE", "FAST_QUEUE_TWO"] {
        assert!(all_text.contains(expected), "{label} dropped `{expected}`");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn fast_turn_prebuffered_messages_never_dropped_current_thread() {
    assert_fast_turn_prebuffered_messages_all_delivered("fast-buf-ct").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_turn_prebuffered_messages_never_dropped_multi_thread() {
    assert_fast_turn_prebuffered_messages_all_delivered("fast-buf-mt").await;
}

#[tokio::test]
async fn segment2_continuation_wakes_concurrent_message_immediately() {
    let seg1_stopped = Arc::new(Notify::new());
    let seg2_started = Arc::new(Notify::new());
    let seg2_release = Arc::new(Notify::new());
    let c2_provider = ScriptedProvider::gated_first(
        Arc::clone(&seg2_started),
        Arc::clone(&seg2_release),
        "SEG2_DONE",
        &["SEG2_SAW_CONCURRENT", "SEG2_EXTRA"],
    );
    let (s1s, p2) = (Arc::clone(&seg1_stopped), c2_provider.clone());
    let (mgr, slot_tool, c1, c2) = spawn_slot_held_pair(
        "seg2-wakeup-parent",
        ("multi-segment child", 8),
        move |input| {
            let calls = Arc::new(AtomicUsize::new(0));
            let s1s = Arc::clone(&s1s);
            let hooks = HookRegistry::new().before_model_step(move |_| {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                let s1s = Arc::clone(&s1s);
                async move {
                    if call == 0 {
                        s1s.notify_one();
                        BeforeModelDecision::stop_turn("end segment 1", None)
                    } else {
                        BeforeModelDecision::continue_normally()
                    }
                }
            });
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(p2.clone()), model_name())
                .hooks(Arc::new(hooks))
                .build()?;
            Ok(Agent::new(rt, child_agent_config()))
        },
    )
    .await;

    let queue_opts = || SendSubagentMessageOptions {
        delivery: SubagentMessageDelivery::Queue,
        extra_model_turns: None,
    };
    for msg in ["SEG2_PROMPT_1", "SEG2_PROMPT_2"] {
        mgr.send_message_with_options(&c2, msg.to_owned(), queue_opts())
            .await
            .expect("buffer seg2 prompt");
    }

    slot_tool.release.notify_one();
    await_notified(&seg1_stopped, "c2 ended segment 1").await;

    let send_out = timeout(
        Duration::from_secs(2),
        mgr.send_message_with_options(&c2, "CONCURRENT_FOR_SEG2".to_owned(), queue_opts()),
    )
    .await
    .expect("send during segment switch must not stall")
    .expect("send ok");
    assert_eq!(send_out.outcome, SendSubagentMessageOutcome::Accepted);

    await_notified(&seg2_started, "c2 entered segment 2").await;
    seg2_release.notify_one();

    let waited = timeout(
        Duration::from_secs(3),
        mgr.wait(&[c1, c2], WaitMode::All, Some(Duration::from_secs(3))),
    )
    .await
    .expect("all complete")
    .expect("wait ok");
    assert!(
        waited
            .agents
            .iter()
            .all(|a| a.status == SubagentStatusLabel::Completed)
    );
    let requests = c2_provider.requests();
    assert!(requests.len() >= 2);
    assert!(
        extract_user_texts(&requests[0])
            .join("\n")
            .contains("SEG2_PROMPT_")
    );
    let all_text = requests
        .iter()
        .flat_map(extract_user_texts)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("CONCURRENT_FOR_SEG2"));
}
