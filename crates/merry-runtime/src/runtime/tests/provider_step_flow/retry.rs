use crate::{
    runtime::{
        Runtime,
        tests::support::{
            common::{
                collect_step, completed_event_with, event_kind_names, model_name, session_id,
            },
            model_provider::{RecordingModelProvider, ScriptedModelProviderResponse},
        },
    },
    session::{ModelTurnId, ModelTurnStatus},
};
use merry_core::RuntimeJournalPayload;
use merry_llm::{
    FinishReason, ModelError, ModelEvent, ModelOutput, ModelRetryPolicy, ProviderErrorKind,
};
use std::sync::Arc;

#[tokio::test(flavor = "current_thread")]
async fn model_retry_events_are_emitted_for_failure_before_output() {
    let provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::Stream(vec![
            Ok(ModelEvent::Started),
            Err(ModelError::provider(
                ProviderErrorKind::Unavailable,
                "stream interrupted",
            )),
        ]),
        ScriptedModelProviderResponse::Stream(vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "successful attempt".to_owned(),
            }),
            Ok(completed_event_with(
                vec![ModelOutput::text("successful attempt")],
                FinishReason::Stop,
            )),
        ]),
    ]);
    let runtime = Runtime::builder(session_id("runtime-model-retry-events"))
        .model_retry_policy(
            ModelRetryPolicy::new(
                true,
                3,
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(100),
                false,
            )
            .expect("valid retry policy"),
        )
        .model_provider(Arc::new(provider.clone()), model_name())
        .build()
        .expect("runtime should build");

    let events = collect_step(
        &runtime,
        "Retry provider stream.",
        crate::StepContext::default(),
    )
    .await;

    assert_eq!(provider.recorded_requests().len(), 2);
    assert_eq!(
        event_kind_names(&events),
        [
            "SessionStarted",
            "StepStarted",
            "ModelRetryAttemptStarted",
            "ModelRetryScheduled",
            "ModelRetryAttemptStarted",
            "AssistantOutputDelta",
            "AssistantOutputRecorded",
            "StepCompleted",
        ]
    );
    let text = events
        .iter()
        .find_map(|event| match &event.payload {
            RuntimeJournalPayload::AssistantOutputRecorded { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("assistant output should be recorded");
    assert_eq!(text, "successful attempt");
    let session = runtime.inner.session.lock().await;
    assert_eq!(
        session.model_turn_status(ModelTurnId::new(1)),
        Some(ModelTurnStatus::Completed)
    );
    assert_eq!(session.model_turn_status(ModelTurnId::new(2)), None);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_setup_retry_reuses_one_model_turn() {
    let provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::SetupError(ModelError::provider(
            ProviderErrorKind::Unavailable,
            "retry setup",
        )),
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![ModelOutput::text("setup retry succeeded")],
            FinishReason::Stop,
        ))]),
    ]);
    let runtime = Runtime::builder(session_id("runtime-setup-retry-turn"))
        .model_retry_policy(
            ModelRetryPolicy::new(
                true,
                2,
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(100),
                false,
            )
            .expect("valid retry policy"),
        )
        .model_provider(Arc::new(provider.clone()), model_name())
        .build()
        .expect("runtime should build");

    let events = collect_step(
        &runtime,
        "Retry setup with one turn.",
        crate::StepContext::default(),
    )
    .await;

    assert!(
        events
            .iter()
            .any(|event| matches!(event.payload, RuntimeJournalPayload::StepCompleted))
    );
    assert_eq!(provider.recorded_requests().len(), 2);
    let session = runtime.inner.session.lock().await;
    assert_eq!(
        session.model_turn_status(ModelTurnId::new(1)),
        Some(ModelTurnStatus::Completed)
    );
    assert_eq!(session.model_turn_status(ModelTurnId::new(2)), None);
}

