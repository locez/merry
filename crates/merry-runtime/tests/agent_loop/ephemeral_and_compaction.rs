use crate::support::{
    events::next_agent_run_event,
    models::{
        BlockingModelProvider, ScriptedModelProvider, completed_text_event,
        completed_tool_call_event, model_name, model_tool_call,
    },
    runtime::session_id,
    tools::{ScriptedToolExecutor, tool_spec},
};
use merry_core::{RuntimeEvent, RuntimeJournalEvent, RuntimeJournalPayload};
use merry_llm::{
    ModelCapabilities, ModelError, ModelInputItem, ModelMessageRole, ModelName, ModelProvider,
    ModelRequest, ParallelToolCalls, ProviderErrorKind, ToolChoice,
};
use merry_runtime::{
    AgentLoopConfig, AgentLoopStatus, AgentRun, AgentRunMessage, BeforeModelDecision,
    CitationCompactionPolicy, CompactionConfig, EphemeralContextScope, EphemeralTurnContext,
    FileSessionStore, HookRegistry, PromptBlock, RegisteredTool, Runtime, RuntimeModelRole,
    StepContext, StepInput, ToolActionKind,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const VALID_COMPACTION_JSON: &str = r#"{
  "confirmed_decisions": [],
  "rejected_approaches": [],
  "constraints_preferences_boundaries": [],
  "corrected_misunderstandings": [],
  "durable_conclusions": [
    { "id": "c1", "text": "Compacted prior history.", "refs": ["h0", "h1"] }
  ],
  "open_questions": [],
  "current_progress_and_next_steps": [],
  "exact_details": [],
  "handoffs": []
}"#;

fn volatile_texts(request: &ModelRequest) -> Vec<&str> {
    request
        .turn_volatile_input()
        .iter()
        .filter_map(|item| match item {
            ModelInputItem::Message(msg) => {
                assert_eq!(msg.role(), ModelMessageRole::User);
                Some(msg.content().as_text())
            }
            _ => None,
        })
        .collect()
}

fn ping_tool(outputs: Vec<&str>) -> RegisteredTool {
    let executor =
        ScriptedToolExecutor::succeeding_texts(outputs.into_iter().map(str::to_owned).collect());
    RegisteredTool::new(
        tool_spec("ping"),
        Arc::new(executor),
        ToolActionKind::ReadOnly,
    )
}

