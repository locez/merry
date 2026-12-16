use super::{
    final_output::{fo_factory, verdict_contract},
    *,
};
use crate::{
    FINAL_OUTPUT_TOOL_NAME, FileSessionStore, SendSubagentMessageOutcome, StructuredOutputConfig,
    SubagentPersistencePolicy, SubagentToolStatusView,
    subagent::{
        PersistedSubagentRecord, completion_notification_text, events::PersistedFinalOutputContract,
    },
};
use serde_json::json;
use tokio::sync::Notify;

#[tokio::test(flavor = "current_thread")]
async fn final_output_contract_persists_fail_closes_on_corruption_and_stays_stable_across_wakes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = FileSessionStore::new(temp.path());
    let parent_id = SessionId::new("fo-wake-parent").expect("session");
    let v1 = json!({"verdict": "turn1", "count": 1});
    let v2 = json!({"verdict": "hot-wake", "count": 2});
    let v3 = json!({"verdict": "cold-wake", "count": 3});

    let provider_live = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_event(
            "fo-t1",
            FINAL_OUTPUT_TOOL_NAME,
            v1.clone(),
        ))],
        vec![Ok(tool_call_event(
            "fo-t2",
            FINAL_OUTPUT_TOOL_NAME,
            v2.clone(),
        ))],
    ]));
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        fo_factory(provider_live.clone(), true),
    );
    let _parent = Runtime::builder(parent_id.clone())
        .session_store(store.clone())
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");

    let contract = verdict_contract();
    let (agent_id, status1) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Initial structured pass.", None)
            .expect("task")
            .with_persistence(SubagentPersistencePolicy::InheritParent)
            .with_final_output_contract(Some(contract.clone())),
    )
    .await;
    assert_eq!(status1.status, SubagentStatusLabel::Completed);
    assert_eq!(
        status1
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v1)
    );

    let (hot, hot_status) =
        wake_and_wait(&manager, &agent_id, "Recompute structured verdict.").await;
    assert_eq!(hot.outcome, SendSubagentMessageOutcome::Woken);
    assert_eq!(
        hot_status
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v2)
    );

    let persisted = {
        let state = manager.inner.state.lock().await;
        PersistedSubagentRecord::from_managed(state.agents.get(&agent_id).expect("agent"))
    };
    assert_eq!(persisted.conclusion, None);
    assert_eq!(persisted.structured_output.as_ref(), Some(&v2));
    assert!(persisted.final_output_contract.is_some());
    let decoded: PersistedSubagentRecord =
        serde_json::from_str(&serde_json::to_string(&persisted).expect("ser")).expect("de");
    assert_eq!(decoded, persisted);

    // Corrupted PersistedFinalOutputContract must fail-closed atomically on hydrate_persisted.
    let mut corrupted = decoded.clone();
    corrupted.agent_id = SubagentId::new("agent-corrupt").expect("valid id");
    corrupted.final_output_contract = Some(PersistedFinalOutputContract {
        schema: json!({"type": "string"}),
        config: StructuredOutputConfig::default(),
    });
    let bad_mgr = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        Arc::new(CountingChildFactory::new()),
    );
    assert!(
        bad_mgr
            .hydrate_persisted(vec![decoded.clone(), corrupted])
            .is_err()
    );
    assert!(bad_mgr.snapshot().await.is_empty());

    // Cold wake on freshly hydrated manager preserves FinalOutputContract and tool table.
    let provider_cold = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(
        tool_call_event("fo-t3", FINAL_OUTPUT_TOOL_NAME, v3.clone()),
    )]]));
    let resumed_mgr = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::default(),
        fo_factory(provider_cold.clone(), true),
    );
    let _resumed_parent = Runtime::builder(parent_id)
        .session_store(store)
        .subagent_manager(resumed_mgr.clone())
        .build()
        .expect("resumed parent builds");
    resumed_mgr
        .hydrate_persisted(vec![decoded])
        .expect("hydrate");
    assert_eq!(
        resumed_mgr.snapshot().await[0]
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v2)
    );

    let (cold, cold_status) =
        wake_and_wait(&resumed_mgr, &agent_id, "Cold wake structured pass.").await;
    assert_eq!(cold.outcome, SendSubagentMessageOutcome::Woken);
    assert_eq!(cold_status.status, SubagentStatusLabel::Completed);
    assert_eq!(
        cold_status
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v3)
    );

    let live_reqs = provider_live.recorded_requests();
    let cold_reqs = provider_cold.recorded_requests();
    assert_eq!(live_reqs.len(), 2);
    assert_eq!(cold_reqs.len(), 1);
    assert_eq!(live_reqs[1].tools(), live_reqs[0].tools());
    assert_eq!(cold_reqs[0].tools(), live_reqs[0].tools());
    assert!(
        live_reqs[0]
            .tools()
            .iter()
            .any(|t| t == contract.tool_spec())
    );
}

