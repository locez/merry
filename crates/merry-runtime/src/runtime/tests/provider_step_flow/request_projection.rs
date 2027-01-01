use crate::{
    runtime::{
        Runtime,
        tests::support::{
            common::{
                collect_step, completed_event_with, event_kind_names, failed_code, model_name,
                model_tool_call, session_id,
            },
            model_provider::{RecordingModelProvider, ScriptedModelProviderResponse},
            runtime_factories::runtime_with_provider,
        },
    },
    session::{ModelTurnId, ModelTurnStatus},
};
use futures_util::StreamExt;
use merry_core::{RuntimeJournalPayload, ToolCallResult, ToolOutput};
use merry_llm::{FinishReason, ModelOutput};
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "current_thread")]
async fn step_projection_is_updated_before_journal_stream_is_polled() {
    let (provider_started_tx, provider_started_rx) = oneshot::channel();
    let provider =
        RecordingModelProvider::with_script(vec![ScriptedModelProviderResponse::PendingSetup(
            provider_started_tx,
        )]);
    let runtime = runtime_with_provider("runtime-trajectory-before-poll", provider);

    let stream = runtime
        .step(
            crate::StepInput::user_text("observe before polling").expect("valid step input"),
            crate::StepContext::default(),
        )
        .expect("step should start");
    provider_started_rx
        .await
        .expect("provider setup should reach the runtime");

    let snapshot = runtime
        .trajectory_snapshot()
        .await
        .expect("trajectory snapshot should be readable");
    assert!(
        snapshot.latest_sequence() >= 1,
        "step lifecycle events must project before a consumer polls the journal stream"
    );

    drop(stream);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_stream_context_uses_runtime_session_as_prompt_cache_key() {
    let provider = RecordingModelProvider::new();
    let runtime = Runtime::builder(session_id("runtime-cache-key"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .build()
        .expect("runtime should build");

    let events = collect_step(
        &runtime,
        "Use the runtime session as the cache key.",
        crate::StepContext::default(),
    )
    .await;

    assert_eq!(
        event_kind_names(&events),
        [
            "SessionStarted",
            "StepStarted",
            "AssistantOutputRecorded",
            "StepCompleted",
        ]
    );
    let contexts = provider.recorded_contexts();
    assert_eq!(contexts.len(), 1);
    assert_eq!(
        contexts[0]
            .prompt_cache_key()
            .expect("prompt cache key should be set")
            .as_str(),
        "runtime-cache-key"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn coordinator_request_omits_plan_context_when_plan_mode_is_inactive() {
    let provider = RecordingModelProvider::new();
    let runtime = Runtime::builder(session_id("runtime-plan-inactive-context"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .coordinator_plan_tools()
        .build()
        .expect("runtime should build");

    collect_step(
        &runtime,
        "Inspect the repository and decide what to do.",
        crate::StepContext::default(),
    )
    .await;

    let request = provider
        .recorded_requests()
        .into_iter()
        .next()
        .expect("provider request should be recorded");
    let request_text = request
        .messages()
        .iter()
        .map(|message| message.content().as_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!request_text.contains("<plan_mode>"));

    runtime
        .set_plan_mode(true, false)
        .await
        .expect("plan mode enables");
    runtime
        .activate_pending_plan_mode_for_prompt()
        .await
        .expect("plan mode activates");
    collect_step(
        &runtime,
        "Now plan the migration.",
        crate::StepContext::default(),
    )
    .await;
    let active_request = provider
        .recorded_requests()
        .into_iter()
        .nth(1)
        .expect("active plan mode request should be recorded");
    let active_text = active_request
        .messages()
        .iter()
        .map(|message| message.content().as_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(active_text.contains("<plan_mode>"));
    assert!(active_text.contains(".merry/plans/"));
    assert!(active_text.contains("apply_patch"));
    assert!(active_text.contains("exit_plan_mode"));
}

#[tokio::test(flavor = "current_thread")]
async fn user_text_burst_records_every_item_in_one_model_turn() {
    let runtime = Runtime::builder(session_id("runtime-user-burst-one-turn"))
        .model_provider(Arc::new(RecordingModelProvider::new()), model_name())
        .build()
        .expect("runtime should build");
    let stream = runtime
        .step(
            crate::StepInput::user_texts(["first exact user item", "second exact user item"])
                .expect("valid user burst"),
            crate::StepContext::default(),
        )
        .expect("step should start");
    let events = stream.collect::<Vec<_>>().await;

    assert!(
        events
            .iter()
            .any(|event| matches!(event.payload, RuntimeJournalPayload::StepCompleted))
    );
    assert_eq!(
        runtime
            .inner
            .session
            .lock()
            .await
            .transcript_model_turn_ids_for_tests(),
        [
            ModelTurnId::new(1),
            ModelTurnId::new(1),
            ModelTurnId::new(1),
        ],
        "both user source items and the response belong to one durable model turn"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_step_during_provider_setup_with_held_session_lock_defers_turn_cleanup() {
    let (provider_started_tx, provider_started_rx) = oneshot::channel();
    let (provider_dropped_tx, provider_dropped_rx) = oneshot::channel();
    let provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::PendingSetupWithDrop {
            started: provider_started_tx,
            dropped: provider_dropped_tx,
        },
    ]);
    let runtime = runtime_with_provider(
        "runtime-provider-setup-drop-spawned-cleanup",
        provider.clone(),
    );

    let stream = runtime
        .step(
            crate::StepInput::user_text("Topic request.").expect("valid step input"),
            crate::StepContext::new(CancellationToken::new()),
        )
        .expect("step should start");
    provider_started_rx
        .await
        .expect("provider setup future should start");

    assert_eq!(provider.recorded_requests().len(), 1);

    let session = runtime.inner.session.lock().await;
    drop(stream);
    provider_dropped_rx
        .await
        .expect("provider setup future should be aborted");
    tokio::task::yield_now().await;

    assert_eq!(
        session.model_turn_status(ModelTurnId::new(1)),
        Some(ModelTurnStatus::InProgress),
        "turn cleanup must wait without blocking while the session lock is held"
    );

    drop(session);
    for _ in 0..32 {
        if runtime
            .inner
            .session
            .lock()
            .await
            .model_turn_status(ModelTurnId::new(1))
            == Some(ModelTurnStatus::Aborted)
        {
            break;
        }
        tokio::task::yield_now().await;
    }

    assert_eq!(
        runtime
            .inner
            .session
            .lock()
            .await
            .model_turn_status(ModelTurnId::new(1)),
        Some(ModelTurnStatus::Aborted)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn provider_continuation_without_user_input_starts_a_new_model_turn() {
    let provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![ModelOutput::text("first response")],
            FinishReason::Stop,
        ))]),
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![ModelOutput::text("continuation response")],
            FinishReason::Stop,
        ))]),
    ]);
    let runtime = Runtime::builder(session_id("runtime-no-input-new-turn"))
        .model_provider(Arc::new(provider.clone()), model_name())
        .build()
        .expect("runtime should build");

    collect_step(&runtime, "Start the loop.", crate::StepContext::default()).await;
    runtime
        .step(
            crate::StepInput::no_new_user_input(),
            crate::StepContext::default(),
        )
        .expect("continuation step should start")
        .collect::<Vec<_>>()
        .await;

    assert_eq!(provider.recorded_requests().len(), 2);
    let session = runtime.inner.session.lock().await;
    assert_eq!(
        session.model_turn_status(ModelTurnId::new(1)),
        Some(ModelTurnStatus::Completed)
    );
    assert_eq!(
        session.model_turn_status(ModelTurnId::new(2)),
        Some(ModelTurnStatus::Completed)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn duplicate_tool_call_response_aborts_turn_before_failed_event() {
    let duplicate = model_tool_call("duplicate-turn-call");
    let provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![ModelOutput::tool_call(duplicate.clone())],
            FinishReason::ToolCalls,
        ))]),
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![
                ModelOutput::text("commentary that must not partially commit"),
                ModelOutput::tool_call(duplicate),
            ],
            FinishReason::ToolCalls,
        ))]),
    ]);
    let runtime = Runtime::builder(session_id("runtime-duplicate-call-aborts-turn"))
        .model_provider(Arc::new(provider), model_name())
        .build()
        .expect("runtime should build");

    collect_step(
        &runtime,
        "Request the first call.",
        crate::StepContext::default(),
    )
    .await;
    let pending = runtime
        .pending_tool_calls()
        .await
        .into_iter()
        .next()
        .expect("first call should be pending");
    runtime
        .submit_tool_result(
            ToolCallResult::succeeded(pending.id().clone()),
            ToolOutput::text("resolved"),
        )
        .await
        .expect("first call should resolve");
    let transcript_before = runtime
        .inner
        .session
        .lock()
        .await
        .full_transcript_snapshot();

    let events = collect_step(
        &runtime,
        "Repeat the same call id.",
        crate::StepContext::default(),
    )
    .await;

    assert_eq!(failed_code(&events), Some("tool_call_duplicate"));
    assert_eq!(
        event_kind_names(&events),
        ["StepStarted", "Failed"],
        "a rejected compound response must not hide a committed commentary event"
    );
    assert!(
        events
            .windows(2)
            .all(|pair| pair[1].sequence == pair[0].sequence + 1),
        "rejected response events must not contain an unobservable sequence gap"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.payload, RuntimeJournalPayload::Cancelled { .. }))
    );
    let session = runtime.inner.session.lock().await;
    assert_eq!(
        session.model_turn_status(ModelTurnId::new(2)),
        Some(ModelTurnStatus::Aborted)
    );
    let transcript_after = session.full_transcript_snapshot();
    assert_eq!(
        &transcript_after[..transcript_before.len()],
        transcript_before
    );
    assert!(matches!(
        transcript_after.last(),
        Some(crate::session::TranscriptItemSnapshot::UserMessage { text, .. })
            if text == "Repeat the same call id."
    ));
    assert_eq!(
        transcript_after.len(),
        transcript_before.len() + 1,
        "only the new user source may survive rejected tool-call admission"
    );
    assert_eq!(
        session.next_sequence(),
        events.last().expect("failed event should exist").sequence + 1
    );
}

