use crate::unified_agent::{
    subagent_support::child_factory,
    support::{
        ProviderStep, ScriptedProvider, await_notified, close_session, drain_until_waiting,
        extract_user_texts, model_name, session_id, simple_agent, start_session_waiting,
        text_event_with_usage,
    },
};
use merry_core::{AgentRunState, ContextWindowSource, RuntimeEvent};
use merry_llm::{GenerationConfig, ModelInputItem, ModelName, ModelRetryPolicy, ReasoningEffort};
use merry_runtime::{
    Agent, AgentConfig, AgentModelSelection, AgentSettingsUpdate, AgentSubagentSettings,
    CatalogContextWindowHint, CitationCompactionPolicy, CompactionConfig, EphemeralContextScope,
    EphemeralTurnContext, InputDelivery, InterruptReason, PromptBlock, Runtime, SubagentConfig,
    SubagentManager, child_agent_config, subagent_registered_tools,
};
use std::{num::NonZeroU64, sync::Arc, time::Duration};
use tokio::{sync::Notify, time::timeout};

#[tokio::test]
async fn submit_while_waiting_starts_turn_immediately() {
    let provider = ScriptedProvider::text_steps(&["done"]);
    let agent = simple_agent("submit-waiting", provider.clone());
    let (mut stream, input, _control) = start_session_waiting(&agent).await;

    let item = input.submit("later").await.expect("input queued");
    assert_eq!(item.text(), "later");

    let mut saw_accepted = false;
    while let Some(event) = stream.next_event().await.expect("stream error") {
        if let RuntimeEvent::QueuedInputAccepted { inputs } = event {
            assert_eq!(inputs.len(), 1);
            assert_eq!(inputs[0].text, "later");
            saw_accepted = true;
            break;
        }
    }
    assert!(saw_accepted);
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn pending_burst_before_boundary_becomes_two_user_messages_in_one_request() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = ScriptedProvider::gated_first(
        Arc::clone(&started),
        Arc::clone(&release),
        "first done",
        &["done"],
    );
    let agent = simple_agent("pending-burst", provider.clone());
    let (mut stream, input, _control) = start_session_waiting(&agent).await;

    input.submit("initial").await.expect("initial queued");
    await_notified(&started, "first provider step starts").await;

    let (first, second) = timeout(Duration::from_millis(200), async {
        tokio::join!(input.submit("first"), input.submit("second"))
    })
    .await
    .expect("running step accepts pending input");
    let (first, second) = (first.expect("first"), second.expect("second"));
    release.notify_one();

    let mut saw_two = false;
    while let Some(event) = stream.next_event().await.expect("stream error") {
        if let RuntimeEvent::QueuedInputAccepted { inputs } = event
            && inputs.iter().map(|i| i.text.as_str()).collect::<Vec<_>>()
                == vec![first.text(), second.text()]
        {
            saw_two = true;
            break;
        }
    }
    assert!(saw_two);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(extract_user_texts(&requests[1]).ends_with(&["first".to_owned(), "second".to_owned()]));
}

#[tokio::test]
async fn pausing_for_edit_blocks_auto_dispatch_until_resumed_then_flushes_all_together() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = ScriptedProvider::gated_first(
        Arc::clone(&started),
        Arc::clone(&release),
        "first done",
        &["done"],
    );
    let agent = simple_agent("pause-for-edit", provider.clone());
    let (mut stream, input, _control) = start_session_waiting(&agent).await;

    input.submit("initial").await.expect("initial queued");
    await_notified(&started, "first step starts").await;

    let first = input.submit("draft one").await.expect("first queued");
    input.submit("draft two").await.expect("second queued");
    input.set_paused(true).await.expect("pause succeeds");
    release.notify_one();

    let mut reached_waiting = false;
    while let Some(event) = stream.next_event().await.expect("stream error") {
        if let RuntimeEvent::QueuedInputAccepted { ref inputs } = event
            && inputs.iter().any(|i| i.text != "initial")
        {
            panic!("paused pending items must not auto-dispatch: {inputs:?}");
        }
        if matches!(
            event,
            RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput
            }
        ) {
            reached_waiting = true;
            break;
        }
    }
    assert!(reached_waiting);
    assert_eq!(provider.requests().len(), 1);

    input
        .update_by_id(first.id(), "edited one")
        .await
        .expect("pending edit succeeds");
    input.set_paused(false).await.expect("resume succeeds");

    let mut saw_burst = false;
    while let Some(event) = stream.next_event().await.expect("stream error") {
        if let RuntimeEvent::QueuedInputAccepted { inputs } = event {
            assert_eq!(
                inputs.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(),
                vec!["edited one", "draft two"]
            );
            saw_burst = true;
            break;
        }
    }
    assert!(saw_burst);
}

