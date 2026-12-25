use crate::unified_agent::{
    subagent_support::{child_factory, wait_one},
    support::{
        GatedTool, ProviderStep, ScriptedProvider, await_notified, extract_user_texts, model_name,
        session_id, text_event, tool_call, tool_calls_event,
    },
};
use merry_runtime::{
    Agent, PermissionActor, Runtime, SendSubagentMessageOptions, SendSubagentMessageOutcome,
    SubagentConfig, SubagentManager, SubagentMessageDelivery, SubagentStatusLabel,
    SubagentTaskSpec, child_agent_config, subagent_registered_tools,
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

struct ReacquireFixture {
    root_rt: Runtime,
    root_mgr: SubagentManager,
    a1_id: merry_core::SubagentId,
    d1_provider: ScriptedProvider,
    agent2_gate: GatedTool,
}

/// Builds a deterministic single-slot (`max_threads = 1`, `max_depth = 2`) fixture where:
/// 1. `agent-1` (depth 1) spawns `agent-1.1` (`wait = "none"`, FIFO #1), then replies text and
///    enters `wait_for_active_subagents` (yielding its 1 tree slot).
/// 2. `agent-2` (depth 1) is queued at FIFO #2 before `agent-1` yields, holding a `GatedTool`.
/// 3. `agent-1.1` runs and completes on the yielded slot -> `agent-2` immediately grabs the slot
///    and parks inside `agent2_gate.entered`.
/// 4. `agent-1` wakes from `tree_settle_rx` and parks inside
///    `wait_for_active_subagents::reacquire_tree_slot_or_stop` awaiting the sole slot held
///    by `agent-2`.
async fn build_blocked_in_reacquire_fixture(
    session_name: &str,
    d1_timeout_secs: Option<u64>,
) -> ReacquireFixture {
    let d1_turn2_release = Arc::new(Notify::new());
    let d1_turn2_entered = Arc::new(Notify::new());
    let gc_done_mgr: Arc<Mutex<Option<SubagentManager>>> = Arc::new(Mutex::new(None));
    let agent2_gate = GatedTool::new();

    let d1_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "d1-spawn-gc",
            "spawn_subagents",
            json!({ "tasks": [{ "task": "Run quick grandchild" }], "wait": "none" }),
        )]))]),
        ProviderStep::Gated {
            started: Arc::clone(&d1_turn2_entered),
            release: Arc::clone(&d1_turn2_release),
            events: vec![Ok(text_event("depth-1 waiting for grandchild"))],
        },
        ProviderStep::Events(vec![Ok(text_event("depth-1 ran redirected turn"))]),
        ProviderStep::Events(vec![Ok(text_event(
            "depth-1 absorbed preserved grandchild notification",
        ))]),
    ]);
    let d1_provider_for_factory = d1_provider.clone();
    let gc_provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(text_event(
        "grandchild completed",
    ))])]);
    let a2_provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "a2-hold",
            "a2_hold",
            json!({ "query": "hold sole slot" }),
        )]))]),
        ProviderStep::Events(vec![Ok(text_event("agent-2 released"))]),
    ]);

    let child_index = Arc::new(AtomicUsize::new(0));
    let child_index_clone = Arc::clone(&child_index);
    let a2_gate_clone = agent2_gate.clone();
    let gc_done_mgr_clone = Arc::clone(&gc_done_mgr);

    let root_id = session_id(session_name);
    let root_mgr = SubagentManager::new(
        root_id.clone(),
        SubagentConfig::new(1, 2).expect("max_threads=1, max_depth=2"),
        child_factory(move |input| {
            let idx = child_index_clone.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                let env = input.live_env.expect("live env");
                let gcp = gc_provider.clone();
                let d1_mgr = SubagentManager::runtime_controlled_in_tree(
                    input.session_id.clone(),
                    SubagentConfig::new(1, 2).expect("cfg"),
                    child_factory(move |gc_input| {
                        let rt = Runtime::builder(gc_input.session_id)
                            .model_provider(Arc::new(gcp.clone()), model_name())
                            .build()?;
                        Ok(Agent::new(rt, child_agent_config()))
                    }),
                    true,
                    1,
                    Arc::clone(&env.tree_slot_pool),
                    Arc::clone(&env.tree_settle_tx),
                )
                .with_owner_agent_id(input.agent_id.clone());
                *gc_done_mgr_clone.lock().expect("lock") = Some(d1_mgr.clone());
                let mut b = Runtime::builder(input.session_id)
                    .root_session_id(env.root_session_id)
                    .delegation_depth(1)
                    .permission_actor(PermissionActor::Subagent {
                        agent_id: input.agent_id.expect("aid"),
                        display_name: None,
                        role: Some("coder".to_owned()),
                    })
                    .model_provider(Arc::new(d1_provider_for_factory.clone()), model_name())
                    .subagent_manager(d1_mgr.clone());
                for tool in subagent_registered_tools(d1_mgr)? {
                    b = b.register_tool(tool);
                }
                Ok(Agent::new(b.build()?, child_agent_config()))
            } else {
                let rt = Runtime::builder(input.session_id)
                    .model_provider(Arc::new(a2_provider.clone()), model_name())
                    .register_tool(a2_gate_clone.registered("a2_hold"))
                    .build()?;
                Ok(Agent::new(rt, child_agent_config()))
            }
        }),
    );

    let root_rt = Runtime::builder(root_id)
        .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
        .subagent_manager(root_mgr.clone())
        .build()
        .expect("root builds");

    // 1. Spawn `agent-1` (`Running` on sole slot).
    let mut d1_spec = SubagentTaskSpec::new("Depth-1 lead", Some(4)).expect("task");
    if let Some(secs) = d1_timeout_secs {
        d1_spec = d1_spec.with_timeout_secs(Some(secs)).expect("timeout");
    }
    let a1_id = root_mgr
        .spawn(vec![d1_spec], None, CancellationToken::new())
        .await
        .expect("spawn a1")
        .spawned[0]
        .agent_id
        .clone();

    // Wait until `agent-1` has already spawned `agent-1.1` (FIFO #1) and reached gated Turn 2.
    await_notified(&d1_turn2_entered, "agent-1 entered gated turn 2").await;

    // 2. Spawn `agent-2` at FIFO #2 (Queued behind `agent-1.1`), then release `agent-1` Turn 2.
    let _a2_id = root_mgr
        .spawn(
            vec![SubagentTaskSpec::new("Sibling slot holder", Some(4)).expect("task")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn a2")
        .spawned[0]
        .agent_id
        .clone();
    tokio::task::yield_now().await;
    d1_turn2_release.notify_one();

    // 3. Wait until `agent-1.1` finished AND `agent-2` grabbed the sole slot inside `a2_hold`.
    await_notified(&agent2_gate.entered, "agent-2 holding sole tree slot").await;
    let d1_mgr = gc_done_mgr.lock().expect("lock").clone().expect("d1_mgr");
    timeout(Duration::from_secs(3), async {
        loop {
            let snap = d1_mgr.snapshot().await;
            if snap
                .first()
                .is_some_and(|s| s.status == SubagentStatusLabel::Completed)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("grandchild completed");
    // Yield so `agent-1` wakes from `tree_settle_rx` and parks inside `reacquire_tree_slot_or_stop`.
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }

    ReacquireFixture {
        root_rt,
        root_mgr,
        a1_id,
        d1_provider,
        agent2_gate,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn wait_for_active_subagents_reacquire_acks_redirect_interrupt_without_running_slotless() {
    let fixture = build_blocked_in_reacquire_fixture("reacquire-interrupt-root", None).await;
    assert_eq!(fixture.d1_provider.requests().len(), 2);

    // While `agent-2` still holds the sole tree slot, sending Interrupt (`redirect: Some(...)`)
    // MUST be acked immediately (not stalled on `command_receiver`), AND `agent-1` MUST NOT
    // start Turn 3 without holding a tree slot!
    let send_out = timeout(
        Duration::from_secs(2),
        fixture.root_mgr.send_message_with_options(
            &fixture.a1_id,
            "REDIRECT_AFTER_SLOT_REACQUIRE".to_owned(),
            SendSubagentMessageOptions {
                delivery: SubagentMessageDelivery::Interrupt,
                extra_model_turns: None,
            },
        ),
    )
    .await
    .expect("Interrupt delivery must not stall while child awaits tree slot reacquire")
    .expect("send_message ok");
    assert_eq!(send_out.outcome, SendSubagentMessageOutcome::Accepted);

    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        fixture.d1_provider.requests().len(),
        2,
        "redirected interrupt must wait for tree slot reacquire rather than violating max_threads=1"
    );

    // Releasing `agent-2` frees the sole slot -> `agent-1` reacquires it and runs the redirected step!
    fixture.agent2_gate.release.notify_one();
    let a1_done = wait_one(&fixture.root_mgr, &fixture.a1_id, 3).await;
    assert_eq!(a1_done.agents[0].status, SubagentStatusLabel::Completed);
    let reqs = fixture.d1_provider.requests();
    assert_eq!(reqs.len(), 4);
    assert!(
        extract_user_texts(&reqs[2])
            .iter()
            .any(|text| text.contains("REDIRECT_AFTER_SLOT_REACQUIRE")),
        "turn 3 must execute the redirected interrupt prompt after reacquiring tree slot"
    );
    assert!(
        extract_user_texts(&reqs[3])
            .iter()
            .any(|text| text.contains("<subagent-notification>")
                && text.contains("grandchild completed")),
        "turn 4 must still deliver the preserved unacknowledged grandchild notification"
    );

    fixture.root_rt.close().await.expect("root closes");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn wait_for_active_subagents_reacquire_honors_wait_timeout() {
    let fixture = build_blocked_in_reacquire_fixture("reacquire-wait-timeout-root", Some(10)).await;

    // Advance paused Tokio clock past `effective_wall_timeout` (30m floor when active_timeout=10s)
    // while `agent-2` STILL holds the sole tree slot: `reacquire_tree_slot_or_stop` must fire
    // `WaitTimeout` cleanly without ever needing the tree slot!
    tokio::time::advance(Duration::from_secs(31 * 60)).await;

    let a1_done = wait_one(&fixture.root_mgr, &fixture.a1_id, 5).await;
    assert_eq!(a1_done.agents[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(
        a1_done.agents[0].diagnostics.as_ref().map(|d| d.code()),
        Some("subagent_wait_timeout")
    );

    fixture.agent2_gate.release.notify_one();
    fixture.root_rt.close().await.expect("root closes");
}
