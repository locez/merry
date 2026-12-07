use crate::support::{
    events::{
        assert_no_artifact_recorded, assert_no_completion, assert_no_failed, event_kind_names,
        failed_code,
    },
    models::{
        ScriptedModelProvider, completed_event_with_finish, completed_outputs_event,
        completed_text_event, model_tool_call,
    },
    runtime::{collect_step, runtime_with_provider, runtime_with_scripted_provider},
};
use merry_core::RuntimeJournalPayload;
use merry_llm::{
    FinishReason, ModelError, ModelEvent, ModelOutput, ProviderErrorKind,
    testing::FakeModelProvider,
};

#[tokio::test(flavor = "current_thread")]
async fn provider_stream_error_emits_failed_without_step_completed() {
    let provider = FakeModelProvider::new(vec![Err(merry_llm::ModelError::provider(
        ProviderErrorKind::Protocol,
        "bad\u{7}provider\nmessage",
    ))]);
    let runtime = runtime_with_provider("provider-stream-error", provider);

    let events = collect_step(&runtime, "Stream failure.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Failed"]
    );
    assert_eq!(failed_code(&events), Some("model_protocol"));
    assert_no_artifact_recorded(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_stream_eof_before_completed_emits_failed() {
    let provider = FakeModelProvider::new(vec![Ok(ModelEvent::Started)]);
    let runtime = runtime_with_provider("provider-eof", provider);

    let events = collect_step(&runtime, "EOF before completion.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Failed"]
    );
    assert_eq!(failed_code(&events), Some("model_stream_eof"));
    assert_no_artifact_recorded(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_cancelled_stream_emits_cancelled_without_completion() {
    let provider = FakeModelProvider::new(vec![Err(merry_llm::ModelError::Cancelled)]);
    let runtime = runtime_with_provider("provider-cancelled", provider);

    let events = collect_step(&runtime, "Cancel in provider.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Cancelled"]
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event.payload, RuntimeJournalPayload::Cancelled { .. }))
    );
    assert_no_artifact_recorded(&events);
    assert_no_failed(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_completed_with_cancelled_finish_emits_cancelled_without_step_completed() {
    let provider = FakeModelProvider::new(vec![Ok(completed_event_with_finish(
        FinishReason::Cancelled,
    ))]);
    let runtime = runtime_with_provider("provider-finish-cancelled", provider);

    let events = collect_step(&runtime, "Finish cancelled.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Cancelled"]
    );
    assert_no_artifact_recorded(&events);
    assert_no_failed(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_completed_with_error_finish_emits_failed_without_step_completed() {
    let provider =
        FakeModelProvider::new(vec![Ok(completed_event_with_finish(FinishReason::Error))]);
    let runtime = runtime_with_provider("provider-finish-error", provider);

    let events = collect_step(&runtime, "Finish with error.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Failed"]
    );
    assert_eq!(failed_code(&events), Some("model_finish_error"));
    assert_no_artifact_recorded(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_completed_with_length_finish_emits_failed_without_step_completed() {
    let provider =
        FakeModelProvider::new(vec![Ok(completed_event_with_finish(FinishReason::Length))]);
    let runtime = runtime_with_provider("provider-finish-length", provider);

    let events = collect_step(&runtime, "Finish with length.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Failed"]
    );
    assert_eq!(failed_code(&events), Some("model_length"));
    assert_no_artifact_recorded(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_completed_with_blocked_finish_emits_policy_failure() {
    let provider =
        FakeModelProvider::new(vec![Ok(completed_event_with_finish(FinishReason::Blocked))]);
    let runtime = runtime_with_provider("provider-finish-blocked", provider);

    let events = collect_step(&runtime, "Finish blocked.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Failed"]
    );
    assert_eq!(failed_code(&events), Some("model_blocked"));
    assert_no_artifact_recorded(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_cancelled_kind_error_emits_cancelled_without_failed_or_completion() {
    let provider = FakeModelProvider::new(vec![Err(ModelError::provider(
        ProviderErrorKind::Cancelled,
        "provider cancelled request",
    ))]);
    let runtime = runtime_with_provider("provider-cancelled-kind", provider);

    let events = collect_step(&runtime, "Provider cancellation kind.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Cancelled"]
    );
    assert_no_artifact_recorded(&events);
    assert_no_failed(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_stop_with_multiple_outputs_emits_model_output_unsupported_failed() {
    let provider = FakeModelProvider::new(vec![Ok(completed_outputs_event(
        vec![ModelOutput::text("first"), ModelOutput::text("second")],
        FinishReason::Stop,
    ))]);
    let runtime = runtime_with_provider("provider-stop-multiple-outputs", provider);

    let events = collect_step(&runtime, "Return too many outputs.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Failed"]
    );
    assert_eq!(failed_code(&events), Some("model_output_unsupported"));
    assert_no_artifact_recorded(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_stop_with_tool_output_emits_model_output_unsupported_failed() {
    let provider = FakeModelProvider::new(vec![Ok(completed_outputs_event(
        vec![ModelOutput::tool_call(model_tool_call())],
        FinishReason::Stop,
    ))]);
    let runtime = runtime_with_provider("provider-stop-tool-output", provider);

    let events = collect_step(&runtime, "Return a tool output with stop.").await;

    assert_eq!(
        event_kind_names(&events),
        ["SessionStarted", "StepStarted", "Failed"]
    );
    assert_eq!(failed_code(&events), Some("model_output_unsupported"));
    assert_no_artifact_recorded(&events);
    assert_no_completion(&events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_stop_with_blank_text_fails_turn_without_poisoning_next_step() {
    let provider = ScriptedModelProvider::new(vec![
        vec![
            Ok(ModelEvent::OutputTextDelta {
                delta: " \n\t".to_owned(),
            }),
            Ok(completed_outputs_event(
                vec![ModelOutput::text(" \n\t")],
                FinishReason::Stop,
            )),
        ],
        vec![Ok(completed_text_event("recovered"))],
    ]);
    let runtime = runtime_with_scripted_provider("provider-stop-blank-text", provider);

    let first_events = collect_step(&runtime, "Return blank stop output.").await;
    assert_eq!(
        event_kind_names(&first_events),
        [
            "SessionStarted",
            "StepStarted",
            "AssistantOutputDelta",
            "Failed"
        ]
    );
    assert_eq!(failed_code(&first_events), Some("model_output_unsupported"));
    assert_no_artifact_recorded(&first_events);
    assert_no_completion(&first_events);

    let next_events = collect_step(&runtime, "Try again.").await;
    assert_eq!(
        event_kind_names(&next_events),
        ["StepStarted", "AssistantOutputRecorded", "StepCompleted"]
    );
    assert_no_failed(&next_events);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_stop_with_empty_outputs_reports_specific_diagnostics() {
    let provider = ScriptedModelProvider::new(vec![
        vec![Ok(completed_outputs_event(Vec::new(), FinishReason::Stop))],
        vec![
            Ok(ModelEvent::ReasoningTextDelta {
                delta: "thinking only".to_owned(),
            }),
            Ok(ModelEvent::Completed {
                response: merry_llm::ModelResponse::new(Vec::new(), FinishReason::Stop, None)
                    .with_reasoning(Some("thinking only".to_owned())),
            }),
        ],
        vec![
            Ok(ModelEvent::ReasoningTextDelta {
                delta: "streamed thinking without response reasoning".to_owned(),
            }),
            Ok(completed_outputs_event(Vec::new(), FinishReason::Stop)),
        ],
        vec![Ok(completed_text_event("recovered"))],
    ]);
    let runtime = runtime_with_scripted_provider("provider-stop-empty-outputs", provider);

    for (prompt, expected_message) in [
        (
            "Return empty stop.",
            "model stopped without returning any text output",
        ),
        (
            "Return reasoning-only stop.",
            "model stopped after reasoning without returning any text output",
        ),
        (
            "Return streamed-reasoning-only stop.",
            "model stopped after reasoning without returning any text output",
        ),
    ] {
        let events = collect_step(&runtime, prompt).await;
        let diagnostic = events
            .iter()
            .find_map(|event| match &event.payload {
                RuntimeJournalPayload::Failed { diagnostic } => Some(diagnostic),
                _ => None,
            })
            .expect("empty stop should fail");
        assert_eq!(diagnostic.code(), "model_output_unsupported");
        assert_eq!(diagnostic.message(), expected_message);
        assert_no_artifact_recorded(&events);
        assert_no_completion(&events);
    }

    let recovered_events = collect_step(&runtime, "Try again.").await;
    assert_eq!(
        event_kind_names(&recovered_events),
        ["StepStarted", "AssistantOutputRecorded", "StepCompleted"]
    );
    assert_no_failed(&recovered_events);
}
