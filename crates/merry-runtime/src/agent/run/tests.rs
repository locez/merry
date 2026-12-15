use super::{AgentEventStream, AgentEventStreamParts};
use crate::{
    AgentRunMessage, BeforeModelDecision, BeforeModelStepContext, HookDecision, HookInvocation,
    HookInvocationId, HookRequest, ToolExecutionOutcome,
};
use merry_core::{
    PendingToolCall, PendingToolCallBatch, SessionId, ToolCallArguments, ToolCallBatchId,
    ToolCallId, ToolName,
};
use merry_llm::GenerationConfig;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

fn sample_hook_invocation(seq: u64) -> HookInvocation {
    HookInvocation::new(
        HookInvocationId::from_sequence(seq),
        HookRequest::BeforeModelStep(BeforeModelStepContext {
            session_id: SessionId::new("run-epoch-test").expect("session id"),
            model_turn: 1,
            max_model_turns: 4,
            generation_config: GenerationConfig::default(),
            session_usage: None,
        }),
    )
}

fn sample_tool_batch(batch_id: &str, call_id: &str) -> PendingToolCallBatch {
    let call = PendingToolCall::new(
        ToolCallId::new(call_id).expect("call id"),
        ToolName::new("host_tool").expect("tool name"),
        ToolCallArguments::new(serde_json::Map::new()),
    );
    PendingToolCallBatch::new(
        ToolCallBatchId::new(batch_id).expect("batch id"),
        vec![call],
    )
    .expect("batch")
}