#[tokio::test(flavor = "current_thread")]
async fn subagent_final_output_missing_blocks_and_recovers_after_wake_message() {
    let recovered = json!({"verdict": "recovered", "count": 4});
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        // Epoch 1: exhausts initial + 2 retries with plain text -> Blocked.
        vec![Ok(text_event("plain 1"))],
        vec![Ok(text_event("plain 2"))],
        vec![Ok(text_event("plain 3"))],
        // Epoch 2 (hot wake): submits required merry_final_output -> Completed.
        vec![Ok(tool_call_event(
            "fo-recovered",
            FINAL_OUTPUT_TOOL_NAME,
            recovered.clone(),
        ))],
    ]));
    let manager = SubagentManager::new(
        SessionId::new("fo-missing-recover-parent").expect("session"),
        SubagentConfig::default(),
        fo_factory(provider.clone(), true),
    );

    let (agent_id, blocked) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Submit verdict via tool.", Some(5))
            .expect("task")
            .with_final_output_contract(Some(verdict_contract())),
    )
    .await;
    assert_eq!(blocked.status, SubagentStatusLabel::Blocked);
    assert_eq!(provider.recorded_requests().len(), 3);
    assert_eq!(blocked.result, None);
    let diag = blocked.diagnostics.expect("blocked diagnostic present");
    assert_eq!(diag.code(), "subagent_final_output_missing");
    assert!(diag.message().contains("send_subagent_message"));

    let (woken, after_wake) =
        wake_and_wait(&manager, &agent_id, "Please call merry_final_output now.").await;
    assert_eq!(woken.outcome, SendSubagentMessageOutcome::Woken);
    assert_eq!(after_wake.status, SubagentStatusLabel::Completed);
    assert_eq!(
        after_wake
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&recovered)
    );
    let state = manager.inner.state.lock().await;
    let task = &state.agents.get(&agent_id).expect("agent exists").task;
    assert_eq!(task.max_model_turns(), Some(5));
    assert!(task.max_model_turns_is_explicit());
}

#[tokio::test(flavor = "current_thread")]
async fn woken_child_failure_or_cancel_does_not_leak_previous_epoch_structured_output() {
    let v1 = json!({"verdict": "epoch-1", "count": 1});
    let entered_turn2 = Arc::new(Notify::new());
    let provider = Arc::new(GatedStepProvider::new(vec![
        GatedStep::Events(vec![Ok(tool_call_event(
            "fo-e1",
            FINAL_OUTPUT_TOOL_NAME,
            v1.clone(),
        ))]),
        GatedStep::Pending {
            entered: Some(Arc::clone(&entered_turn2)),
        },
    ]));
    let manager = SubagentManager::new(
        SessionId::new("fo-no-stale-leak-parent").expect("session"),
        SubagentConfig::default(),
        fo_factory(provider, true),
    );

    let (agent_id, status1) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Epoch 1 verdict.", None)
            .expect("task")
            .with_final_output_contract(Some(verdict_contract())),
    )
    .await;
    assert_eq!(status1.status, SubagentStatusLabel::Completed);
    assert_eq!(
        status1
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&v1)
    );

    let wake = manager
        .send_message_with_options(
            &agent_id,
            "Start epoch 2.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("wake succeeds");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);

    tokio::time::timeout(Duration::from_secs(5), entered_turn2.notified())
        .await
        .expect("epoch 2 running");
    let running_snap = manager.snapshot().await;
    assert_eq!(running_snap[0].status, SubagentStatusLabel::Running);
    assert_eq!(running_snap[0].result, None);
    assert_eq!(
        SubagentToolStatusView::from(running_snap[0].clone()).structured_output,
        None
    );

    let cancelled = manager
        .cancel(std::slice::from_ref(&agent_id))
        .await
        .expect("cancel succeeds");
    let cancelled_status = &cancelled.agents[0];
    assert_eq!(cancelled_status.status, SubagentStatusLabel::Cancelled);
    assert_eq!(cancelled_status.result, None);
    let tool_view = SubagentToolStatusView::from(cancelled_status.clone());
    assert_eq!(tool_view.conclusion, None);
    assert_eq!(tool_view.structured_output, None);
    let note = completion_notification_text(std::slice::from_ref(cancelled_status));
    assert!(!note.contains("structured_output:"));
    assert!(!note.contains("epoch-1"));
}

#[tokio::test(flavor = "current_thread")]
async fn non_completed_persisted_records_drop_stale_result_on_hydrate() {
    let make_record = |id: &str, status: &str| -> PersistedSubagentRecord {
        serde_json::from_value(json!({
            "agent_id": id,
            "task_id": format!("task-{id}"),
            "task": "Stale result probe",
            "status": status,
            "summary": "interrupted or failed",
            "conclusion": "stale text",
            "structured_output": { "verdict": "stale", "count": 1 }
        }))
        .expect("record deserializes")
    };
    let manager = SubagentManager::new(
        SessionId::new("non-completed-hydrate-parent").expect("session"),
        SubagentConfig::default(),
        Arc::new(CountingChildFactory::new()),
    );
    manager
        .hydrate_persisted(vec![
            make_record("agent-1", "running"),
            make_record("agent-2", "failed"),
        ])
        .expect("hydrate succeeds");

    let snapshot = manager.snapshot().await;
    assert_eq!(snapshot.len(), 2);
    for view in snapshot {
        assert_ne!(view.status, SubagentStatusLabel::Completed);
        assert_eq!(view.result, None);
    }
}