#[tokio::test]
async fn input_handle_updates_removes_and_reorders_pending_after_turn_items() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = ScriptedProvider::gated_first(
        Arc::clone(&started),
        Arc::clone(&release),
        "first done",
        &["done"],
    );
    let agent = simple_agent("edit-queue", provider);
    let (mut stream, input, _control) = start_session_waiting(&agent).await;

    input.submit("initial").await.expect("initial queued");
    await_notified(&started, "first step starts").await;

    let first = input.queue("first").await.expect("first queued");
    let second = input.queue("second").await.expect("second queued");
    assert_eq!(first.delivery(), InputDelivery::AfterTurn);
    assert_eq!(second.delivery(), InputDelivery::AfterTurn);

    input
        .update_by_id(first.id(), "updated")
        .await
        .expect("pending input updates");
    let mut snapshot = input.snapshot().await.expect("snapshot");
    snapshot.items.swap(0, 1);
    input
        .replace_pending_order(snapshot.items.iter().map(|i| i.id()).collect())
        .await
        .expect("pending input reorders");
    let reordered = input.snapshot().await.expect("snapshot after reorder");
    assert_eq!(reordered.items[0].text(), "second");
    assert_eq!(reordered.items[1].text(), "updated");
    input
        .remove_by_id(second.id())
        .await
        .expect("pending input removes");

    let snapshot = input.snapshot().await.expect("snapshot");
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].text(), "updated");
    release.notify_one();

    while let Some(event) = stream.next_event().await.expect("stream error") {
        if let RuntimeEvent::QueuedInputAccepted { inputs } = event
            && inputs.iter().any(|i| i.text == "updated")
        {
            assert_eq!(
                inputs.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(),
                vec!["updated"]
            );
            break;
        }
    }
}

#[tokio::test]
async fn interrupt_pauses_pending_items_until_explicitly_flushed() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = ScriptedProvider::gated_first(
        Arc::clone(&started),
        Arc::clone(&release),
        "first done",
        &["done"],
    );
    let agent = simple_agent("esc-pauses", provider);
    let (mut stream, input, control) = start_session_waiting(&agent).await;

    input.submit("initial").await.expect("initial queued");
    await_notified(&started, "initial step starts").await;
    input.submit("x").await.expect("x queued");
    input.submit("y").await.expect("y queued");
    control
        .interrupt(InterruptReason::HostInterrupt, None)
        .await
        .expect("interrupt accepted");

    let snapshot = input.snapshot().await.expect("snapshot");
    assert!(snapshot.paused);
    assert_eq!(
        snapshot.items.iter().map(|i| i.text()).collect::<Vec<_>>(),
        vec!["x", "y"]
    );
    drain_until_waiting(&mut stream).await;

    input.submit("z").await.expect("z queued");
    let snapshot = input.snapshot().await.expect("snapshot");
    assert!(snapshot.paused && snapshot.items.len() == 3);

    input.flush().await.expect("flush succeeds");
    let mut saw_all = false;
    while let Some(event) = stream.next_event().await.expect("stream error") {
        if let RuntimeEvent::QueuedInputAccepted { inputs } = event {
            assert_eq!(
                inputs.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(),
                vec!["x", "y", "z"]
            );
            saw_all = true;
            break;
        }
    }
    assert!(saw_all);
}