/// Directly verifies `AgentEventStream::next_message()` skips stale `HookInvocation(id_1)` and
/// `ToolInvocations(batch_1)` while parked across `epoch 0 -> 1`, latches `observed_*_epoch = 1`,
/// and allows `submit_hook_decision(id_2)` and `submit_bridge_tool_outcomes(batch_2)` to succeed.
///
/// Removing `self.observed_bridge_epoch = epoch` or `self.observed_hook_epoch = epoch` in
/// `AgentEventStream::next_message()` causes `submit_*` to fail with `NoPending*`.
#[tokio::test]
async fn next_message_skips_stale_handoffs_latches_new_epoch_and_submits_active_ids() {
    let (message_tx, message_rx) = mpsc::channel(8);
    let (_rate_tx, rate_rx) = watch::channel(None);
    let (bridge_tx, mut bridge_rx) = mpsc::channel(4);
    let (bridge_watch_tx, bridge_watch_rx) = watch::channel((0u64, None));
    let (hook_tx, mut hook_rx) = mpsc::channel(4);
    let (hook_watch_tx, hook_watch_rx) = watch::channel((0u64, None));

    let producer_handle = tokio::spawn(async { Ok(None) });
    let mut stream = AgentEventStream::new(AgentEventStreamParts {
        messages: ReceiverStream::new(message_rx),
        rate_updates: rate_rx,
        loop_token: CancellationToken::new(),
        producer_handle,
        bridge_sender: bridge_tx,
        bridge_watch: bridge_watch_rx,
        hook_sender: hook_tx,
        hook_watch: hook_watch_rx,
    });

    // 1. HookInvocation: park `next_message()` at epoch 0, then enqueue stale id_1 (epoch 0),
    //    bump watch to (1, Some(id_2)), and enqueue active id_2.
    let stale_hook = sample_hook_invocation(0);
    let active_hook = sample_hook_invocation(1);
    let active_hook_id = active_hook.id().clone();
    let msg_tx_hook = message_tx.clone();
    let hook_watch_tx_task = hook_watch_tx.clone();
    let hook_driver = tokio::spawn(async move {
        tokio::task::yield_now().await;
        hook_watch_tx_task.send_modify(|(_, slot)| *slot = Some(stale_hook.id().clone()));
        msg_tx_hook
            .send(AgentRunMessage::HookInvocation {
                invocation: stale_hook,
            })
            .await
            .expect("send stale hook");
        // Invalidate id_1 (epoch 0 -> 1) and enter active id_2 at epoch 1.
        hook_watch_tx_task.send_modify(|(epoch, slot)| {
            *slot = None;
            *epoch += 1;
        });
        hook_watch_tx_task.send_modify(|(_, slot)| *slot = Some(active_hook.id().clone()));
        msg_tx_hook
            .send(AgentRunMessage::HookInvocation {
                invocation: active_hook,
            })
            .await
            .expect("send active hook");

        // Ack the decision submitted for active_hook_id.
        let cmd = hook_rx.recv().await.expect("receive hook decision");
        assert_eq!(cmd.invocation_id, active_hook_id);
        let _ = cmd.ack_sender.send(Ok(()));
        hook_watch_tx_task.send_modify(|(epoch, slot)| {
            *slot = None;
            *epoch += 1;
        });
    });

    let received = stream
        .next_message()
        .await
        .expect("next_message succeeds")
        .expect("received active hook");
    let received_hook_id = match received {
        AgentRunMessage::HookInvocation { invocation } => invocation.id().clone(),
        other => panic!("expected active HookInvocation, got {other:?}"),
    };
    assert_eq!(received_hook_id, HookInvocationId::from_sequence(1));
    stream
        .submit_hook_decision(
            &received_hook_id,
            HookDecision::BeforeModelStep(BeforeModelDecision::continue_normally()),
        )
        .await
        .expect("must latch observed_hook_epoch = 1 and accept submit_hook_decision(id_2)");
    hook_driver.await.expect("hook driver joins");

    // 2. ToolInvocations: park `next_message()` at epoch 0, then enqueue stale batch_1 (epoch 0),
    //    bump watch to (1, Some(batch_2)), and enqueue active batch_2.
    let stale_batch = sample_tool_batch("batch-1", "call-1");
    let active_batch = sample_tool_batch("batch-2", "call-2");
    let active_batch_id = active_batch.id().clone();
    let msg_tx_tool = message_tx.clone();
    let bridge_watch_tx_task = bridge_watch_tx.clone();
    let tool_driver = tokio::spawn(async move {
        tokio::task::yield_now().await;
        bridge_watch_tx_task.send_modify(|(_, slot)| *slot = Some(stale_batch.id().clone()));
        msg_tx_tool
            .send(AgentRunMessage::ToolInvocations { batch: stale_batch })
            .await
            .expect("send stale batch");
        bridge_watch_tx_task.send_modify(|(epoch, slot)| {
            *slot = None;
            *epoch += 1;
        });
        bridge_watch_tx_task.send_modify(|(_, slot)| *slot = Some(active_batch.id().clone()));
        msg_tx_tool
            .send(AgentRunMessage::ToolInvocations {
                batch: active_batch,
            })
            .await
            .expect("send active batch");

        let cmd = bridge_rx.recv().await.expect("receive bridge outcomes");
        let _ = cmd.ack_sender.send(Ok(()));
        bridge_watch_tx_task.send_modify(|(epoch, slot)| {
            *slot = None;
            *epoch += 1;
        });
    });

    let received = stream
        .next_message()
        .await
        .expect("next_message succeeds")
        .expect("received active batch");
    let received_batch = match received {
        AgentRunMessage::ToolInvocations { batch } => batch,
        other => panic!("expected active ToolInvocations, got {other:?}"),
    };
    assert_eq!(received_batch.id(), &active_batch_id);
    stream
        .submit_bridge_tool_outcomes(
            received_batch.id(),
            vec![(
                ToolCallId::new("call-2").expect("id"),
                ToolExecutionOutcome::succeeded_text("ok"),
            )],
        )
        .await
        .expect(
            "must latch observed_bridge_epoch = 1 and accept submit_bridge_tool_outcomes(batch_2)",
        );
    tool_driver.await.expect("tool driver joins");

    drop(message_tx);
    drop(hook_watch_tx);
    drop(bridge_watch_tx);
}