#[tokio::test(flavor = "current_thread")]
async fn model_stream_failure_after_output_retries_and_discards_partial_draft() {
    let provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::Stream(vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "visible partial output".to_owned(),
            }),
            Err(ModelError::provider(
                ProviderErrorKind::Unavailable,
                "stream interrupted",
            )),
        ]),
        ScriptedModelProviderResponse::Stream(vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "recovered output".to_owned(),
            }),
            Ok(completed_event_with(
                vec![ModelOutput::text("recovered output")],
                FinishReason::Stop,
            )),
        ]),
    ]);
    let runtime = Runtime::builder(session_id("runtime-model-retry-after-output"))
        .model_retry_policy(
            ModelRetryPolicy::new(
                true,
                3,
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(100),
                false,
            )
            .expect("valid retry policy"),
        )
        .model_provider(Arc::new(provider.clone()), model_name())
        .build()
        .expect("runtime should build");

    let events = collect_step(
        &runtime,
        "Recover after mid-stream interruption.",
        crate::StepContext::default(),
    )
    .await;

    assert_eq!(provider.recorded_requests().len(), 2);
    assert_eq!(
        event_kind_names(&events),
        [
            "SessionStarted",
            "StepStarted",
            "ModelRetryAttemptStarted",
            "AssistantOutputDelta",
            "ModelRetryScheduled",
            "ModelRetryAttemptStarted",
            "AssistantOutputDelta",
            "AssistantOutputRecorded",
            "StepCompleted",
        ]
    );
    let recorded_text = events
        .iter()
        .find_map(|event| match &event.payload {
            RuntimeJournalPayload::AssistantOutputRecorded { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("recovered assistant output should be recorded");
    assert_eq!(recorded_text, "recovered output");
    assert_eq!(
        runtime
            .inner
            .session
            .lock()
            .await
            .model_turn_status(ModelTurnId::new(1)),
        Some(ModelTurnStatus::Completed)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn model_invalid_tool_call_after_commentary_retries_and_discards_partial_attempt() {
    let stale_call = merry_llm::ModelToolCall::new(
        merry_llm::ModelToolCallId::new("call_stale").expect("valid call id"),
        merry_core::ToolName::new("lookup").expect("valid tool name"),
        merry_llm::ToolArguments::try_from(serde_json::json!({ "query": "stale" }))
            .expect("valid arguments"),
    );
    let recovered_call = merry_llm::ModelToolCall::new(
        merry_llm::ModelToolCallId::new("call_recovered").expect("valid call id"),
        merry_core::ToolName::new("lookup").expect("valid tool name"),
        merry_llm::ToolArguments::try_from(serde_json::json!({ "query": "recovered" }))
            .expect("valid arguments"),
    );
    let provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::Stream(vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "stale commentary before truncated json".to_owned(),
            }),
            Ok(ModelEvent::ToolCallRequested { call: stale_call }),
            Err(ModelError::provider(
                ProviderErrorKind::InvalidToolCall,
                "function call arguments must be valid JSON: EOF while parsing an object",
            )),
        ]),
        ScriptedModelProviderResponse::Stream(vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "fresh commentary".to_owned(),
            }),
            Ok(ModelEvent::ToolCallRequested {
                call: recovered_call.clone(),
            }),
            Ok(completed_event_with(
                vec![
                    ModelOutput::text("fresh commentary"),
                    ModelOutput::tool_call(recovered_call.clone()),
                ],
                FinishReason::ToolCalls,
            )),
        ]),
    ]);
    let runtime = Runtime::builder(session_id("runtime-retry-invalid-tool-call-commentary"))
        .model_retry_policy(
            ModelRetryPolicy::new(
                true,
                3,
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(200),
                false,
            )
            .expect("valid retry policy"),
        )
        .model_provider(Arc::new(provider.clone()), model_name())
        .build()
        .expect("runtime should build");

    let events = collect_step(
        &runtime,
        "Retry truncated tool call after commentary.",
        crate::StepContext::default(),
    )
    .await;

    assert_eq!(provider.recorded_requests().len(), 2);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.payload, RuntimeJournalPayload::Failed { .. })),
        "retried turn should not fail: {events:?}"
    );
    assert!(events.iter().any(|event| matches!(
        &event.payload,
        RuntimeJournalPayload::ModelRetryScheduled {
            attempt: 1,
            next_attempt: 2,
            error_kind,
            ..
        } if error_kind == "invalid_tool_call"
    )));
    let recorded_text = events
        .iter()
        .find_map(|event| match &event.payload {
            RuntimeJournalPayload::AssistantOutputRecorded { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("retried commentary should be recorded");
    assert_eq!(recorded_text, "fresh commentary");
    let requested_ids = events
        .iter()
        .filter_map(|event| match &event.payload {
            RuntimeJournalPayload::ToolCallPending { call } => Some(call.id().as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(requested_ids, ["call_recovered"]);
}

fn runtime_with_fast_retry(
    session: &str,
    provider: RecordingModelProvider,
    max_attempts: usize,
) -> Runtime {
    Runtime::builder(session_id(session))
        .model_retry_policy(
            ModelRetryPolicy::new(
                true,
                max_attempts,
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(1),
                std::time::Duration::from_millis(200),
                false,
            )
            .expect("valid retry policy"),
        )
        .model_provider(Arc::new(provider), model_name())
        .build()
        .expect("runtime should build")
}

#[tokio::test(flavor = "current_thread")]
async fn model_empty_stop_after_reasoning_retries_and_recovers() {
    let provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::Stream(vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::ReasoningTextDelta {
                delta: "thinking before empty vllm stop".to_owned(),
            }),
            Ok(ModelEvent::Completed {
                response: merry_llm::ModelResponse::new(Vec::new(), FinishReason::Stop, None)
                    .with_reasoning(Some("thinking before empty vllm stop".to_owned())),
            }),
        ]),
        ScriptedModelProviderResponse::Stream(vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "recovered answer".to_owned(),
            }),
            Ok(completed_event_with(
                vec![ModelOutput::text("recovered answer")],
                FinishReason::Stop,
            )),
        ]),
    ]);
    let runtime = runtime_with_fast_retry("runtime-retry-empty-stop", provider.clone(), 3);

    let events = collect_step(
        &runtime,
        "Retry empty stop after reasoning.",
        crate::StepContext::default(),
    )
    .await;

    assert_eq!(provider.recorded_requests().len(), 2);
    assert_eq!(
        event_kind_names(&events),
        [
            "SessionStarted",
            "StepStarted",
            "ModelRetryAttemptStarted",
            "ReasoningOutputDelta",
            "ModelRetryScheduled",
            "ModelRetryAttemptStarted",
            "AssistantOutputDelta",
            "AssistantOutputRecorded",
            "StepCompleted",
        ]
    );
    let recorded_text = events
        .iter()
        .find_map(|event| match &event.payload {
            RuntimeJournalPayload::AssistantOutputRecorded { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("recovered answer should be recorded");
    assert_eq!(recorded_text, "recovered answer");
}

#[tokio::test(flavor = "current_thread")]
async fn model_empty_stop_after_reasoning_exhausts_retry_with_clear_diagnostic() {
    let empty_attempt = || {
        ScriptedModelProviderResponse::Stream(vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::ReasoningTextDelta {
                delta: "only thinking".to_owned(),
            }),
            Ok(ModelEvent::Completed {
                response: merry_llm::ModelResponse::new(Vec::new(), FinishReason::Stop, None)
                    .with_reasoning(Some("only thinking".to_owned())),
            }),
        ])
    };
    let provider = RecordingModelProvider::with_script(vec![empty_attempt(), empty_attempt()]);
    let runtime = runtime_with_fast_retry("runtime-exhaust-empty-stop", provider.clone(), 2);

    let events = collect_step(
        &runtime,
        "Exhaust retries on reasoning-only stop.",
        crate::StepContext::default(),
    )
    .await;

    assert_eq!(provider.recorded_requests().len(), 2);
    assert!(events.iter().any(|event| matches!(
        &event.payload,
        RuntimeJournalPayload::ModelRetryExhausted {
            attempts_run: 2,
            max_attempts: 2,
            error_kind,
        } if error_kind == "unavailable"
    )));
    let diagnostic = events
        .iter()
        .find_map(|event| match &event.payload {
            RuntimeJournalPayload::Failed { diagnostic } => Some(diagnostic),
            _ => None,
        })
        .expect("exhausted empty stop should fail");
    assert_eq!(diagnostic.code(), "model_output_unsupported");
    assert_eq!(
        diagnostic.message(),
        "model stopped after reasoning without returning any text output"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn permission_review_retries_transient_error_but_fails_fast_on_quota_exceeded() {
    use crate::{
        model_config::ModelProviderConfig,
        permission::{
            ModelBackedPermissionAdmissionSource, PermissionAdmissionContext,
            PermissionAdmissionDecision, PermissionAdmissionSource, parse_permission_request,
        },
    };
    use merry_core::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
    use tokio_util::sync::CancellationToken;

    let retry_policy = ModelRetryPolicy::new(
        true,
        2,
        std::time::Duration::from_millis(1),
        std::time::Duration::from_millis(1),
        std::time::Duration::from_secs(5),
        false,
    )
    .expect("valid policy")
    .with_quota_wait_enabled(true);

    let approve_json = r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"low","user_authorization":"medium","rationale":"safe read"}"#;
    let transient_provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::SetupError(ModelError::provider(
            ProviderErrorKind::Unavailable,
            "temporary gateway blip",
        )),
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![ModelOutput::text(approve_json)],
            FinishReason::Stop,
        ))]),
    ]);
    let source = ModelBackedPermissionAdmissionSource::from_config(ModelProviderConfig::new(
        Arc::new(transient_provider.clone()),
        model_name(),
        retry_policy,
    ))
    .expect("source should build");
    let pending = PendingToolCall::new(
        ToolCallId::new("call_perm_retry").expect("valid call id"),
        ToolName::new("request_permissions").expect("valid tool name"),
        ToolCallArguments::try_from(serde_json::json!({
            "reason": "run unit tests",
            "requested": {
                "network": true
            },
            "for_action": {
                "command": "cargo fetch",
                "cwd": null
            }
        }))
        .expect("valid arguments"),
    );
    let request = parse_permission_request(&pending).expect("valid permission request");
    let decision = source
        .review(
            request.clone(),
            PermissionAdmissionContext::new(CancellationToken::new()),
        )
        .await
        .expect("transient error should retry and approve");
    assert!(matches!(
        decision,
        PermissionAdmissionDecision::Approved { .. }
    ));
    assert_eq!(transient_provider.recorded_requests().len(), 2);

    // Even when parent policy enables quota_wait, permission review must strip it
    // so approval falls back to host/human review instead of hanging for hours.
    let quota_provider = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::SetupError(ModelError::provider(
            ProviderErrorKind::QuotaExceeded,
            "quota exhausted",
        )),
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![ModelOutput::text(approve_json)],
            FinishReason::Stop,
        ))]),
    ]);
    let quota_source = ModelBackedPermissionAdmissionSource::from_config(ModelProviderConfig::new(
        Arc::new(quota_provider.clone()),
        model_name(),
        retry_policy,
    ))
    .expect("source should build");
    assert!(
        quota_source
            .review(
                request,
                PermissionAdmissionContext::new(CancellationToken::new()),
            )
            .await
            .is_err(),
        "permission review must fail fast on QuotaExceeded"
    );
    assert_eq!(quota_provider.recorded_requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn auto_compaction_forwards_quota_wait_retry_events_and_resumes_turn() {
    use crate::{CitationCompactionPolicy, CompactionConfig, RuntimeModelRole};

    let valid_summary = "## Task State\n- Completed initial setup and confirmed workspace layout [turn 1].\n\n## Verified Facts\n- Confirmed test harness behavior and retained constraints [turn 2].";
    let primary = RecordingModelProvider::with_script(vec![ScriptedModelProviderResponse::Stream(
        vec![Ok(completed_event_with(
            vec![ModelOutput::text("third response after compaction")],
            FinishReason::Stop,
        ))],
    )]);
    let compactor = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::SetupError(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "quota exhausted during compaction",
            Some(std::time::Duration::from_secs(5)),
        )),
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![ModelOutput::text(valid_summary)],
            FinishReason::Stop,
        ))]),
    ]);
    let retry_policy = ModelRetryPolicy::disabled().with_quota_wait_enabled(true);
    let compaction = CompactionConfig::enabled(
        CitationCompactionPolicy::new(None, None, 1).expect("valid retention"),
    );
    let runtime = Runtime::builder(session_id("runtime-compaction-quota-wait"))
        .context_window_tokens(std::num::NonZeroU64::new(64_000).expect("non-zero"))
        .automatic_compaction(compaction)
        .model_retry_policy(retry_policy)
        .model_provider(Arc::new(primary), model_name())
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            Arc::new(compactor.clone()),
            model_name(),
        )
        .build()
        .expect("runtime should build");

    {
        let mut session = runtime.inner.session.lock().await;
        for text in [
            format!("covered ballast\n{}", "ballast ".repeat(24_000)),
            format!("retained tail\n{}", "tail ".repeat(6_400)),
        ] {
            let turn_id = session.begin_model_turn().expect("turn begins");
            session
                .record_user_message_body(turn_id, &text)
                .expect("user message records");
            session
                .close_model_response(turn_id, false)
                .expect("turn completes");
        }
    }
    let events = collect_step(&runtime, "turn 3", crate::StepContext::default()).await;

    assert_eq!(compactor.recorded_requests().len(), 2);
    assert!(
        events.iter().any(|event| matches!(
            &event.payload,
            RuntimeJournalPayload::ModelRetryScheduled {
                attempt: 1,
                next_attempt: 2,
                max_attempts: 0,
                error_kind,
                ..
            } if error_kind == "quota_exceeded"
        )),
        "compaction quota wait must emit ModelRetryScheduled: {events:?}"
    );
    assert!(events.iter().any(|event| matches!(
        event.payload,
        RuntimeJournalPayload::CompactionCompleted { .. }
    )));
    assert!(events.iter().any(|event| matches!(
        &event.payload,
        RuntimeJournalPayload::AssistantOutputRecorded { text }
            if text == "third response after compaction"
    )));
}