#[tokio::test(flavor = "current_thread")]
async fn ephemeral_scopes_hook_override_prefix_stability_and_zero_persistence() {
    let dir = TempDir::new().expect("tempdir");
    let store = FileSessionStore::new(dir.path());
    let sid = session_id("ephemeral-lifecycle-zero-persist");

    let primary = ScriptedModelProvider::new(vec![
        // Turn 1 (FirstStep): step 1 requests tool, step 2 finishes.
        vec![Ok(completed_tool_call_event(model_tool_call("c1", "ping")))],
        vec![Ok(completed_text_event("turn1 done"))],
        // Turn 2 (AllSteps): step 1 requests tool, step 2 finishes.
        vec![Ok(completed_tool_call_event(model_tool_call("c2", "ping")))],
        vec![Ok(completed_text_event("turn2 done"))],
    ]);

    let hook_step = Arc::new(AtomicUsize::new(0));
    let hook_counter = Arc::clone(&hook_step);
    let hooks = HookRegistry::new().before_model_step(move |_| {
        let idx = hook_counter.fetch_add(1, Ordering::SeqCst);
        async move {
            BeforeModelDecision::Continue {
                generation_override: None,
                dynamic_steering_note: (idx == 0).then(|| "secret-steering-note".to_owned()),
                force_compact: false,
                ephemeral_blocks: vec![
                    PromptBlock::new("shared_tag", format!("hook-override-{idx}")).expect("block"),
                ],
                compaction_user_context: None,
            }
        }
    });

    let runtime = Runtime::builder(sid.clone())
        .model_provider(Arc::new(primary.clone()), model_name())
        .register_tool(ping_tool(vec!["pong-1", "pong-2"]))
        .hooks(Arc::new(hooks))
        .session_store(store.clone())
        .build()
        .expect("runtime builds");

    let turn1_input = StepInput::user_text("turn-1-question")
        .expect("input")
        .with_ephemeral_context(
            EphemeralTurnContext::new(
                vec![
                    PromptBlock::new("ide_state", "tab=main.rs").expect("block"),
                    PromptBlock::new("shared_tag", "turn-initial").expect("block"),
                ],
                EphemeralContextScope::FirstStep,
            )
            .expect("ephemeral"),
        );
    let r1 = runtime
        .run_agent_loop(
            turn1_input,
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .await
        .expect("turn 1 runs");
    assert_eq!(r1.status(), &AgentLoopStatus::Completed);

    let turn2_input = StepInput::user_text("turn-2-question")
        .expect("input")
        .with_ephemeral_context(
            EphemeralTurnContext::new(
                vec![PromptBlock::new("sticky", "all-steps-payload").expect("block")],
                EphemeralContextScope::AllSteps,
            )
            .expect("ephemeral"),
        );
    let r2 = runtime
        .run_agent_loop(
            turn2_input,
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .await
        .expect("turn 2 runs");
    assert_eq!(r2.status(), &AgentLoopStatus::Completed);

    let reqs = primary.recorded_requests();
    assert_eq!(reqs.len(), 4);

    // Turn 1 Step 1 vs Step 2: cached prefix up to User_1 is byte-identical.
    let prefix1 = &reqs[0].input()[..reqs[0].turn_volatile_start()];
    assert_eq!(prefix1, &reqs[1].input()[..prefix1.len()]);
    let v1 = volatile_texts(&reqs[0]);
    assert!(v1.iter().any(|t| t.contains("secret-steering-note")));
    assert!(
        v1.iter()
            .any(|t| t.contains("<ide_state>\ntab=main.rs\n</ide_state>"))
    );
    assert!(
        v1.iter()
            .any(|t| t.contains("<shared_tag>\nhook-override-0\n</shared_tag>"))
    );
    assert!(v1.iter().all(|t| !t.contains("turn-initial")));

    // Turn 1 Step 2: FirstStep block dropped; hook block refreshed in place.
    let v2 = volatile_texts(&reqs[1]);
    assert!(v2.iter().all(|t| !t.contains("tab=main.rs")));
    assert!(v2.iter().all(|t| !t.contains("secret-steering-note")));
    assert!(
        v2.iter()
            .any(|t| t.contains("<shared_tag>\nhook-override-1\n</shared_tag>"))
    );

    // Turn 2 Step 1 & Step 2: AllSteps block persists across tool continuation.
    assert!(
        volatile_texts(&reqs[2])
            .iter()
            .any(|t| t.contains("all-steps-payload"))
    );
    assert!(
        volatile_texts(&reqs[3])
            .iter()
            .any(|t| t.contains("all-steps-payload"))
    );

    // Zero persistence in journal.jsonl and zero residue after resume.
    runtime.save_session().await.expect("save session");
    runtime.close().await.expect("close runtime before resume");
    let journal = std::fs::read_to_string(dir.path().join(sid.as_str()).join("journal.jsonl"))
        .expect("journal readable");
    for sentinel in [
        "tab=main.rs",
        "all-steps-payload",
        "hook-override-",
        "secret-steering-note",
    ] {
        assert!(
            !journal.contains(sentinel),
            "ephemeral sentinel leaked into journal: {sentinel}"
        );
    }

    let resumed_provider = ScriptedModelProvider::new(vec![vec![Ok(completed_text_event("ok"))]]);
    let resumed = Runtime::builder(sid)
        .model_provider(Arc::new(resumed_provider.clone()), model_name())
        .resume_from_store(store)
        .await
        .expect("resumed builds");
    let r3 = resumed
        .run_agent_loop(
            StepInput::user_text("turn-3-clean").expect("input"),
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .await
        .expect("turn 3 runs");
    assert_eq!(r3.status(), &AgentLoopStatus::Completed);
    let r3_text: String = resumed_provider.recorded_requests()[0]
        .messages()
        .iter()
        .map(|m| m.content().as_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!r3_text.contains("tab=main.rs"));
    assert!(!r3_text.contains("all-steps-payload"));
    assert!(!r3_text.contains("secret-steering-note"));
}

#[tokio::test(flavor = "current_thread")]
async fn first_step_ephemeral_budget_avoids_soft_trigger_and_converges_on_hard_limit() {
    let primary = ScriptedModelProvider::new(vec![
        vec![Ok(completed_text_event(&"history-a ".repeat(220)))],
        vec![Ok(completed_text_event(&"history-b ".repeat(120)))],
        vec![Ok(completed_text_event("no-compact-needed"))],
        vec![Ok(completed_text_event("compacted-and-converged"))],
    ])
    .with_capabilities(
        ModelCapabilities::new(true, true, false, true, Some(6_000), Some(16)).expect("valid caps"),
    );
    let compactor =
        ScriptedModelProvider::new(vec![vec![Ok(completed_text_event(VALID_COMPACTION_JSON))]])
            .with_capabilities(
                ModelCapabilities::new(true, true, false, true, Some(64_000), None)
                    .expect("valid caps"),
            );
    let runtime = Runtime::builder(session_id("first-step-budget-alignment"))
        .model_provider(Arc::new(primary), model_name())
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            Arc::new(compactor.clone()),
            ModelName::new("fake/compactor").expect("model"),
        )
        .automatic_compaction(CompactionConfig::enabled(
            CitationCompactionPolicy::new(None, None, 1).expect("policy"),
        ))
        .build()
        .expect("runtime builds");

    for prompt in [&"seed-1 ".repeat(350), &"seed-2 ".repeat(120)] {
        let r = runtime
            .run_agent_loop(
                StepInput::user_text(prompt).expect("input"),
                StepContext::new(CancellationToken::new()),
                AgentLoopConfig::default(),
            )
            .await
            .expect("seed runs");
        assert_eq!(r.status(), &AgentLoopStatus::Completed);
    }
    assert!(compactor.recorded_requests().is_empty());

    // Soft-zone FirstStep block: pushes over soft compact_at without exceeding hard body_budget.
    let soft_input = StepInput::user_text("soft-zone")
        .expect("input")
        .with_ephemeral_context(
            EphemeralTurnContext::new(
                vec![PromptBlock::new("snapshot", "soft-token ".repeat(260)).expect("block")],
                EphemeralContextScope::FirstStep,
            )
            .expect("ephemeral"),
        );
    let soft_res = runtime
        .run_agent_loop(
            soft_input,
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .await
        .expect("soft turn runs");
    assert_eq!(soft_res.status(), &AgentLoopStatus::Completed);
    assert!(
        compactor.recorded_requests().is_empty(),
        "FirstStep block between soft compact_at and hard body_budget must not trigger compaction"
    );

    // Hard-zone FirstStep block: pushes total above body_budget, triggering compaction that must converge.
    let hard_input = StepInput::user_text("hard-zone")
        .expect("input")
        .with_ephemeral_context(
            EphemeralTurnContext::new(
                vec![PromptBlock::new("snapshot", "hard-token ".repeat(650)).expect("block")],
                EphemeralContextScope::FirstStep,
            )
            .expect("ephemeral"),
        );
    let hard_res = runtime
        .run_agent_loop(
            hard_input,
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .await
        .expect("hard turn runs");
    assert_eq!(hard_res.status(), &AgentLoopStatus::Completed);
    let compaction_reqs = compactor.recorded_requests();
    assert_eq!(compaction_reqs.len(), 1);
    let compaction_req = &compaction_reqs[0];
    assert!(compaction_req.turn_volatile_start() < compaction_req.input().len());
    let compaction_prefix: String = compaction_req.input()[..compaction_req.turn_volatile_start()]
        .iter()
        .filter_map(|item| match item {
            ModelInputItem::Message(msg) => Some(msg.content().as_text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !compaction_prefix.contains("hard-token"),
        "automatic Append compaction must strip the current step's turn_volatile blocks"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn compaction_strips_volatile_resolves_parallel_tools_and_escalates_tool_choice() {
    let anthropic_caps = ModelCapabilities::new(true, true, true, true, Some(64_000), None)
        .expect("caps")
        .with_tool_choice_none_invalidates_messages_cache(true);
    let primary_a = ScriptedModelProvider::new(vec![
        vec![Ok(completed_text_event("a1"))],
        vec![Ok(completed_text_event("a2"))],
        // Manual compaction attempt 1 emits tool call, attempt 2 succeeds.
        vec![Ok(completed_tool_call_event(model_tool_call(
            "c_bad", "ping",
        )))],
        vec![Ok(completed_text_event(VALID_COMPACTION_JSON))],
    ])
    .with_capabilities(anthropic_caps);

    let rt_a = Runtime::builder(session_id("compaction-anthropic-escalate"))
        .model_provider(Arc::new(primary_a.clone()), model_name())
        .register_tool(ping_tool(vec![]))
        .build()
        .expect("rt_a builds");

    for (prompt, eph) in [
        ("u1", None),
        (
            "u2",
            Some(
                EphemeralTurnContext::new(
                    vec![PromptBlock::new("volatile_only", "never-in-prefix").expect("block")],
                    EphemeralContextScope::FirstStep,
                )
                .expect("eph"),
            ),
        ),
    ] {
        let input = match eph {
            Some(ctx) => StepInput::user_text(prompt)
                .expect("input")
                .with_ephemeral_context(ctx),
            None => StepInput::user_text(prompt).expect("input"),
        };
        let res = rt_a
            .run_agent_loop(
                input,
                StepContext::new(CancellationToken::new()),
                AgentLoopConfig::default(),
            )
            .await
            .expect("seed turn");
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
    }

    let outcome = rt_a
        .compact_context_once(
            CitationCompactionPolicy::new(None, None, 1).expect("policy"),
            StepContext::default(),
        )
        .await
        .expect("compaction succeeds")
        .expect("compaction ran");
    assert!(outcome.covered_history_item_count() >= 2);

    let reqs_a = primary_a.recorded_requests();
    assert_eq!(reqs_a.len(), 4);
    let attempt1 = &reqs_a[2];
    let attempt2 = &reqs_a[3];
    assert_eq!(attempt1.generation().tool_choice(), ToolChoice::Auto);
    assert_eq!(
        attempt1.generation().parallel_tool_calls(),
        ParallelToolCalls::Enabled,
        "manual compaction must resolve Auto parallel_tool_calls against compactor capabilities"
    );
    assert!(attempt1.turn_volatile_start() < attempt1.input().len());
    let prefix_text: String = attempt1.input()[..attempt1.turn_volatile_start()]
        .iter()
        .filter_map(|item| match item {
            ModelInputItem::Message(m) => Some(m.content().as_text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!prefix_text.contains("never-in-prefix"));
    assert_eq!(attempt2.generation().tool_choice(), ToolChoice::None);

    // Default/OpenAI-like compactor sends ToolChoice::None immediately on attempt 1.
    let primary_b = ScriptedModelProvider::new(vec![
        vec![Ok(completed_text_event("b1"))],
        vec![Ok(completed_text_event("b2"))],
        vec![Ok(completed_text_event(VALID_COMPACTION_JSON))],
    ]);
    let rt_b = Runtime::builder(session_id("compaction-openai-none"))
        .model_provider(Arc::new(primary_b.clone()), model_name())
        .register_tool(ping_tool(vec![]))
        .build()
        .expect("rt_b builds");
    for prompt in ["u1", "u2"] {
        let res = rt_b
            .run_agent_loop(
                StepInput::user_text(prompt).expect("input"),
                StepContext::new(CancellationToken::new()),
                AgentLoopConfig::default(),
            )
            .await
            .expect("seed turn");
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
    }
    rt_b.compact_context_once(
        CitationCompactionPolicy::new(None, None, 1).expect("policy"),
        StepContext::default(),
    )
    .await
    .expect("compaction succeeds")
    .expect("compaction ran");
    let reqs_b = primary_b.recorded_requests();
    assert_eq!(reqs_b[2].generation().tool_choice(), ToolChoice::None);
}

#[tokio::test(flavor = "current_thread")]
async fn hook_compaction_user_context_reaches_force_compact_and_auto_compaction_in_order() {
    let trigger_force = Arc::new(AtomicUsize::new(0));
    let make_hooks = |flag: Arc<AtomicUsize>| {
        Arc::new(
            HookRegistry::new()
                .before_model_step(|_| async {
                    BeforeModelDecision::Continue {
                        generation_override: None,
                        dynamic_steering_note: None,
                        force_compact: false,
                        ephemeral_blocks: Vec::new(),
                        compaction_user_context: Some("anchor-one".to_owned()),
                    }
                })
                .before_model_step(move |_| {
                    let force = flag.load(Ordering::SeqCst) == 1;
                    async move {
                        BeforeModelDecision::Continue {
                            generation_override: None,
                            dynamic_steering_note: None,
                            force_compact: force,
                            ephemeral_blocks: Vec::new(),
                            compaction_user_context: Some("anchor-two".to_owned()),
                        }
                    }
                }),
        )
    };

    // Path 1: force_compact = true
    let primary_force = ScriptedModelProvider::new(vec![
        vec![Ok(completed_text_event("f1"))],
        vec![Ok(completed_text_event("f2"))],
        vec![Ok(completed_text_event("f3"))],
    ])
    .with_capabilities(
        ModelCapabilities::new(true, true, false, true, Some(64_000), None).expect("caps"),
    );
    let compactor_force =
        ScriptedModelProvider::new(vec![vec![Ok(completed_text_event(VALID_COMPACTION_JSON))]])
            .with_capabilities(
                ModelCapabilities::new(true, true, false, true, Some(64_000), None).expect("caps"),
            );
    let rt_force = Runtime::builder(session_id("hook-compaction-ctx-force"))
        .model_provider(Arc::new(primary_force), model_name())
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            Arc::new(compactor_force.clone()),
            ModelName::new("fake/compactor").expect("model"),
        )
        .automatic_compaction(CompactionConfig::enabled(
            CitationCompactionPolicy::new(None, None, 1).expect("policy"),
        ))
        .hooks(make_hooks(Arc::clone(&trigger_force)))
        .build()
        .expect("rt_force builds");

    for prompt in ["t1", "t2"] {
        rt_force
            .run_agent_loop(
                StepInput::user_text(prompt).expect("input"),
                StepContext::new(CancellationToken::new()),
                AgentLoopConfig::default(),
            )
            .await
            .expect("seed");
    }
    trigger_force.store(1, Ordering::SeqCst);
    let r = rt_force
        .run_agent_loop(
            StepInput::user_text("t3-force").expect("input"),
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .await
        .expect("force turn");
    assert_eq!(r.status(), &AgentLoopStatus::Completed);
    let force_directive = compactor_force.recorded_requests()[0]
        .messages()
        .last()
        .expect("directive")
        .content()
        .as_text()
        .to_owned();
    assert!(
        force_directive.contains("anchor-one\n\nanchor-two"),
        "expected joined hook anchors in force_compact directive, got: {force_directive}"
    );

    // Path 2: automatic budget-triggered compaction (force_compact = false)
    trigger_force.store(0, Ordering::SeqCst);
    let primary_auto = ScriptedModelProvider::new(vec![
        vec![Ok(completed_text_event("old assistant sentinel"))],
        vec![Ok(completed_text_event(
            &"tail assistant sentinel ".repeat(350),
        ))],
        vec![Ok(completed_text_event("auto-after"))],
    ])
    .with_capabilities(
        ModelCapabilities::new(true, true, false, true, Some(8_000), Some(16)).expect("caps"),
    );
    let compactor_auto =
        ScriptedModelProvider::new(vec![vec![Ok(completed_text_event(VALID_COMPACTION_JSON))]])
            .with_capabilities(
                ModelCapabilities::new(true, true, false, true, Some(64_000), None).expect("caps"),
            );
    let rt_auto = Runtime::builder(session_id("hook-compaction-ctx-auto"))
        .model_provider(Arc::new(primary_auto), model_name())
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            Arc::new(compactor_auto.clone()),
            ModelName::new("fake/compactor").expect("model"),
        )
        .automatic_compaction(CompactionConfig::enabled(
            CitationCompactionPolicy::new(None, None, 1).expect("policy"),
        ))
        .hooks(make_hooks(trigger_force))
        .build()
        .expect("rt_auto builds");

    for prompt in [
        &"old user sentinel ".repeat(800),
        "tail user sentinel",
        "trigger-auto",
    ] {
        let r = rt_auto
            .run_agent_loop(
                StepInput::user_text(prompt).expect("input"),
                StepContext::new(CancellationToken::new()),
                AgentLoopConfig::default(),
            )
            .await
            .expect("auto turn");
        assert_eq!(r.status(), &AgentLoopStatus::Completed);
    }
    let auto_directive = compactor_auto.recorded_requests()[0]
        .messages()
        .last()
        .expect("directive")
        .content()
        .as_text()
        .to_owned();
    assert!(
        auto_directive.contains("anchor-one\n\nanchor-two"),
        "expected joined hook anchors in auto compaction directive, got: {auto_directive}"
    );
}

fn force_compact_caps() -> ModelCapabilities {
    ModelCapabilities::new(true, true, false, true, Some(64_000), None).expect("caps")
}

fn build_force_compact_runtime(
    id: &str,
    primary_replies: &[&str],
    compactor: Arc<dyn ModelProvider>,
    force_flag: Arc<AtomicBool>,
) -> Runtime {
    let primary = ScriptedModelProvider::new(
        primary_replies
            .iter()
            .map(|text| vec![Ok(completed_text_event(text))])
            .collect(),
    )
    .with_capabilities(force_compact_caps());
    let hooks = HookRegistry::new().before_model_step(move |_| {
        let force = force_flag.load(Ordering::SeqCst);
        async move {
            BeforeModelDecision::Continue {
                generation_override: None,
                dynamic_steering_note: None,
                force_compact: force,
                ephemeral_blocks: Vec::new(),
                compaction_user_context: None,
            }
        }
    });
    Runtime::builder(session_id(id))
        .model_provider(Arc::new(primary), model_name())
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            compactor,
            ModelName::new("fake/compactor").expect("model"),
        )
        .automatic_compaction(CompactionConfig::enabled(
            CitationCompactionPolicy::new(None, None, 1).expect("policy"),
        ))
        .hooks(Arc::new(hooks))
        .build()
        .expect("force_compact runtime builds")
}

async fn seed_two_turns(runtime: &Runtime) {
    for prompt in ["seed-1", "seed-2"] {
        let res = runtime
            .run_agent_loop(
                StepInput::user_text(prompt).expect("input"),
                StepContext::new(CancellationToken::new()),
                AgentLoopConfig::default(),
            )
            .await
            .expect("seed turn");
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
    }
}

async fn drain_agent_run_events(run: &mut AgentRun) -> Vec<RuntimeEvent> {
    let mut events = Vec::new();
    while let Some(msg) = run
        .next_message()
        .await
        .expect("agent run message readable")
    {
        if let AgentRunMessage::Event(ev) = msg {
            events.push(ev);
        }
    }
    events
}

fn assert_journal_compaction_before_step(events: &[RuntimeJournalEvent]) {
    let started_idx = events
        .iter()
        .position(|ev| matches!(ev.payload, RuntimeJournalPayload::CompactionStarted))
        .expect("expected CompactionStarted journal event");
    let completed_idx = events
        .iter()
        .position(|ev| match &ev.payload {
            RuntimeJournalPayload::CompactionCompleted {
                checkpoint_id,
                covered_history_item_count,
            } => !checkpoint_id.is_empty() && *covered_history_item_count > 0,
            _ => false,
        })
        .expect("expected CompactionCompleted journal event with checkpoint and history count");
    let step_idx = events
        .iter()
        .position(|ev| matches!(ev.payload, RuntimeJournalPayload::StepStarted))
        .expect("expected StepStarted journal event");
    assert!(
        started_idx < completed_idx && completed_idx < step_idx,
        "expected CompactionStarted({started_idx}) < CompactionCompleted({completed_idx}) < StepStarted({step_idx})"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn force_compact_emits_compaction_events_in_sync_and_live_stream_loops() {
    // Part A: synchronous `run_agent_loop`
    let sync_force = Arc::new(AtomicBool::new(false));
    let sync_compactor =
        ScriptedModelProvider::new(vec![vec![Ok(completed_text_event(VALID_COMPACTION_JSON))]])
            .with_capabilities(force_compact_caps());
    let sync_rt = build_force_compact_runtime(
        "force-compact-events-sync",
        &["r1", "r2", "r3"],
        Arc::new(sync_compactor),
        Arc::clone(&sync_force),
    );
    seed_two_turns(&sync_rt).await;

    sync_force.store(true, Ordering::SeqCst);
    let sync_res = sync_rt
        .run_agent_loop(
            StepInput::user_text("turn-3-sync").expect("input"),
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .await
        .expect("sync force_compact turn succeeds");
    assert_eq!(sync_res.status(), &AgentLoopStatus::Completed);
    assert_journal_compaction_before_step(sync_res.events());

    // Part B: streaming `run_agent_loop_stream` with gated compactor proving live CompactionStarted
    let stream_force = Arc::new(AtomicBool::new(false));
    let (compactor_started_tx, compactor_started_rx) = oneshot::channel();
    let (compactor_release_tx, compactor_release_rx) = oneshot::channel();
    let gated_compactor = BlockingModelProvider::new(compactor_started_tx, compactor_release_rx)
        .with_capabilities(force_compact_caps())
        .with_response_text(VALID_COMPACTION_JSON);
    let stream_rt = build_force_compact_runtime(
        "force-compact-events-stream",
        &["s1", "s2", "s3"],
        Arc::new(gated_compactor),
        Arc::clone(&stream_force),
    );
    seed_two_turns(&stream_rt).await;

    stream_force.store(true, Ordering::SeqCst);
    let mut run = stream_rt
        .run_agent_loop_stream(
            StepInput::user_text("turn-3-stream").expect("input"),
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .expect("stream starts");

    // Wait until compactor is actively blocked in flight, then prove CompactionStarted arrives live.
    compactor_started_rx
        .await
        .expect("compactor request started");
    let first_event = next_agent_run_event(&mut run).await;
    assert!(
        matches!(first_event, RuntimeEvent::CompactionStarted { .. }),
        "expected live CompactionStarted while compactor is gated, got: {first_event:?}"
    );

    // Release compactor and collect remaining live events + final result.
    compactor_release_tx
        .send(())
        .expect("release gated compactor");
    let mut live_events = vec![first_event];
    live_events.extend(drain_agent_run_events(&mut run).await);
    let stream_res = run.result().await.expect("stream force_compact succeeds");
    assert_eq!(stream_res.status(), &AgentLoopStatus::Completed);
    assert_journal_compaction_before_step(stream_res.events());

    let live_started = live_events
        .iter()
        .position(|ev| matches!(ev, RuntimeEvent::CompactionStarted { .. }))
        .expect("live CompactionStarted");
    let live_completed = live_events
        .iter()
        .position(|ev| match ev {
            RuntimeEvent::CompactionCompleted {
                checkpoint_id,
                covered_history_item_count,
                ..
            } => !checkpoint_id.is_empty() && *covered_history_item_count > 0,
            _ => false,
        })
        .expect("live CompactionCompleted");
    let live_step = live_events
        .iter()
        .position(|ev| matches!(ev, RuntimeEvent::StepStarted { .. }))
        .expect("live StepStarted");
    assert!(live_started < live_completed && live_completed < live_step);
}

#[tokio::test(flavor = "current_thread")]
async fn force_compact_without_compactable_history_emits_no_compaction_events() {
    // Sync path
    let sync_compactor =
        ScriptedModelProvider::new(vec![vec![Ok(completed_text_event(VALID_COMPACTION_JSON))]])
            .with_capabilities(force_compact_caps());
    let sync_rt = build_force_compact_runtime(
        "force-compact-empty-sync",
        &["only-turn"],
        Arc::new(sync_compactor.clone()),
        Arc::new(AtomicBool::new(true)),
    );
    let sync_res = sync_rt
        .run_agent_loop(
            StepInput::user_text("first-turn").expect("input"),
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .await
        .expect("sync empty force_compact succeeds");
    assert_eq!(sync_res.status(), &AgentLoopStatus::Completed);
    assert!(sync_compactor.recorded_requests().is_empty());
    assert!(!sync_res.events().iter().any(|ev| matches!(
        ev.payload,
        RuntimeJournalPayload::CompactionStarted
            | RuntimeJournalPayload::CompactionCompleted { .. }
    )));

    // Stream path
    let stream_compactor =
        ScriptedModelProvider::new(vec![vec![Ok(completed_text_event(VALID_COMPACTION_JSON))]])
            .with_capabilities(force_compact_caps());
    let stream_rt = build_force_compact_runtime(
        "force-compact-empty-stream",
        &["only-turn"],
        Arc::new(stream_compactor.clone()),
        Arc::new(AtomicBool::new(true)),
    );
    let mut run = stream_rt
        .run_agent_loop_stream(
            StepInput::user_text("first-turn").expect("input"),
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .expect("stream starts");
    let live_events = drain_agent_run_events(&mut run).await;
    let stream_res = run.result().await.expect("stream empty force_compact ok");
    assert_eq!(stream_res.status(), &AgentLoopStatus::Completed);
    assert!(stream_compactor.recorded_requests().is_empty());
    assert!(!live_events.iter().any(|ev| matches!(
        ev,
        RuntimeEvent::CompactionStarted { .. } | RuntimeEvent::CompactionCompleted { .. }
    )));
    assert!(!stream_res.events().iter().any(|ev| matches!(
        ev.payload,
        RuntimeJournalPayload::CompactionStarted
            | RuntimeJournalPayload::CompactionCompleted { .. }
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn force_compact_failure_after_start_emits_started_without_completed() {
    let failing_compactor = || {
        ScriptedModelProvider::new(vec![vec![Err(ModelError::Provider {
            kind: ProviderErrorKind::Protocol,
            message: "compactor boom".to_owned(),
            retry_after: None,
        })]])
        .with_capabilities(force_compact_caps())
    };

    // Sync path
    let sync_force = Arc::new(AtomicBool::new(false));
    let sync_rt = build_force_compact_runtime(
        "force-compact-fail-sync",
        &["r1", "r2", "unused"],
        Arc::new(failing_compactor()),
        Arc::clone(&sync_force),
    );
    seed_two_turns(&sync_rt).await;
    sync_force.store(true, Ordering::SeqCst);
    let sync_err = sync_rt
        .run_agent_loop(
            StepInput::user_text("fail-turn").expect("input"),
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .await
        .expect_err("sync failing compaction should return error");
    assert!(
        sync_err
            .events()
            .iter()
            .any(|ev| matches!(ev.payload, RuntimeJournalPayload::CompactionStarted))
    );
    assert!(!sync_err.events().iter().any(|ev| matches!(
        ev.payload,
        RuntimeJournalPayload::CompactionCompleted { .. }
    )));

    // Stream path
    let stream_force = Arc::new(AtomicBool::new(false));
    let stream_rt = build_force_compact_runtime(
        "force-compact-fail-stream",
        &["s1", "s2", "unused"],
        Arc::new(failing_compactor()),
        Arc::clone(&stream_force),
    );
    seed_two_turns(&stream_rt).await;
    stream_force.store(true, Ordering::SeqCst);
    let mut run = stream_rt
        .run_agent_loop_stream(
            StepInput::user_text("fail-turn").expect("input"),
            StepContext::new(CancellationToken::new()),
            AgentLoopConfig::default(),
        )
        .expect("stream starts");
    let live_events = drain_agent_run_events(&mut run).await;
    let stream_err = run
        .result()
        .await
        .expect_err("stream failing compaction should return error");
    assert!(
        live_events
            .iter()
            .any(|ev| matches!(ev, RuntimeEvent::CompactionStarted { .. }))
    );
    assert!(
        !live_events
            .iter()
            .any(|ev| matches!(ev, RuntimeEvent::CompactionCompleted { .. }))
    );
    assert!(
        stream_err
            .events()
            .iter()
            .any(|ev| matches!(ev.payload, RuntimeJournalPayload::CompactionStarted))
    );
    assert!(!stream_err.events().iter().any(|ev| matches!(
        ev.payload,
        RuntimeJournalPayload::CompactionCompleted { .. }
    )));
}
