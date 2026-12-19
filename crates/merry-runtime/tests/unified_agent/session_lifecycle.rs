use crate::unified_agent::support::{
    ScriptedProvider, VALID_COMPACTION_JSON, await_notified, close_session, drain_until_waiting,
    extract_user_texts, model_name, run_text_turn, seed_compaction_ballast, session_id,
    simple_agent, start_session_waiting,
};
use merry_core::{AgentRunState, RuntimeEvent};
use merry_llm::ModelRetryPolicy;
use merry_runtime::{
    Agent, AgentConfig, AgentError, AgentModelSelection, AgentRunMessage, AgentSettingsUpdate,
    BeforeModelDecision, CitationCompactionPolicy, CompactionConfig, FileSessionStore,
    HookRegistry, InterruptReason, Runtime, RuntimeModelRole, SessionTranscriptItem,
    UserMessageInput,
};
use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

#[tokio::test]
async fn session_starts_waiting_for_input_and_supports_idle_cancel() {
    for cancel_via_control in [false, true] {
        let id = if cancel_via_control {
            "session-waiting-control-cancel"
        } else {
            "session-waiting-stream-cancel"
        };
        let provider = ScriptedProvider::text_steps(&["done"]);
        let agent = simple_agent(id, provider.clone());
        let (mut stream, _input, control) = start_session_waiting(&agent).await;
        assert!(provider.requests().is_empty());

        if cancel_via_control {
            control.cancel().await.expect("idle control.cancel");
        } else {
            stream.request_cancel();
        }
        let mut saw_closed = false;
        timeout(Duration::from_secs(2), async {
            while let Some(event) = stream.next_event().await.expect("stream error") {
                if matches!(event, RuntimeEvent::Closed) {
                    saw_closed = true;
                }
            }
            stream
                .wait_until_closed()
                .await
                .expect("idle cancelled run closes");
        })
        .await
        .expect("idle cancel must not deadlock");
        assert!(saw_closed);
    }
}

#[tokio::test]
async fn session_control_saves_at_waiting_boundary_and_propagates_save_errors() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let id = session_id("session-save-waiting");
    let runtime = Runtime::builder(id.clone())
        .model_provider(
            Arc::new(ScriptedProvider::text_steps(&["done"])),
            model_name(),
        )
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    let (mut stream, input, control) = start_session_waiting(&agent).await;

    input.submit("persist this turn").await.expect("queued");
    drain_until_waiting(&mut stream).await;
    control
        .save_session_to(store.clone())
        .await
        .expect("waiting save succeeds");
    let resumed = Runtime::builder(id)
        .resume_from_store_without_automatic_savepoints(store)
        .await
        .expect("saved session resumes");
    assert_eq!(
        resumed.session_transcript().await.expect("transcript"),
        vec![
            SessionTranscriptItem::UserMessage {
                text: "persist this turn".to_owned(),
                images: Vec::new(),
            },
            SessionTranscriptItem::AssistantText {
                text: "done".to_owned(),
            },
        ]
    );

    let blocked_root = temp.path().join("not-a-directory");
    std::fs::write(&blocked_root, "blocked").expect("blocking file");
    let err = control
        .save_session_to(FileSessionStore::new(blocked_root))
        .await
        .expect_err("write failure reaches caller");
    assert!(matches!(err, AgentError::Runtime { .. }));
    close_session(&mut stream, &control).await;
}

#[tokio::test]
async fn session_close_during_running_model_reaches_closed_event() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let agent = simple_agent(
        "session-close-running",
        ScriptedProvider::gated_first(Arc::clone(&started), Arc::clone(&release), "first", &[]),
    );
    let (mut stream, input, control) = start_session_waiting(&agent).await;

    input.submit("initial").await.expect("queued");
    await_notified(&started, "provider step starts").await;
    control.close().await.expect("close accepted");

    timeout(Duration::from_secs(1), async {
        while let Some(event) = stream.next_event().await.expect("stream error") {
            if matches!(event, RuntimeEvent::Closed) {
                return;
            }
        }
        panic!("stream ended before closed event");
    })
    .await
    .expect("close while running reaches closed event");
    stream
        .wait_until_closed()
        .await
        .expect("closed stream joins producer cleanly");
    agent
        .close()
        .await
        .expect("agent.close must succeed immediately after closing a running session");
}

#[tokio::test]
async fn session_cancel_during_running_model_releases_permit_for_immediate_agent_close() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let agent = simple_agent(
        "session-cancel-running-close",
        ScriptedProvider::gated_first(Arc::clone(&started), Arc::clone(&release), "first", &[]),
    );
    let (mut stream, input, _control) = start_session_waiting(&agent).await;

    input.submit("initial").await.expect("queued");
    await_notified(&started, "provider step starts").await;

    timeout(
        Duration::from_secs(2),
        stream.cancel_and_wait_until_closed(),
    )
    .await
    .expect("cancel during running model completes")
    .expect("cancel_and_wait_until_closed succeeds");
    agent
        .close()
        .await
        .expect("agent.close must succeed immediately without StepAlreadyActive");
}

