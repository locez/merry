use crate::{PendingProvider, agent, bridge_tool, model_name, session_id, text_provider};
use merry::{
    AgentBuilder, AgentError, AgentLoopStatus, HookSubscriptions, RuntimeEvent,
    binding::OwnedAgentRunMessage,
    runtime::{AgentRunMessage, RuntimeAgentError, ToolExecutionOutcome},
};
use merry_core::ToolName;
use merry_llm::{
    FinishReason, ModelEvent, ModelOutput, ModelResponse, ModelToolCall, ModelToolCallId,
    ToolArguments, testing::FakeModelProvider,
};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn interactive_run_exposes_shared_handles_and_public_events() {
    let agent = agent(text_provider("interactive"));
    let run = agent.start_session().expect("session run should start");
    let (mut events, input, control) = run.split();

    let first = tokio::time::timeout(std::time::Duration::from_secs(1), events.next_event())
        .await
        .expect("interactive run should announce its initial state")
        .expect("interactive stream should remain healthy")
        .expect("interactive stream should remain open");
    assert!(matches!(first, RuntimeEvent::AgentRunStateChanged { .. }));

    input
        .submit("say hello")
        .await
        .expect("interactive input should be accepted");
    let saw_output = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while let Some(event) = events
            .next_event()
            .await
            .expect("interactive stream should remain healthy")
        {
            if matches!(
                event,
                RuntimeEvent::AssistantMessage { ref text, .. } if text == "interactive"
            ) {
                return true;
            }
        }
        false
    })
    .await
    .expect("interactive run should emit model output");
    assert!(saw_output);

    control
        .close()
        .await
        .expect("interactive run should close cleanly");
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        events.wait_until_closed(),
    )
    .await
    .expect("interactive stream should reach its closed state")
    .expect("interactive stream should close cleanly");
}

#[tokio::test]
async fn interactive_facade_uses_the_same_ordered_bridge_batch_contract() {
    let first_call = ModelToolCall::new(
        ModelToolCallId::new("interactive-call-1").expect("test call id should be valid"),
        ToolName::new("bridge_lookup").expect("bridge tool name should be valid"),
        ToolArguments::try_from(json!({"key": "first"}))
            .expect("bridge arguments should be an object"),
    );
    let second_call = ModelToolCall::new(
        ModelToolCallId::new("interactive-call-2").expect("test call id should be valid"),
        ToolName::new("bridge_lookup").expect("bridge tool name should be valid"),
        ToolArguments::try_from(json!({"key": "second"}))
            .expect("bridge arguments should be an object"),
    );
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![
                    ModelOutput::tool_call(first_call),
                    ModelOutput::tool_call(second_call),
                ],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("interactive bridge complete")],
                FinishReason::Stop,
                None,
            ),
        })],
    ]));
    let agent = AgentBuilder::new(session_id("interactive-bridge-facade"))
        .model_provider(provider, model_name())
        .allow_bridge_tools()
        .register_tool(bridge_tool())
        .build()
        .expect("interactive bridge agent should build");
    let run = agent
        .start_session()
        .expect("session bridge run should start");
    let (mut stream, input, control) = run.split();

    let _ = stream
        .next_event()
        .await
        .expect("initial interactive message should be readable")
        .expect("interactive stream should remain open");
    input
        .submit("resolve both bridge calls")
        .await
        .expect("interactive input should be accepted");

    let batch = loop {
        let message =
            tokio::time::timeout(std::time::Duration::from_secs(1), stream.next_message())
                .await
                .expect("interactive bridge batch should be emitted")
                .expect("interactive stream should remain healthy")
                .expect("interactive stream should remain open");
        match message {
            AgentRunMessage::Event(_) => {}
            AgentRunMessage::ToolInvocations { batch } => break batch,
            _ => panic!("unexpected future message variant"),
        }
    };
    assert_eq!(
        batch
            .calls()
            .iter()
            .map(|invocation| invocation.id().as_str())
            .collect::<Vec<_>>(),
        ["interactive-call-1", "interactive-call-2"]
    );

    let results = batch
        .calls()
        .iter()
        .rev()
        .map(|invocation| {
            (
                invocation.id().clone(),
                ToolExecutionOutcome::succeeded_text(format!("result for {}", invocation.name())),
            )
        })
        .collect();
    stream
        .submit_bridge_tool_outcomes(batch.id(), results)
        .await
        .expect("complete interactive bridge batch should be accepted");

    let mut finished = 0;
    let mut saw_final_output = false;
    loop {
        let Some(message) =
            tokio::time::timeout(std::time::Duration::from_secs(1), stream.next_message())
                .await
                .expect("interactive continuation should not deadlock")
                .expect("interactive stream should remain healthy")
        else {
            break;
        };
        match message {
            AgentRunMessage::Event(event) => match event {
                RuntimeEvent::ToolCallFinished { .. } => finished += 1,
                RuntimeEvent::AssistantMessage { text, .. }
                    if text == "interactive bridge complete" =>
                {
                    saw_final_output = true
                }
                RuntimeEvent::AgentRunStateChanged { .. } if saw_final_output => break,
                _ => {}
            },
            AgentRunMessage::ToolInvocations { .. } => {
                panic!("interactive emitted a second handoff before continuation completed")
            }
            _ => panic!("unexpected future interactive message variant"),
        }
    }
    assert_eq!(finished, 2);
    assert!(saw_final_output);

    control
        .close()
        .await
        .expect("interactive bridge run should close");
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        stream.wait_until_closed(),
    )
    .await
    .expect("interactive stream should close")
    .expect("interactive stream should close cleanly");
}