#[tokio::test]
async fn provider_step_runs_emergency_compaction_and_retries_once_on_context_overflow() {
    use crate::{CitationCompactionPolicy, CompactionConfig, RuntimeModelRole};

    let valid_summary = "## Task State\n- Summarized prior turns after overflow [turn 1].\n\n## Verified Facts\n- Preserved active context [turn 2].";
    let primary = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::SetupError(ModelError::provider(
            ProviderErrorKind::ContextLengthExceeded,
            "prompt is too long: exceeded context window",
        )),
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![ModelOutput::text("recovered after emergency compaction")],
            FinishReason::Stop,
        ))]),
    ]);
    let compactor =
        RecordingModelProvider::with_script(vec![ScriptedModelProviderResponse::Stream(vec![Ok(
            completed_event_with(vec![ModelOutput::text(valid_summary)], FinishReason::Stop),
        )])]);
    let compaction = CompactionConfig::enabled(
        CitationCompactionPolicy::new(None, None, 2).expect("valid policy"),
    );
    let runtime = Runtime::builder(session_id("runtime-emergency-compaction-retry"))
        .context_window_tokens(std::num::NonZeroU64::new(64_000).expect("non-zero"))
        .automatic_compaction(compaction)
        .model_provider(Arc::new(primary.clone()), model_name())
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            Arc::new(compactor.clone()),
            model_name(),
        )
        .build()
        .expect("runtime should build");

    {
        let mut session = runtime.inner.session.lock().await;
        for text in [
            format!("turn one history {}", "alpha ".repeat(1200)),
            format!("turn two history {}", "beta ".repeat(800)),
        ] {
            let turn_id = session.begin_model_turn().expect("turn begins");
            session
                .record_user_message_body(turn_id, &text)
                .expect("user message records");
            session
                .close_model_response(turn_id, false)
                .expect("turn completes");
        }
    }

    let events = collect_step(&runtime, "turn 3 prompt", crate::StepContext::default()).await;
    assert_eq!(
        primary.recorded_requests().len(),
        2,
        "must retry once after compaction"
    );
    assert_eq!(
        compactor.recorded_requests().len(),
        1,
        "must run one emergency compaction pass"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.payload, RuntimeJournalPayload::CompactionCompleted { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        RuntimeJournalPayload::AssistantOutputRecorded { text } if text == "recovered after emergency compaction"
    )));
    let user_turn3_count = runtime
        .inner
        .session
        .lock()
        .await
        .provider_transcript_snapshot()
        .iter()
        .filter(|item| matches!(item, crate::session::TranscriptItemSnapshot::UserMessage { text, .. } if text == "turn 3 prompt"))
        .count();
    assert_eq!(
        user_turn3_count, 1,
        "user message must be recorded exactly once after rollback+reopen"
    );
}