#[tokio::test]
async fn queued_inputs_with_ephemeral_context_do_not_bleed_across_turns() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = ScriptedProvider::gated_first(
        Arc::clone(&started),
        Arc::clone(&release),
        "first done",
        &["done", "done"],
    );
    let agent = simple_agent("ephemeral-isolation", provider.clone());
    let (mut stream, input, _control) = start_session_waiting(&agent).await;

    let make_ctx = |label: &str| {
        EphemeralTurnContext::new(
            vec![PromptBlock::new("ctx", label).expect("block")],
            EphemeralContextScope::FirstStep,
        )
        .expect("ctx")
    };
    input
        .submit_with_ephemeral_context("turn-1", make_ctx("turn-1-only"))
        .await
        .expect("t1");
    await_notified(&started, "turn 1 started").await;
    input
        .submit_with_ephemeral_context("turn-2", make_ctx("turn-2-only"))
        .await
        .expect("t2");
    release.notify_one();

    drain_until_waiting(&mut stream).await;
    input.submit("turn-3").await.expect("t3");
    drain_until_waiting(&mut stream).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let volatile_text = |req: &merry_llm::ModelRequest| -> String {
        req.turn_volatile_input()
            .iter()
            .filter_map(|item| match item {
                ModelInputItem::Message(msg) => Some(msg.content().as_text()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(volatile_text(&requests[0]).contains("turn-1-only"));
    assert!(!volatile_text(&requests[0]).contains("turn-2-only"));
    assert!(volatile_text(&requests[1]).contains("turn-2-only"));
    assert!(!volatile_text(&requests[1]).contains("turn-1-only"));
    assert!(!volatile_text(&requests[2]).contains("turn-1-only"));
    assert!(!volatile_text(&requests[2]).contains("turn-2-only"));
}

#[tokio::test]
async fn settings_update_changes_generation_primary_model_compaction_and_persists_across_restart() {
    // 1. Generation config & persistence across session restart.
    let provider = ScriptedProvider::text_steps(&["first", "second", "third"]);
    let runtime = Runtime::builder(session_id("settings-gen-persist"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .automatic_compaction(CompactionConfig::disabled())
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime.clone(), AgentConfig::default());
    let initial_gen = GenerationConfig::default()
        .with_reasoning_effort(Some(ReasoningEffort::new("low").expect("low")));
    let (mut s1, in1, ctrl1) = agent
        .start_session(
            merry_runtime::StepContext::new(tokio_util::sync::CancellationToken::new())
                .with_generation_config(initial_gen),
        )
        .expect("s1")
        .split();
    let _ = s1.next_event().await.expect("err").expect("waiting");

    in1.submit("first").await.expect("first");
    drain_until_waiting(&mut s1).await;
    let updated_gen = GenerationConfig::new(Some(512), false)
        .expect("gen")
        .with_reasoning_effort(Some(ReasoningEffort::new("high").expect("high")));
    let policy = CitationCompactionPolicy::new(Some(128), Some(6144), 1).expect("policy");
    let compact_cfg = CompactionConfig::enabled(policy);
    ctrl1
        .update_settings(
            AgentSettingsUpdate::default()
                .with_generation_config(updated_gen)
                .with_automatic_compaction(compact_cfg.clone()),
        )
        .await
        .expect("settings update accepted");
    assert_eq!(runtime.automatic_compaction_config().await, compact_cfg);
    in1.submit("second").await.expect("second");
    drain_until_waiting(&mut s1).await;
    close_session(&mut s1, &ctrl1).await;

    let (mut s2, in2, ctrl2) = start_session_waiting(&agent).await;
    in2.submit("third").await.expect("third");
    drain_until_waiting(&mut s2).await;
    close_session(&mut s2, &ctrl2).await;

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        reqs[0]
            .generation()
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("low")
    );
    assert_eq!(
        reqs[1]
            .generation()
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("high")
    );
    assert_eq!(reqs[2].generation().max_output_tokens(), Some(512));

    // 2. Primary model hot swap while idle AND without interrupting an active request.
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let first_provider =
        ScriptedProvider::gated_first(Arc::clone(&started), Arc::clone(&release), "first", &[]);
    let second_provider = ScriptedProvider::text_steps(&["second"]);
    let first_model = ModelName::new("fake/first").expect("m1");
    let second_model = ModelName::new("fake/second").expect("m2");
    let rt2 = Runtime::builder(session_id("settings-primary-model"))
        .model_provider(Arc::new(first_provider.clone()), first_model.clone())
        .build()
        .expect("rt2");
    let agent2 = Agent::new(rt2, AgentConfig::default());
    let (mut stream, input, control) = start_session_waiting(&agent2).await;

    input.submit("first").await.expect("first");
    await_notified(&started, "first request starts").await;
    timeout(
        Duration::from_secs(1),
        control.update_settings(AgentSettingsUpdate::default().with_primary_model(
            AgentModelSelection::new(
                Arc::new(second_provider.clone()),
                second_model.clone(),
                ModelRetryPolicy::disabled(),
            ),
        )),
    )
    .await
    .expect("update accepted while active")
    .expect("update ok");
    assert_eq!(first_provider.requests().len(), 1);
    assert!(second_provider.requests().is_empty());
    release.notify_one();
    drain_until_waiting(&mut stream).await;

    input.submit("second").await.expect("second");
    drain_until_waiting(&mut stream).await;
    assert_eq!(first_provider.requests()[0].model(), &first_model);
    assert_eq!(second_provider.requests().len(), 1);
    assert_eq!(second_provider.requests()[0].model(), &second_model);

    let third_provider = ScriptedProvider::text_steps(&["third"]);
    let third_model = ModelName::new("fake/third").expect("m3");
    control
        .update_settings(AgentSettingsUpdate::default().with_primary_model(
            AgentModelSelection::new(
                Arc::new(third_provider.clone()),
                third_model.clone(),
                ModelRetryPolicy::disabled(),
            ),
        ))
        .await
        .expect("idle primary model swap ok");
    input.submit("third").await.expect("third");
    drain_until_waiting(&mut stream).await;
    assert_eq!(third_provider.requests().len(), 1);
    assert_eq!(third_provider.requests()[0].model(), &third_model);
    close_session(&mut stream, &control).await;
}

#[tokio::test]
async fn settings_update_changes_context_window_at_request_boundary() {
    let provider = ScriptedProvider::new(
        ["first", "second", "third"]
            .into_iter()
            .map(|t| ProviderStep::Events(vec![Ok(text_event_with_usage(t, 100, 10))]))
            .collect(),
    );
    let runtime = Runtime::builder(session_id("update-context-window"))
        .model_provider(Arc::new(provider), model_name())
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime.clone(), AgentConfig::default());
    let (mut stream, input, control) = start_session_waiting(&agent).await;

    input.submit("first").await.expect("first");
    drain_until_waiting(&mut stream).await;
    let ctx1 = runtime.usage().await.expect("u1").context.expect("c1");
    assert_eq!(ctx1.resolved_model_window_tokens, 272_000);
    assert_eq!(ctx1.source, ContextWindowSource::Fallback);

    control
        .update_settings(
            AgentSettingsUpdate::default().with_context_window_tokens(NonZeroU64::new(128_000)),
        )
        .await
        .expect("update");
    input.submit("second").await.expect("second");
    drain_until_waiting(&mut stream).await;
    let ctx2 = runtime.usage().await.expect("u2").context.expect("c2");
    assert_eq!(ctx2.resolved_model_window_tokens, 128_000);
    assert_eq!(ctx2.source, ContextWindowSource::ExplicitConfig);

    control
        .update_settings(
            AgentSettingsUpdate::default().with_primary_catalog_context_window(
                ModelName::new("fake/other").expect("other"),
                Some(CatalogContextWindowHint::ModelRegistry(
                    NonZeroU64::new(999_000).expect("nz"),
                )),
            ),
        )
        .await
        .expect("mismatched hint ignored");
    control
        .update_settings(
            AgentSettingsUpdate::default()
                .with_context_window_tokens(None)
                .with_primary_catalog_context_window(
                    model_name(),
                    Some(CatalogContextWindowHint::ModelRegistry(
                        NonZeroU64::new(512_000).expect("nz"),
                    )),
                ),
        )
        .await
        .expect("matching hint accepted");
    input.submit("third").await.expect("third");
    drain_until_waiting(&mut stream).await;
    let ctx3 = runtime.usage().await.expect("u3").context.expect("c3");
    assert_eq!(ctx3.resolved_model_window_tokens, 512_000);
    assert_eq!(ctx3.source, ContextWindowSource::BundledCatalog);
}

#[tokio::test]
async fn subagent_setting_keeps_tool_profile_stable() {
    let provider = ScriptedProvider::text_steps(&["disabled", "enabled"]);
    let noop_factory = child_factory(|input| {
        Runtime::builder(input.session_id)
            .task_anchor(input.task_anchor)
            .build()
            .map(|rt| Agent::new(rt, child_agent_config()))
    });
    let sid = session_id("update-subagents-stable-tools");
    let manager = SubagentManager::runtime_controlled(
        sid.clone(),
        SubagentConfig::default(),
        noop_factory,
        false,
    );
    let [spawn, send, wait, cancel] =
        subagent_registered_tools(manager.clone()).expect("subagent tools");
    let runtime = Runtime::builder(sid)
        .model_provider(Arc::new(provider.clone()), model_name())
        .subagent_manager(manager)
        .register_tool(spawn)
        .register_tool(send)
        .register_tool(wait)
        .register_tool(cancel)
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    let (mut stream, input, control) = start_session_waiting(&agent).await;

    input.submit("first").await.expect("first");
    drain_until_waiting(&mut stream).await;
    control
        .update_settings(
            AgentSettingsUpdate::default()
                .with_subagents(AgentSubagentSettings::new(true, SubagentConfig::default())),
        )
        .await
        .expect("update accepted");
    input.submit("second").await.expect("second");
    drain_until_waiting(&mut stream).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let names = |i: usize| -> Vec<&str> {
        requests[i]
            .tools()
            .iter()
            .map(|t| t.name().as_str())
            .collect()
    };
    assert_eq!(names(0), names(1));
    assert!(names(0).contains(&"spawn_subagents"));
}
