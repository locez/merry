use super::*;

#[tokio::test(flavor = "current_thread")]
async fn manager_rejects_overlapping_write_scopes_before_spawn() {
    let factory = Arc::new(CountingChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        factory.clone(),
    );
    let first = SubagentTaskSpec::new("Edit one.", Some(2))
        .expect("valid")
        .with_write_scope(["src/lib.rs"])
        .expect("valid scope");
    let second = SubagentTaskSpec::new("Edit two.", Some(2))
        .expect("valid")
        .with_write_scope(["src"])
        .expect("valid scope");

    let output = manager
        .spawn(vec![first, second], Some(2), CancellationToken::new())
        .await
        .expect("spawn returns structured result");
    assert!(output.spawned.is_empty());
    assert_eq!(output.rejected.len(), 2);
    assert_eq!(factory.started.load(Ordering::SeqCst), 0);
    assert!(manager.snapshot().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn manager_starts_children_under_max_concurrency() {
    let factory = Arc::new(CountingChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::new(1, 1).expect("valid config"),
        factory.clone(),
    );
    let output = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("First task.", Some(2)).expect("valid"),
                SubagentTaskSpec::new("Second task.", Some(2)).expect("valid"),
            ],
            Some(2),
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(output.spawned.len(), 2);
    assert_eq!(
        output.spawned[0].status,
        SpawnedSubagentStatusLabel::Running
    );
    assert_eq!(output.spawned[1].status, SpawnedSubagentStatusLabel::Queued);
    assert_eq!(factory.started.load(Ordering::SeqCst), 1);
    assert_eq!(manager.snapshot().await.len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn manager_counts_existing_open_children_against_global_thread_limit() {
    let factory = Arc::new(CountingChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::new(1, 1).expect("valid config"),
        factory.clone(),
    );
    manager
        .spawn(
            vec![SubagentTaskSpec::new("First open task.", Some(2)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("first spawn");
    let second = manager
        .spawn(
            vec![SubagentTaskSpec::new("Second queued task.", Some(2)).expect("valid")],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("second spawn");
    assert_eq!(second.spawned[0].status, SpawnedSubagentStatusLabel::Queued);
    assert_eq!(factory.started.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_zero_concurrency_leaves_spawned_children_queued() {
    let factory = Arc::new(CountingChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::default(),
        factory.clone(),
    );
    let output = manager
        .spawn(
            vec![SubagentTaskSpec::new("Queued task.", Some(2)).expect("valid")],
            Some(0),
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    assert_eq!(output.spawned[0].status, SpawnedSubagentStatusLabel::Queued);
    assert_eq!(factory.started.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn queued_child_is_promoted_after_running_child_completes() {
    let factory = Arc::new(CountingChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::new(1, 1).expect("valid config"),
        factory.clone(),
    );
    let output = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Complete first.", Some(1)).expect("valid"),
                SubagentTaskSpec::new("Promote second.", Some(1)).expect("valid"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let second = manager
        .wait(
            &[output.spawned[1].agent_id.clone()],
            WaitMode::All,
            Some(Duration::from_millis(100)),
        )
        .await
        .expect("wait");
    assert_eq!(factory.started.load(Ordering::SeqCst), 2);
    assert_ne!(second.agents[0].status, SubagentStatusLabel::Queued);
}

#[tokio::test(flavor = "current_thread")]
async fn queued_promotion_respects_spawn_batch_max_concurrency() {
    let started = Arc::new(AtomicUsize::new(0));
    let s = Arc::clone(&started);
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::new(2, 1).expect("valid config"),
        child_factory(move |input| {
            let mut b = Runtime::builder(input.session_id).task_anchor(input.task_anchor);
            if s.fetch_add(1, Ordering::SeqCst) > 0 {
                b = b.model_provider(
                    Arc::new(GatedStepProvider::pending()),
                    ModelName::new("fake/pending").expect("valid"),
                );
            }
            b.build().map(wrap_child_agent)
        }),
    );
    let output = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Run first until max steps.", Some(1)).expect("valid"),
                SubagentTaskSpec::new("Promote second and keep it pending.", Some(2)).expect("v"),
                SubagentTaskSpec::new("Remain queued by batch cap.", Some(2)).expect("valid"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let third_id = output.spawned[2].agent_id.clone();

    tokio::time::timeout(Duration::from_millis(100), async {
        while started.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("second child starts");
    tokio::task::yield_now().await;
    assert_eq!(started.load(Ordering::SeqCst), 2);
    assert_eq!(
        manager
            .snapshot()
            .await
            .iter()
            .find(|a| a.agent_id == third_id)
            .expect("tracked")
            .status,
        SubagentStatusLabel::Queued
    );
}

#[tokio::test(flavor = "current_thread")]
async fn zero_concurrency_batch_is_not_promoted_by_unrelated_completion() {
    let factory = Arc::new(CountingChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::new(2, 1).expect("valid config"),
        factory.clone(),
    );
    let queued_id = manager
        .spawn(
            vec![SubagentTaskSpec::new("Stay queued.", Some(1)).expect("valid")],
            Some(0),
            CancellationToken::new(),
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();
    let _ = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Complete unrelated.", Some(1)).expect("valid"),
    )
    .await;
    assert_eq!(
        manager
            .snapshot()
            .await
            .iter()
            .find(|a| a.agent_id == queued_id)
            .expect("tracked")
            .status,
        SubagentStatusLabel::Queued
    );
    assert_eq!(factory.started.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn queued_child_is_promoted_after_running_child_is_cancelled() {
    let factory = Arc::new(CountingChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::new(1, 1).expect("valid config"),
        factory.clone(),
    );
    let output = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Cancel first.", Some(2)).expect("valid"),
                SubagentTaskSpec::new("Promote after cancel.", Some(1)).expect("valid"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    manager
        .cancel(&[output.spawned[0].agent_id.clone()])
        .await
        .expect("cancel");
    let second = manager
        .wait(
            &[output.spawned[1].agent_id.clone()],
            WaitMode::All,
            Some(Duration::from_millis(100)),
        )
        .await
        .expect("wait");
    assert_eq!(factory.started.load(Ordering::SeqCst), 2);
    assert_ne!(second.agents[0].status, SubagentStatusLabel::Queued);
}

#[tokio::test(flavor = "current_thread")]
async fn queued_child_is_promoted_after_factory_failure() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let manager = SubagentManager::new(
        SessionId::new("parent").expect("valid id"),
        SubagentConfig::new(1, 1).expect("valid config"),
        child_factory(move |input| {
            if c.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(RuntimeError::InvalidStepInput {
                    reason: "test child factory failure",
                });
            }
            Runtime::builder(input.session_id)
                .task_anchor(input.task_anchor)
                .build()
                .map(wrap_child_agent)
        }),
    );
    let output = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Fail factory.", Some(1)).expect("valid"),
                SubagentTaskSpec::new("Promote after failure.", Some(1)).expect("valid"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let second = manager
        .wait(
            &[output.spawned[1].agent_id.clone()],
            WaitMode::All,
            Some(Duration::from_millis(100)),
        )
        .await
        .expect("wait");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_ne!(second.agents[0].status, SubagentStatusLabel::Queued);
}

#[tokio::test(flavor = "current_thread")]
async fn max_length_parent_session_still_starts_random_child_session() {
    let factory = Arc::new(CountingChildFactory::new());
    let manager = SubagentManager::new(
        SessionId::new(&"p".repeat(128)).expect("max length parent id is valid"),
        SubagentConfig::new(1, 1).expect("valid config"),
        factory.clone(),
    );
    let output = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Fail child id.", Some(1)).expect("valid"),
                SubagentTaskSpec::new("Promote after child id failure.", Some(1)).expect("valid"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn");
    assert_eq!(output.spawned.len(), 2);
    assert_eq!(
        output.spawned[0].status,
        SpawnedSubagentStatusLabel::Running
    );
    assert_eq!(output.spawned[1].status, SpawnedSubagentStatusLabel::Queued);
    assert_eq!(factory.started.load(Ordering::SeqCst), 1);
}