#[tokio::test]
async fn session_control_compacts_at_waiting_boundary_and_rejects_empty_or_active() {
    let provider = ScriptedProvider::text_steps(&["done", "done", VALID_COMPACTION_JSON]);
    let policy = CitationCompactionPolicy::new(Some(128), Some(4096), 1).expect("policy");
    let runtime = Runtime::builder(session_id("session-compact-waiting"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .automatic_compaction(CompactionConfig::enabled(policy))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    let (mut stream, input, control) = start_session_waiting(&agent).await;

    input.submit("turn one").await.expect("t1");
    drain_until_waiting(&mut stream).await;
    input.submit("turn two").await.expect("t2");
    drain_until_waiting(&mut stream).await;

    let compact_control = control.clone();
    let compact_task = tokio::spawn(async move {
        compact_control
            .compact(Some("preserve auth invariant".to_owned()), None)
            .await
    });
    let (mut saw_started, mut saw_completed) = (false, false);
    while let Some(event) = stream.next_event().await.expect("stream error") {
        match event {
            RuntimeEvent::CompactionStarted { .. } => saw_started = true,
            RuntimeEvent::CompactionCompleted { .. } => saw_completed = true,
            RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            } if saw_completed => break,
            _ => {}
        }
    }
    let outcome = compact_task
        .await
        .expect("join")
        .expect("manual compact")
        .expect("history compacts");
    assert!(saw_started && saw_completed && outcome.covered_model_turn_count() >= 1);
    let last_text = provider
        .requests()
        .last()
        .expect("compact req")
        .messages()
        .last()
        .expect("directive")
        .content()
        .as_text()
        .to_owned();
    assert!(last_text.contains("preserve auth invariant"));
    close_session(&mut stream, &control).await;

    let empty_provider = ScriptedProvider::text_steps(&["done"]);
    let empty_agent = simple_agent("session-compact-empty", empty_provider.clone());
    let (mut stream2, _in2, control2) = start_session_waiting(&empty_agent).await;
    let c2 = control2.clone();
    let task2 = tokio::spawn(async move { c2.compact(None, None).await });
    let mut empty_started = false;
    while let Some(event) = stream2.next_event().await.expect("stream error") {
        match event {
            RuntimeEvent::CompactionStarted { .. } => empty_started = true,
            RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            } => break,
            _ => {}
        }
    }
    assert!(task2.await.expect("join").expect("ok").is_none());
    assert!(!empty_started && empty_provider.requests().is_empty());
    close_session(&mut stream2, &control2).await;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let active_agent = simple_agent(
        "session-compact-running",
        ScriptedProvider::gated_first(Arc::clone(&started), release, "first", &[]),
    );
    let (mut stream3, input3, control3) = start_session_waiting(&active_agent).await;
    input3.submit("initial").await.expect("queued");
    await_notified(&started, "provider step starts").await;
    assert!(matches!(
        control3.compact(None, None).await,
        Err(AgentError::RequiresIdle)
    ));
    close_session(&mut stream3, &control3).await;
}

#[tokio::test(flavor = "current_thread")]
async fn manual_compaction_in_session_preserves_interrupt_redirect() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let primary =
        ScriptedProvider::text_steps(&["seed 1", "seed 2", "executed redirect after compact"]);
    let compactor = ScriptedProvider::gated_first(
        Arc::clone(&compact_started),
        compact_release,
        VALID_COMPACTION_JSON,
        &[],
    );
    let runtime = Runtime::builder(session_id("manual-compact-redirect"))
        .model_provider(Arc::new(primary.clone()), model_name())
        .context_window_tokens(NonZeroU64::new(64_000).expect("window"))
        .automatic_compaction(CompactionConfig::disabled())
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    seed_compaction_ballast(&agent).await;
    agent
        .apply_settings(AgentSettingsUpdate::default().with_role_model(
            RuntimeModelRole::ContextCompaction,
            Some(AgentModelSelection::new(
                Arc::new(compactor),
                model_name(),
                ModelRetryPolicy::disabled(),
            )),
        ))
        .await
        .expect("apply compactor");

    let (mut sess, _input, ctrl) = start_session_waiting(&agent).await;
    let ctrl_compact = ctrl.clone();
    let compact_task = tokio::spawn(async move { ctrl_compact.compact(None, None).await });
    let reader = tokio::spawn(async move {
        while let Some(msg) = sess.next_message().await? {
            if let AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. }) = msg
                && text == "executed redirect after compact"
            {
                return Ok::<_, AgentError>((sess, true));
            }
        }
        Ok((sess, false))
    });

    await_notified(&compact_started, "manual compaction started").await;
    ctrl.interrupt(
        InterruptReason::UserCancel,
        Some(UserMessageInput::text_only("redirect during compaction").expect("msg")),
    )
    .await
    .expect("interrupt redirect accepted");

    let _ = timeout(Duration::from_secs(2), compact_task)
        .await
        .expect("compact resolves")
        .expect("join");
    let (mut sess, saw_redirect) = timeout(Duration::from_secs(2), reader)
        .await
        .expect("redirect turn executes after compaction")
        .expect("join")
        .expect("ok");
    assert!(saw_redirect);
    assert!(
        extract_user_texts(primary.requests().last().expect("redirect req"))
            .iter()
            .any(|t| t.contains("redirect during compaction"))
    );
    close_session(&mut sess, &ctrl).await;
}

