use crate::{
    runtime::{
        Runtime,
        tests::support::{
            common::{
                completed_event_with, event_kind_names, model_name, model_tool_call, session_id,
            },
            model_provider::{RecordingModelProvider, ScriptedModelProviderResponse},
        },
    },
    session::{ModelTurnId, ModelTurnStatus},
};
use futures_util::StreamExt;
use merry_core::RuntimeJournalPayload;
use merry_llm::{FinishReason, ModelOutput};
use std::{num::NonZeroUsize, sync::Arc};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "current_thread")]
async fn cancellation_after_atomic_tool_response_preserves_awaiting_turn() {
    let call = model_tool_call("reduced-before-cancel");
    let provider =
        RecordingModelProvider::with_script(vec![ScriptedModelProviderResponse::Stream(vec![Ok(
            completed_event_with(
                vec![
                    ModelOutput::text("Tool commentary."),
                    ModelOutput::tool_call(call),
                ],
                FinishReason::ToolCalls,
            ),
        )])]);
    let runtime = Runtime::builder(session_id("runtime-reduced-tool-response-cancel"))
        .event_buffer_size(NonZeroUsize::new(1).expect("non-zero event buffer"))
        .model_provider(Arc::new(provider), model_name())
        .build()
        .expect("runtime should build");
    let token = CancellationToken::new();
    let mut stream = runtime
        .step(
            crate::StepInput::user_text("Request a tool call.").expect("valid input"),
            crate::StepContext::new(token.clone()),
        )
        .expect("step should start");

    assert!(matches!(
        stream.next().await.expect("session start event").payload,
        RuntimeJournalPayload::SessionStarted
    ));
    assert!(matches!(
        stream.next().await.expect("step start event").payload,
        RuntimeJournalPayload::StepStarted
    ));
    assert!(matches!(
        stream.next().await.expect("rate reset event").payload,
        RuntimeJournalPayload::ModelOutputRateUpdated { rate: None }
    ));
    let commentary = stream.next().await.expect("commentary event");
    assert!(matches!(
        commentary.payload,
        RuntimeJournalPayload::AssistantOutputRecorded { .. }
    ));
    token.cancel();
    let remaining = stream.collect::<Vec<_>>().await;

    assert_eq!(
        event_kind_names(&remaining),
        ["ToolCallPending"],
        "the already-committed response must drain without retroactive cancellation"
    );
    assert!(
        remaining[0].sequence == commentary.sequence + 1,
        "the atomic response batch must preserve contiguous sequences"
    );
    assert_eq!(runtime.pending_tool_calls().await.len(), 1);
    assert_eq!(
        runtime
            .inner
            .session
            .lock()
            .await
            .model_turn_status(ModelTurnId::new(1)),
        Some(ModelTurnStatus::AwaitingToolResults)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn provider_step_persists_and_replays_reasoning_replay_blocks_across_reload() {
    use crate::runtime::tests::support::common::collect_step;
    use merry_core::{ToolCallResult, ToolOutput};
    use merry_llm::{ModelEvent, ModelInputItem, ModelResponse, ReasoningReplayBlock};

    let temp = tempfile::tempdir().expect("tempdir");
    let store = crate::FileSessionStore::new(temp.path());
    let sid = session_id("runtime-reasoning-replay-reload");
    let call = model_tool_call("call-replay-e2e");
    let blocks = vec![
        ReasoningReplayBlock::SignedThinking {
            text: "inspect before calling".to_owned(),
            signature: "opaque-sig-secret".to_owned(),
        },
        ReasoningReplayBlock::ToolCallSignature {
            call_id: call.id().clone(),
            signature: "opaque-tool-sig".to_owned(),
        },
    ];
    let provider1 =
        RecordingModelProvider::with_script(vec![ScriptedModelProviderResponse::Stream(vec![Ok(
            ModelEvent::Completed {
                response: ModelResponse::new(
                    vec![ModelOutput::tool_call(call.clone())],
                    FinishReason::ToolCalls,
                    None,
                )
                .with_reasoning_replay(blocks.clone()),
            },
        )])]);
    let runtime1 = Runtime::builder(sid.clone())
        .session_store(store.clone())
        .model_provider(Arc::new(provider1), model_name())
        .build()
        .expect("runtime1 builds");

    collect_step(&runtime1, "Run tool", crate::StepContext::default()).await;
    let pending = runtime1
        .pending_tool_calls()
        .await
        .into_iter()
        .next()
        .expect("pending tool call");
    runtime1
        .submit_tool_result(
            ToolCallResult::succeeded(pending.id().clone()),
            ToolOutput::text("tool ok"),
        )
        .await
        .expect("tool result commits durable savepoint");

    let provider2 =
        RecordingModelProvider::with_script(vec![ScriptedModelProviderResponse::Stream(vec![Ok(
            completed_event_with(vec![ModelOutput::text("all done")], FinishReason::Stop),
        )])]);
    let runtime2 = Runtime::builder(sid)
        .model_provider(Arc::new(provider2.clone()), model_name())
        .resume_from_store(store)
        .await
        .expect("runtime2 resumes");

    runtime2
        .step(
            crate::StepInput::no_new_user_input(),
            crate::StepContext::default(),
        )
        .expect("continuation step starts")
        .collect::<Vec<_>>()
        .await;

    let requests = provider2.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].input().iter().any(|item| matches!(
        item,
        ModelInputItem::Reasoning(r) if r.text().is_empty() && r.replay_blocks() == blocks.as_slice()
    )));
    let ui_transcript = runtime2
        .session_transcript()
        .await
        .expect("session transcript loads");
    assert!(
        !format!("{ui_transcript:?}").contains("opaque-sig-secret"),
        "UI/SDK transcript projection must never expose opaque replay signatures"
    );
}