#[tokio::test(flavor = "current_thread")]
async fn text_only_model_media_demotion_note_does_not_suggest_read_file() {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde";
    let step_with_png = |label: &str, text: &str| {
        let img = crate::UserMediaInput::png(label, PNG.to_vec(), 1, 1).expect("valid png");
        crate::StepInput::from_user_messages([
            crate::UserMessageInput::new(text, vec![img]).expect("valid media message")
        ])
        .expect("valid step input")
    };

    // 1. Text-only model demotes unsupported binary media without suggesting `read_file`.
    let text_only_caps = merry_llm::ModelCapabilities::new(true, true, false, true, None, None)
        .expect("valid caps")
        .with_media(merry_llm::MediaCapabilities {
            input_modalities: merry_llm::ModelModalities {
                text: true,
                ..Default::default()
            },
            ..Default::default()
        });
    let text_only_provider =
        RecordingModelProvider::with_script_and_capabilities(Vec::new(), text_only_caps);
    let text_only_runtime = Runtime::builder(session_id("runtime-text-only-media-demote"))
        .model_provider(Arc::new(text_only_provider.clone()), model_name())
        .build()
        .expect("runtime should build");
    text_only_runtime
        .step(
            step_with_png("shot.png", "describe this"),
            crate::StepContext::default(),
        )
        .expect("step starts")
        .collect::<Vec<_>>()
        .await;
    let req = &text_only_provider.recorded_requests()[0];
    let user_msg = req
        .messages()
        .iter()
        .rfind(|m| m.role() == merry_llm::ModelMessageRole::User)
        .expect("user message");
    assert!(!user_msg.content().has_media());
    let note = user_msg.content().as_text();
    assert!(note.contains("not directly supported by model"));
    assert!(note.contains("do not re-read as binary media"));
    assert!(note.contains("artifact_id"));
    assert!(!note.contains("read_file"));

    // 2. Historical media omitted for budget uses the budget-specific note without `read_file`.
    let budget_caps = merry_llm::ModelCapabilities::new(true, true, false, true, None, None)
        .expect("valid caps")
        .with_media(merry_llm::MediaCapabilities {
            input_modalities: merry_llm::ModelModalities {
                text: true,
                image: true,
                ..Default::default()
            },
            max_media_items_per_request: Some(1),
            ..Default::default()
        });
    let budget_provider =
        RecordingModelProvider::with_script_and_capabilities(Vec::new(), budget_caps);
    let budget_runtime = Runtime::builder(session_id("runtime-budget-media-demote"))
        .model_provider(Arc::new(budget_provider.clone()), model_name())
        .build()
        .expect("runtime should build");
    for (label, text) in [("old.png", "turn one"), ("new.png", "turn two")] {
        budget_runtime
            .step(step_with_png(label, text), crate::StepContext::default())
            .expect("step starts")
            .collect::<Vec<_>>()
            .await;
    }
    let second_req = &budget_provider.recorded_requests()[1];
    let first_user = second_req
        .messages()
        .iter()
        .find(|m| {
            m.role() == merry_llm::ModelMessageRole::User
                && m.content().as_text().contains("turn one")
        })
        .expect("historical user message");
    assert!(!first_user.content().has_media());
    let budget_note = first_user.content().as_text();
    assert!(budget_note.contains("omitted from active request"));
    assert!(budget_note.contains("stored as artifact_id"));
    assert!(!budget_note.contains("read_file"));
}