#[tokio::test(flavor = "current_thread")]
async fn session_before_model_force_compact_emits_live_compaction_events_in_order() {
    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let arm_force = Arc::new(AtomicBool::new(false));
    let arm_hook = Arc::clone(&arm_force);
    let hooks = HookRegistry::new().before_model_step(move |_| {
        let should_compact = arm_hook.swap(false, Ordering::SeqCst);
        async move {
            BeforeModelDecision::Continue {
                generation_override: None,
                dynamic_steering_note: None,
                force_compact: should_compact,
                ephemeral_blocks: Vec::new(),
                compaction_user_context: None,
            }
        }
    });
    let primary = ScriptedProvider::text_steps(&["seed 1", "seed 2", "post-compact reply"]);
    let compactor = ScriptedProvider::gated_first(
        Arc::clone(&compact_started),
        Arc::clone(&compact_release),
        VALID_COMPACTION_JSON,
        &[],
    );
    let policy = CitationCompactionPolicy::new(Some(128), Some(4096), 1).expect("policy");
    let runtime = Runtime::builder(session_id("session-before-model-force-compact"))
        .model_provider(Arc::new(primary), model_name())
        .context_window_tokens(NonZeroU64::new(64_000).expect("window"))
        .automatic_compaction(CompactionConfig::enabled(policy))
        .hooks(Arc::new(hooks))
        .build()
        .expect("runtime builds");
    let agent = Agent::new(runtime, AgentConfig::default());
    assert!(run_text_turn(&agent, "turn one").await.is_ok());
    assert!(run_text_turn(&agent, "turn two").await.is_ok());
    agent
        .apply_settings(AgentSettingsUpdate::default().with_role_model(
            RuntimeModelRole::ContextCompaction,
            Some(AgentModelSelection::new(
                Arc::new(compactor),
                model_name(),
                ModelRetryPolicy::disabled(),
            )),
        ))
        .await
        .expect("apply gated compactor");

    let (mut stream, input, control) = start_session_waiting(&agent).await;
    arm_force.store(true, Ordering::SeqCst);
    input
        .submit("trigger live force compact")
        .await
        .expect("submit");

    // Prove RunningModel -> CompactionStarted arrive live while compactor is still gated.
    await_notified(&compact_started, "gated compactor started").await;
    let mut events = Vec::new();
    loop {
        let event = timeout(Duration::from_secs(2), stream.next_event())
            .await
            .expect("live event while gated")
            .expect("stream ok")
            .expect("not eof");
        let is_started = matches!(event, RuntimeEvent::CompactionStarted { .. });
        events.push(event);
        if is_started {
            break;
        }
    }

    compact_release.notify_one();
    let mut saw_step_started = false;
    loop {
        let event = timeout(Duration::from_secs(2), stream.next_event())
            .await
            .expect("post-release event")
            .expect("stream ok")
            .expect("not eof");
        if matches!(event, RuntimeEvent::StepStarted { .. }) {
            saw_step_started = true;
        }
        let done = saw_step_started
            && matches!(
                event,
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput
                }
            );
        events.push(event);
        if done {
            break;
        }
    }

    let idx_running = events
        .iter()
        .position(|e| {
            matches!(
                e,
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::RunningModel
                }
            )
        })
        .expect("RunningModel");
    let idx_started = events
        .iter()
        .position(|e| matches!(e, RuntimeEvent::CompactionStarted { .. }))
        .expect("CompactionStarted");
    let idx_completed = events
        .iter()
        .position(|e| match e {
            RuntimeEvent::CompactionCompleted {
                checkpoint_id,
                covered_history_item_count,
                ..
            } => !checkpoint_id.is_empty() && *covered_history_item_count > 0,
            _ => false,
        })
        .expect("CompactionCompleted with non-empty checkpoint_id and covered history");
    let idx_step = events
        .iter()
        .position(|e| matches!(e, RuntimeEvent::StepStarted { .. }))
        .expect("StepStarted");
    let idx_waiting = events
        .iter()
        .rposition(|e| {
            matches!(
                e,
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::WaitingForInput
                }
            )
        })
        .expect("WaitingForInput");
    assert!(
        idx_running < idx_started
            && idx_started < idx_completed
            && idx_completed < idx_step
            && idx_step < idx_waiting,
        "unexpected live compaction order: {events:?}"
    );
    close_session(&mut stream, &control).await;
}
