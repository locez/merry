use super::{
    CapturingChildFactory, GatedTextFactory, assert_no_noisy_keys, manager, outcome_json,
    pending_call,
};
use crate::subagent::tools::SUBAGENT_INVALID_ARGUMENTS_CODE;
use crate::{
    Agent, ChildAgentFactory, ChildAgentInput, RuntimeError, SubagentResultView,
    SubagentStatusLabel, SubagentStatusView, SubagentTaskSpec, ToolExecutionContext,
    ToolExecutionError, ToolExecutor, WaitSubagentsOutput, WaitSubagentsToolOutput,
    subagent::tools::{CancelSubagentsExecutor, WaitSubagentsExecutor},
    subagent::{
        CANCEL_SUBAGENTS_TOOL_NAME, WAIT_SUBAGENTS_TOOL_NAME, completion_notification_text,
    },
};
use merry_core::{ErrorInfo, ModelUsage, SubagentId, SubagentTaskId, ToolCallResultStatus};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "current_thread")]
async fn wait_tool_returns_slim_status_output() {
    let manager = manager(Arc::new(CapturingChildFactory::default()));
    let spawn = manager
        .spawn(
            vec![SubagentTaskSpec::new("Stay queued for wait.", Some(2)).expect("valid task")],
            Some(0),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let executor = WaitSubagentsExecutor::new(manager);
    let call = pending_call(
        WAIT_SUBAGENTS_TOOL_NAME,
        json!({
            "agent_ids": [spawn.spawned[0].agent_id],
            "timeout_secs": 0
        }),
    );

    let outcome = executor
        .execute(call, ToolExecutionContext::default())
        .await
        .expect("wait execution should succeed");
    let payload = outcome_json(&outcome);
    assert_no_noisy_keys(&payload);
    let output: WaitSubagentsToolOutput =
        serde_json::from_value(payload.clone()).expect("wait output is structured");

    assert_eq!(output.agents.len(), 1);
    assert_eq!(output.agents[0].status, SubagentStatusLabel::Queued);
    assert_eq!(payload["timed_out"], true);
    assert_eq!(payload["terminal"], false);
    assert_eq!(
        payload["pending_agent_ids"].as_array().map(Vec::len),
        Some(1)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_tool_returns_slim_cancelled_status_output_and_acknowledges_wait_default() {
    let mgr = manager(Arc::new(CapturingChildFactory::default()));
    let spawn = mgr
        .spawn(
            vec![SubagentTaskSpec::new("Cancel queued child.", Some(2)).expect("valid task")],
            Some(0),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let cancel_executor = CancelSubagentsExecutor::new(mgr.clone());
    let call = pending_call(
        CANCEL_SUBAGENTS_TOOL_NAME,
        json!({
            "agent_ids": [spawn.spawned[0].agent_id]
        }),
    );

    let outcome = cancel_executor
        .execute(call, ToolExecutionContext::default())
        .await
        .expect("cancel execution should succeed");
    let payload = outcome_json(&outcome);
    assert_no_noisy_keys(&payload);
    let output: WaitSubagentsToolOutput =
        serde_json::from_value(payload).expect("cancel output is structured");

    assert_eq!(output.agents.len(), 1);
    assert_eq!(output.agents[0].status, SubagentStatusLabel::Cancelled);
    assert_eq!(
        output.agents[0].error.as_ref().map(ErrorInfo::code),
        Some("subagent_cancelled")
    );

    // Subsequent wait_subagents({}) must treat the cancelled child as already acknowledged.
    let wait_outcome = WaitSubagentsExecutor::new(mgr)
        .execute(
            pending_call(WAIT_SUBAGENTS_TOOL_NAME, json!({})),
            ToolExecutionContext::default(),
        )
        .await
        .expect("wait_default after cancel succeeds");
    let wait_out: WaitSubagentsToolOutput =
        serde_json::from_value(outcome_json(&wait_outcome)).expect("wait output parses");
    assert!(wait_out.terminal);
    assert!(!wait_out.timed_out);
    assert!(wait_out.agents.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn provider_input_shape_errors_return_failed_outcome() {
    let executor = WaitSubagentsExecutor::new(manager(Arc::new(CapturingChildFactory::default())));
    for args in [
        json!({ "agent_ids": [] }),
        json!({ "agent_ids": ["agent-1"], "unexpected": true }),
        json!({ "agent_ids": ["agent-1"], "timeout_ms": 0 }),
    ] {
        let call = pending_call(WAIT_SUBAGENTS_TOOL_NAME, args);
        let outcome = executor
            .execute(call, ToolExecutionContext::default())
            .await
            .expect("invalid provider-visible input should resolve as failed outcome");
        let diagnostic = outcome
            .diagnostic()
            .expect("failed input should include diagnostic");
        let payload = outcome_json(&outcome);

        assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
        assert_eq!(diagnostic.code(), SUBAGENT_INVALID_ARGUMENTS_CODE);
        assert_eq!(payload["tool"], WAIT_SUBAGENTS_TOOL_NAME);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn wait_tool_without_timeout_honors_cancellation() {
    let manager = manager(Arc::new(CapturingChildFactory::default()));
    let spawn = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Stay queued until cancellation.", Some(2))
                    .expect("valid task"),
            ],
            Some(0),
            CancellationToken::new(),
        )
        .await
        .expect("spawn should succeed");
    let executor = WaitSubagentsExecutor::new(manager);
    let call = pending_call(
        WAIT_SUBAGENTS_TOOL_NAME,
        json!({
            "agent_ids": [spawn.spawned[0].agent_id],
            "mode": "all"
        }),
    );
    let token = CancellationToken::new();
    token.cancel();

    let error = executor
        .execute(call, ToolExecutionContext::new(token))
        .await
        .expect_err("pre-cancelled wait should not resolve");

    assert!(matches!(error, ToolExecutionError::Cancelled));
}

#[tokio::test(flavor = "current_thread")]
async fn wait_tool_handles_u64_max_timeout_secs_without_instant_overflow() {
    let release = CancellationToken::new();
    release.cancel();
    let mgr = manager(Arc::new(GatedTextFactory::new(
        release,
        vec!["immediate completion"],
    )));
    let spawn = mgr
        .spawn(
            vec![SubagentTaskSpec::new("Complete immediately.", Some(2)).expect("valid task")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let executor = WaitSubagentsExecutor::new(mgr);
    let call = pending_call(
        WAIT_SUBAGENTS_TOOL_NAME,
        json!({
            "agent_ids": [spawn.spawned[0].agent_id],
            "timeout_secs": u64::MAX
        }),
    );

    let outcome = executor
        .execute(call, ToolExecutionContext::default())
        .await
        .expect("u64::MAX timeout_secs must not panic");
    let output: WaitSubagentsToolOutput =
        serde_json::from_value(outcome_json(&outcome)).expect("wait output parses");
    assert!(output.terminal);
    assert!(!output.timed_out);
    assert_eq!(
        output.agents[0].conclusion.as_deref(),
        Some("immediate completion")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn wait_subagents_omitted_agent_ids_covers_unacknowledged_race_empty_and_zero_timeout() {
    struct FastAndGatedFactory {
        release_second: CancellationToken,
        counter: std::sync::atomic::AtomicUsize,
    }

    impl ChildAgentFactory for FastAndGatedFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let idx = self
                .counter
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let release = if idx == 0 {
                let immediate = CancellationToken::new();
                immediate.cancel();
                immediate
            } else {
                self.release_second.clone()
            };
            let reply = if idx == 0 {
                "fast child finished first"
            } else {
                "slow child finished after release"
            };
            GatedTextFactory::new(release, vec![reply]).build_child(input)
        }
    }

    let release_second = CancellationToken::new();
    let mgr = manager(Arc::new(FastAndGatedFactory {
        release_second: release_second.clone(),
        counter: std::sync::atomic::AtomicUsize::new(0),
    }));
    let wait_executor = WaitSubagentsExecutor::new(mgr.clone());

    // Scenario B (empty manager): omitted agent_ids cleanly returns terminal=true, agents=[].
    let empty_outcome = wait_executor
        .execute(
            pending_call(WAIT_SUBAGENTS_TOOL_NAME, json!({})),
            ToolExecutionContext::default(),
        )
        .await
        .expect("wait on empty manager should succeed");
    let empty_raw = outcome_json(&empty_outcome);
    assert_no_noisy_keys(&empty_raw);
    assert!(empty_raw.get("pending_agent_ids").is_none());
    let empty_out: WaitSubagentsToolOutput =
        serde_json::from_value(empty_raw).expect("empty wait parses");
    assert!(empty_out.terminal);
    assert!(!empty_out.timed_out);
    assert!(empty_out.agents.is_empty());

    // Spawn two children: child 1 completes immediately (unacknowledged), child 2 stays running.
    let spawn = mgr
        .spawn(
            vec![
                SubagentTaskSpec::new("Fast task", Some(4)).expect("valid"),
                SubagentTaskSpec::new("Slow task", Some(4)).expect("valid"),
            ],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let fast_id = spawn.spawned[0].agent_id.clone();
    let slow_id = spawn.spawned[1].agent_id.clone();

    // Wait until child 1 reaches Completed without calling mgr.wait() (keeps it unacknowledged).
    let notify = mgr.completion_notify();
    loop {
        let waiter = notify.notified();
        tokio::pin!(waiter);
        waiter.as_mut().enable();
        if mgr.has_completion_notifications().await {
            break;
        }
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("fast child completes");
    }

    // Scenario A: wait_subagents({}) captures BOTH unacknowledged fast child and running slow child.
    let release_task = tokio::spawn({
        let release = release_second.clone();
        async move {
            tokio::task::yield_now().await;
            release.cancel();
        }
    });
    let all_outcome = wait_executor
        .execute(
            pending_call(WAIT_SUBAGENTS_TOOL_NAME, json!({})),
            ToolExecutionContext::default(),
        )
        .await
        .expect("wait_default succeeds");
    release_task.await.expect("release task");
    let all_out: WaitSubagentsToolOutput =
        serde_json::from_value(outcome_json(&all_outcome)).expect("wait_default parses");
    assert!(all_out.terminal);
    assert!(!all_out.timed_out);
    assert_eq!(all_out.agents.len(), 2);
    assert_eq!(all_out.agents[0].agent_id, fast_id);
    assert_eq!(
        all_out.agents[0].conclusion.as_deref(),
        Some("fast child finished first")
    );
    assert_eq!(all_out.agents[1].agent_id, slow_id);
    assert_eq!(
        all_out.agents[1].conclusion.as_deref(),
        Some("slow child finished after release")
    );

    // Scenario B (all terminal & acknowledged): wait_subagents({}) returns empty terminal snapshot.
    let acked_outcome = wait_executor
        .execute(
            pending_call(WAIT_SUBAGENTS_TOOL_NAME, json!({})),
            ToolExecutionContext::default(),
        )
        .await
        .expect("wait_default after acknowledgement succeeds");
    let acked_out: WaitSubagentsToolOutput =
        serde_json::from_value(outcome_json(&acked_outcome)).expect("acked wait parses");
    assert!(acked_out.terminal);
    assert!(!acked_out.timed_out);
    assert!(acked_out.agents.is_empty());

    // Scenario C: timeout_secs=0 returns immediate non-terminal snapshot for active child.
    let release_third = CancellationToken::new();
    let mgr_c = manager(Arc::new(GatedTextFactory::new(
        release_third.clone(),
        vec!["third"],
    )));
    let spawn_c = mgr_c
        .spawn(
            vec![SubagentTaskSpec::new("Stay running", Some(4)).expect("valid")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let snap_outcome = WaitSubagentsExecutor::new(mgr_c.clone())
        .execute(
            pending_call(WAIT_SUBAGENTS_TOOL_NAME, json!({ "timeout_secs": 0 })),
            ToolExecutionContext::default(),
        )
        .await
        .expect("zero-timeout snapshot succeeds");
    let snap_out: WaitSubagentsToolOutput =
        serde_json::from_value(outcome_json(&snap_outcome)).expect("snapshot parses");
    assert!(!snap_out.terminal);
    assert!(snap_out.timed_out);
    assert_eq!(
        snap_out.pending_agent_ids,
        vec![spawn_c.spawned[0].agent_id.clone()]
    );
    release_third.cancel();
    mgr_c.shutdown().await;
}

#[test]
fn slim_projection_and_completion_notification_omit_noisy_fields_and_preserve_signal() {
    let completed = SubagentStatusView {
        agent_id: SubagentId::new("agent-1").expect("valid"),
        task_id: SubagentTaskId::new("task-1").expect("valid"),
        display_name: Some("auditor".to_owned()),
        role: Some("coder".to_owned()),
        status: SubagentStatusLabel::Completed,
        summary: "child completed".to_owned(),
        result: Some(SubagentResultView {
            conclusion: "Fixed parser bug in lib.rs.".to_owned(),
            structured_output: None,
        }),
        output_paths: vec!["legacy/out.md".to_owned()],
        changed_paths: vec!["src/lib.rs".to_owned()],
        diagnostics: Some(
            ErrorInfo::new("ignored_on_completed", "should not leak").expect("valid"),
        ),
        turns_used: 7,
        tool_calls: 12,
        elapsed_ms: 4321,
        usage: Some(ModelUsage::new(1000, 250)),
        raw_output_bytes: 9876,
    };
    let blocked = SubagentStatusView {
        agent_id: SubagentId::new("agent-2").expect("valid"),
        task_id: SubagentTaskId::new("task-2").expect("valid"),
        display_name: Some("explorer".to_owned()),
        role: Some("explore".to_owned()),
        status: SubagentStatusLabel::Blocked,
        summary: "child blocked".to_owned(),
        result: None,
        output_paths: Vec::new(),
        changed_paths: Vec::new(),
        diagnostics: Some(
            ErrorInfo::new(
                "subagent_max_model_turns_reached",
                "child used all 10 model turns. call send_subagent_message(agent_id=\"agent-2\", message=...)",
            )
            .expect("valid"),
        ),
        turns_used: 10,
        tool_calls: 15,
        elapsed_ms: 8888,
        usage: Some(ModelUsage::new(2000, 400)),
        raw_output_bytes: 5432,
    };

    let wait_tool = WaitSubagentsToolOutput::from(WaitSubagentsOutput::new(vec![
        completed.clone(),
        blocked.clone(),
    ]));
    let serialized = serde_json::to_value(&wait_tool).expect("tool output serializes");
    assert_no_noisy_keys(&serialized);
    assert!(serialized.get("pending_agent_ids").is_none());

    let first = &serialized["agents"][0];
    assert_eq!(first["agent_id"], "agent-1");
    assert_eq!(first["name"], "auditor");
    assert_eq!(first["role"], "coder");
    assert_eq!(first["status"], "completed");
    assert_eq!(first["conclusion"], "Fixed parser bug in lib.rs.");
    assert_eq!(first["changed_paths"], json!(["src/lib.rs"]));
    assert!(first.get("error").is_none());

    let second = &serialized["agents"][1];
    assert_eq!(second["agent_id"], "agent-2");
    assert_eq!(second["name"], "explorer");
    assert_eq!(second["role"], "explore");
    assert_eq!(second["status"], "blocked");
    assert!(second.get("conclusion").is_none());
    assert!(second.get("changed_paths").is_none());
    assert_eq!(second["error"]["code"], "subagent_max_model_turns_reached");

    let notification = completion_notification_text(&[completed, blocked]);
    for forbidden in [
        "stats:",
        "turns=",
        "tool_calls=",
        "elapsed_ms=",
        "raw_output_bytes=",
        "tokens_in=",
        "summary: child completed",
        "output_paths",
        "task_id",
        "extra_model_turns",
        "ignored_on_completed",
    ] {
        assert!(
            !notification.contains(forbidden),
            "notification must not contain {forbidden:?}:\n{notification}"
        );
    }
    assert!(notification.contains(
        "<subagent id=\"agent-1\" name=\"auditor\" role=\"coder\" status=\"completed\">"
    ));
    assert!(notification.contains("changed_paths: src/lib.rs"));
    assert!(notification.contains("Fixed parser bug in lib.rs."));
    assert!(notification.contains(
        "<subagent id=\"agent-2\" name=\"explorer\" role=\"explore\" status=\"blocked\">"
    ));
    assert!(notification.contains("error: subagent_max_model_turns_reached:"));
    assert!(notification.contains("send_subagent_message(agent_id=\"agent-2\", message=...)"));
}