#[tokio::test]
async fn owned_session_run_split_handles_lifecycle_and_returns_run_closed_on_result() {
    let agent = agent(text_provider("owned-session-reply"));
    let run = agent
        .start_session_owned()
        .expect("owned session run should start");
    let (mut stream, input, control) = run.split();

    let first = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next_message())
        .await
        .expect("initial state should arrive")
        .expect("stream should be healthy")
        .expect("stream should be open");
    assert!(matches!(
        first,
        OwnedAgentRunMessage::Event(ref ev) if matches!(**ev, RuntimeEvent::AgentRunStateChanged { .. })
    ));

    input
        .submit("hello owned session")
        .await
        .expect("submit should succeed");

    let saw_reply = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while let Some(msg) = stream.next_message().await.expect("stream healthy") {
            if let OwnedAgentRunMessage::Event(ev) = msg
                && matches!(*ev, RuntimeEvent::AssistantMessage { ref text, .. } if text == "owned-session-reply")
            {
                return true;
            }
        }
        false
    })
    .await
    .expect("reply should arrive");
    assert!(saw_reply);

    control.close().await.expect("control close should succeed");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while stream
            .next_message()
            .await
            .expect("drain cleanly")
            .is_some()
        {}
    })
    .await
    .expect("stream should drain to EOF");

    let err = stream
        .result()
        .await
        .expect_err("session run has no bounded terminal result");
    assert!(matches!(
        err,
        AgentError::Run {
            source: RuntimeAgentError::RunClosed
        }
    ));
}

#[tokio::test]
async fn owned_bounded_stream_cancel_and_wait_until_closed_preserves_cancelled_result() {
    let agent = agent(Arc::new(PendingProvider::new()));
    let run = agent
        .stream_with_owned_tool_handoff("wait until cancelled", None, None)
        .expect("owned bounded run should start");
    let (mut stream, _input, _control) = run.split();

    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        stream.cancel_and_wait_until_closed(),
    )
    .await
    .expect("cancel_and_wait_until_closed should settle")
    .expect("cancel_and_wait_until_closed should succeed");

    let first = stream.result().await.expect(
        "bounded stream must still project cancelled RunResult after cancel_and_wait_until_closed",
    );
    assert!(matches!(first.status(), AgentLoopStatus::Cancelled { .. }));
    let second = stream.result().await.expect("result should be idempotent");
    assert_eq!(second, first);
}

#[tokio::test]
async fn owned_stream_terminal_error_marks_stream_ended_for_subsequent_next_and_result() {
    let agent = AgentBuilder::new(session_id("owned-terminal-err"))
        .model_provider(text_provider("unreachable"), model_name())
        .bridge_hook_subscriptions(HookSubscriptions::none().with_before_model_step(true))
        .build()
        .expect("agent should build");
    let mut run = agent
        .stream_with_owned_tool_handoff("trigger hook failure", None, None)
        .expect("owned run should start");

    let invocation = loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(1), run.next_message())
            .await
            .expect("hook invocation should arrive")
            .expect("stream healthy before hook failure")
            .expect("stream open");
        if let OwnedAgentRunMessage::HookInvocation { invocation } = msg {
            break invocation;
        }
    };
    run.fail_hook_invocation(invocation.id(), "policy backend down".to_owned())
        .await
        .expect("fail_hook_invocation should be accepted");

    let terminal_err = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            match run.next_message().await {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("expected terminal hook failure error, got EOF"),
                Err(err) => break err,
            }
        }
    })
    .await
    .expect("terminal error should arrive");
    assert_eq!(terminal_err.diagnostic_code(), "hook_failed");

    assert!(
        run.next_message()
            .await
            .expect("subsequent next_message after terminal error returns EOF")
            .is_none()
    );
    let result_err = run
        .result()
        .await
        .expect_err("result after terminal error must not claim AgentRunNotFinished");
    assert!(matches!(
        result_err,
        AgentError::Run {
            source: RuntimeAgentError::RunClosed
        }
    ));
}
