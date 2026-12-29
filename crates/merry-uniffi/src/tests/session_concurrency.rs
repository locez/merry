//! Concurrency and validation tests for unified `MerryAgentRun` split handles.

use super::headless_sdk::{MockOpenAiServer, MockReply, mock_provider, sse_text_turn};
use crate::{AgentRunMessage, MerryAgentBuilder, MerryErrorDomainKind, MerryFfiError};
use std::sync::Arc;
use tokio::sync::oneshot;

#[tokio::test]
async fn session_run_supports_concurrent_steer_and_interrupt_while_next_message_awaits() {
    let (base_url, hang_notify) = MockOpenAiServer::start(vec![
        MockReply::Hang,
        MockReply::Sse(sse_text_turn("Recovered after steer and interrupt.")),
    ])
    .await;

    let builder = MerryAgentBuilder::new("uniffi-concurrent-steer".to_owned()).expect("builder");
    builder
        .set_provider(mock_provider(base_url))
        .expect("provider");
    let agent = builder.build_sync().expect("build agent");
    let session = agent.start_session().expect("start session");

    // Blank save_session path must fail fast with a Config diagnostic.
    let blank_err = session
        .save_session(Some("   ".to_owned()))
        .await
        .expect_err("blank save_session path must fail");
    assert!(matches!(
        blank_err,
        MerryFfiError::Diagnostic {
            domain: MerryErrorDomainKind::Config,
            ..
        }
    ));

    session
        .submit_input("start hanging turn".to_owned(), Vec::new(), None)
        .await
        .expect("submit initial turn");

    let (idle_tx, idle_rx) = oneshot::channel();
    let (recovery_tx, recovery_rx) = oneshot::channel();
    let reader_session = Arc::clone(&session);

    let reader = tokio::spawn(async move {
        let mut idle_tx = Some(idle_tx);
        let mut recovery_tx = Some(recovery_tx);
        let mut saw_running_model = false;
        let mut saw_interrupting = false;
        while let Some(msg) = reader_session
            .next_message()
            .await
            .expect("next_message healthy")
        {
            if let AgentRunMessage::Event { event_json } = msg {
                if event_json.contains(r#""type":"agent_run_state_changed""#)
                    && event_json.contains(r#""state":"running_model""#)
                {
                    saw_running_model = true;
                } else if event_json.contains(r#""type":"agent_run_state_changed""#)
                    && event_json.contains(r#""state":"interrupting""#)
                {
                    saw_interrupting = true;
                } else if saw_running_model
                    && saw_interrupting
                    && event_json.contains(r#""state":"waiting_for_input""#)
                {
                    if let Some(tx) = idle_tx.take() {
                        let _ = tx.send(());
                    }
                } else if event_json.contains("Recovered after steer and interrupt.") {
                    if let Some(tx) = recovery_tx.take() {
                        let _ = tx.send(());
                    }
                    break;
                }
            }
        }
    });

    // Wait until the model request is actually in flight while `reader` holds `stream_state`.
    hang_notify.notified().await;

    // Both `steer_input` (via `AgentInput`) and `interrupt` (via `AgentControl`) must succeed
    // concurrently without blocking on `stream_state`.
    let steered = session
        .steer_input("redirect mid-flight".to_owned(), Vec::new())
        .await
        .expect("steer_input must not contend with next_message");
    assert_eq!(steered.text, "redirect mid-flight");

    session
        .interrupt()
        .await
        .expect("interrupt must not contend with next_message");

    tokio::time::timeout(std::time::Duration::from_secs(5), idle_rx)
        .await
        .expect("session should return to waiting_for_input after interrupt")
        .expect("reader did not drop idle channel");

    // Interrupting with pending queued input pauses the queue; flushing dispatches it cleanly.
    let snap = session.input_snapshot().await.expect("input_snapshot");
    assert!(snap.paused);
    assert_eq!(snap.items.len(), 1);
    assert_eq!(snap.items[0].text, "redirect mid-flight");
    session.flush().await.expect("flush paused steered input");

    tokio::time::timeout(std::time::Duration::from_secs(5), recovery_rx)
        .await
        .expect("session should complete flushed steered turn")
        .expect("reader did not drop recovery channel");

    session.close().await.expect("close session");
    reader.await.expect("reader task joined cleanly");
    agent.close().await.expect("close agent");
}