#[tokio::test]
async fn provider_step_rolls_back_user_turn_when_emergency_compaction_cannot_shrink() {
    use crate::{CitationCompactionPolicy, CompactionConfig};

    let primary = RecordingModelProvider::with_script(vec![
        ScriptedModelProviderResponse::SetupError(ModelError::provider(
            ProviderErrorKind::ContextLengthExceeded,
            "prompt is too long: single turn exceeds window",
        )),
        ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
            vec![ModelOutput::text("must not retry unrecoverable overflow")],
            FinishReason::Stop,
        ))]),
    ]);
    let runtime = Runtime::builder(session_id("runtime-emergency-compaction-rollback"))
        .context_window_tokens(std::num::NonZeroU64::new(64_000).expect("non-zero"))
        .automatic_compaction(CompactionConfig::enabled(
            CitationCompactionPolicy::default(),
        ))
        .model_provider(Arc::new(primary.clone()), model_name())
        .build()
        .expect("runtime should build");

    let events = collect_step(
        &runtime,
        "huge uncompressible prompt",
        crate::StepContext::default(),
    )
    .await;
    assert_eq!(
        primary.recorded_requests().len(),
        1,
        "must not retry when nothing can be compacted"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.payload, RuntimeJournalPayload::CompactionStarted)),
        "must not start compaction when no compressible window exists"
    );
    assert!(
        events.iter().any(|e| matches!(
            &e.payload,
            RuntimeJournalPayload::Failed { diagnostic } if diagnostic.code() == "model_context_length_exceeded"
        )),
        "must emit model_context_length_exceeded: {events:?}"
    );
    let session = runtime.inner.session.lock().await;
    assert_eq!(
        session.user_message_count(),
        0,
        "failed turn user message must be rolled back"
    );
    assert!(session.provider_transcript_snapshot().is_empty());
}
