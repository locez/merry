use super::*;
use crate::{
    SessionStore, SessionStoreError, SessionStoreFuture,
    subagent::{
        PersistedSubagentRecord, SubagentLimitBehavior,
        slot_pool::{ChildSlotController, TREE_ACTIVE_SAFETY_VALVE, TreeAcquireKind, TreeSlotPool},
        subagent_registered_tools,
    },
};
use merry_core::{ModelUsage, RuntimeJournalPayload, ToolCallArguments, ToolCallId};
use std::sync::atomic::AtomicUsize;

#[tokio::test(flavor = "current_thread")]
async fn tree_slot_pool_shrink_debt_only_deducts_on_permanent_release_not_yield() {
    let pool = Arc::new(TreeSlotPool::new(2));
    let p1 = pool.try_acquire_tree().expect("slot 1");
    let p2 = pool.try_acquire_tree().expect("slot 2");
    assert!(pool.try_acquire_tree().is_none());

    // Shrink 2 -> 1 while both slots are active: 0 idle permits, shrink_debt = 1.
    pool.resize(1).await;
    assert_eq!(pool.shrink_debt_for_test(), 1);

    let ctrl1 = ChildSlotController::new(Arc::clone(&pool), None, p1);
    assert!(ctrl1.holds_tree_permit_for_test());
    assert_eq!(ctrl1.yield_count_for_test(), 0);

    // Nested yields: 0 -> 1 yields once (WITHOUT deducting shrink_debt!), 1 -> 2 is a no-op.
    let y1 = ctrl1.begin_yield();
    assert_eq!(ctrl1.yield_count_for_test(), 1);
    assert!(!ctrl1.holds_tree_permit_for_test());
    assert_eq!(
        pool.shrink_debt_for_test(),
        1,
        "temporary parent wait yield must NEVER deduct shrink_debt"
    );

    let y2 = ctrl1.begin_yield();
    assert_eq!(ctrl1.yield_count_for_test(), 2);

    // A grandchild can immediately acquire the temporarily yielded permit.
    let gc_permit = pool
        .try_acquire_tree()
        .expect("grandchild gets yielded slot");
    assert!(pool.try_acquire_tree().is_none());

    // Grandchild finishes permanently -> pays shrink_debt via permit.forget().
    drop(gc_permit);
    assert_eq!(pool.shrink_debt_for_test(), 0);
    assert!(pool.try_acquire_tree().is_none());

    // Sibling p2 finishes permanently -> frees the 1 configured slot.
    drop(p2);

    // Unwinding nested yields: 2 -> 1 does NOT reacquire yet; 1 -> 0 reacquires!
    let token = CancellationToken::new();
    let tracker = Arc::new(crate::runtime::ExternalWaitTracker::new());
    assert!(y2.finish_and_reacquire(&token, Some(&tracker)).await);
    assert_eq!(ctrl1.yield_count_for_test(), 1);
    assert!(!ctrl1.holds_tree_permit_for_test());

    assert!(y1.finish_and_reacquire(&token, Some(&tracker)).await);
    assert_eq!(ctrl1.yield_count_for_test(), 0);
    assert!(ctrl1.holds_tree_permit_for_test());
    assert!(pool.try_acquire_tree().is_none());

    // Permanent release returns the 1 slot.
    ctrl1.release_permanently();
    let final_permit = pool.try_acquire_tree().expect("1 slot remains");
    assert!(pool.try_acquire_tree().is_none());
    drop(final_permit);
}

#[tokio::test(flavor = "current_thread")]
async fn tree_slot_pool_expand_offsets_shrink_debt_before_adding_permits() {
    let pool = Arc::new(TreeSlotPool::new(3));
    let p1 = pool.try_acquire_tree().expect("p1");
    let p2 = pool.try_acquire_tree().expect("p2");
    let p3 = pool.try_acquire_tree().expect("p3");

    // Shrink 3 -> 1 with all 3 active -> shrink_debt = 2.
    pool.resize(1).await;
    assert_eq!(pool.shrink_debt_for_test(), 2);

    // Expand 1 -> 2 offsets 1 unit of shrink_debt (net_add = 0, no spare permit yet).
    pool.resize(2).await;
    assert_eq!(pool.shrink_debt_for_test(), 1);
    assert!(pool.try_acquire_tree().is_none());

    // Expand 2 -> 4 offsets remaining 1 shrink_debt and adds net_add = 1 permit.
    pool.resize(4).await;
    assert_eq!(pool.shrink_debt_for_test(), 0);
    let p4 = pool.try_acquire_tree().expect("net_add = 1 permit");
    assert!(pool.try_acquire_tree().is_none());

    drop((p1, p2, p3, p4));
}

#[tokio::test(flavor = "current_thread")]
async fn tree_slot_pool_reacquire_pauses_external_wait_tracker_and_honors_cancel() {
    let pool = Arc::new(TreeSlotPool::new(1));
    let p1 = pool.try_acquire_tree().expect("p1");
    let ctrl = ChildSlotController::new(Arc::clone(&pool), None, p1);
    let y = ctrl.begin_yield();
    let blocker = pool.try_acquire_tree().expect("blocker holds slot");

    let tracker = Arc::new(crate::runtime::ExternalWaitTracker::new());
    let mut wait_rx = tracker.subscribe();
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let tracker_clone = Arc::clone(&tracker);
    let handle = tokio::spawn(async move {
        y.finish_and_reacquire(&cancel_clone, Some(&tracker_clone))
            .await
    });

    // Wait until reacquire enters ExternalWaitGuard.
    tokio::time::timeout(Duration::from_secs(1), wait_rx.wait_for(|waiting| *waiting))
        .await
        .expect("reacquire enters ExternalWaitGuard")
        .expect("watch open");

    cancel.cancel();
    assert!(!handle.await.expect("joins"));
    assert!(!*wait_rx.borrow());
    assert_eq!(ctrl.yield_count_for_test(), 0);
    drop(blocker);
}

#[tokio::test(flavor = "current_thread")]
async fn fail_mode_atomically_releases_batch_permit_on_tree_exhaustion_and_preserves_index() {
    let pool = Arc::new(TreeSlotPool::new(1));
    let (settle_tx, _) = tokio::sync::watch::channel(0);
    let factory = Arc::new(CountingChildFactory::always_pending());
    let manager = SubagentManager::runtime_controlled_in_tree(
        SessionId::new("fail-atomic-parent").expect("id"),
        SubagentConfig::new(1, 2)
            .expect("cfg")
            .with_limit_behavior(SubagentLimitBehavior::Fail),
        factory.clone(),
        true,
        0,
        Arc::clone(&pool),
        Arc::new(settle_tx),
    );

    let out = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Task 0 takes slot", Some(1)).expect("t0"),
                SubagentTaskSpec::new("Task 1 fails tree", Some(1)).expect("t1"),
                SubagentTaskSpec::new("Task 2 fails tree", Some(1)).expect("t2"),
            ],
            Some(2),
            CancellationToken::new(),
        )
        .await
        .expect("spawn ok");
    assert_eq!(out.spawned.len(), 1);
    assert_eq!(out.rejected.len(), 2);
    assert_eq!(out.rejected[0].task_index, 1);
    assert_eq!(out.rejected[1].task_index, 2);
    assert!(out.rejected[0].reason.contains("limit_behavior = fail"));
    assert_eq!(factory.started.load(Ordering::SeqCst), 1);
    assert_eq!(pool.active_agent_count(), 1);

    manager.shutdown().await;
    assert_eq!(pool.active_agent_count(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn tree_safety_valve_caps_total_active_subagents_at_64_and_recovers_on_shutdown() {
    let pool = Arc::new(TreeSlotPool::new(2));
    let (settle_tx, _) = tokio::sync::watch::channel(0);
    let factory = Arc::new(CountingChildFactory::always_pending());
    let manager = SubagentManager::runtime_controlled_in_tree(
        SessionId::new("valve-parent").expect("id"),
        SubagentConfig::new(2, 2).expect("cfg"),
        factory,
        true,
        0,
        Arc::clone(&pool),
        Arc::new(settle_tx),
    );

    let tasks = (0..(TREE_ACTIVE_SAFETY_VALVE + 2))
        .map(|i| SubagentTaskSpec::new(format!("Task {i}"), Some(1)).expect("task"))
        .collect::<Vec<_>>();
    let out = manager
        .spawn(tasks, Some(0), CancellationToken::new())
        .await
        .expect("spawn ok");
    assert_eq!(out.spawned.len(), TREE_ACTIVE_SAFETY_VALVE);
    assert_eq!(out.rejected.len(), 2);
    assert_eq!(out.rejected[0].task_index, TREE_ACTIVE_SAFETY_VALVE);
    assert_eq!(out.rejected[1].task_index, TREE_ACTIVE_SAFETY_VALVE + 1);
    assert!(out.rejected[0].reason.contains("64"));
    assert_eq!(pool.active_agent_count(), TREE_ACTIVE_SAFETY_VALVE);

    manager.shutdown().await;
    assert_eq!(pool.active_agent_count(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn hierarchical_ids_and_hydrate_persisted_parse_trailing_sequence() {
    let pool = Arc::new(TreeSlotPool::new(4));
    let (settle_tx, _) = tokio::sync::watch::channel(0);
    let factory = Arc::new(CountingChildFactory::new());
    let depth1_mgr = SubagentManager::runtime_controlled_in_tree(
        SessionId::new("agent-1").expect("id"),
        SubagentConfig::new(4, 3).expect("cfg"),
        factory.clone(),
        true,
        1,
        Arc::clone(&pool),
        Arc::new(settle_tx.clone()),
    )
    .with_owner_agent_id(Some(SubagentId::new("agent-1").expect("id")));

    // Hydrate persisted grandchild `agent-1.3` -> next spawned grandchild must be `agent-1.4` / `task-1.4`.
    let persisted = PersistedSubagentRecord::from_managed(&test_managed_subagent(
        SubagentId::new("agent-1.3").expect("id"),
        SubagentTaskId::new("task-1.3").expect("tid"),
        SubagentTaskSpec::new("Persisted grandchild", Some(1)).expect("t"),
        SubagentStatusLabel::Completed,
        "done",
    ));
    depth1_mgr
        .hydrate_persisted(vec![persisted])
        .expect("hydrate succeeds");

    let out = depth1_mgr
        .spawn(
            vec![SubagentTaskSpec::new("Next grandchild", Some(1)).expect("t")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(out.spawned[0].agent_id.as_str(), "agent-1.4");
    assert_eq!(out.spawned[0].task_id.as_str(), "task-1.4");

    // Depth 2 manager under `agent-1.4` yields `agent-1.4.1` / `task-1.4.1`.
    let depth2_mgr = SubagentManager::runtime_controlled_in_tree(
        SessionId::new("agent-1.4").expect("id"),
        SubagentConfig::new(4, 3).expect("cfg"),
        factory,
        true,
        2,
        pool,
        Arc::new(settle_tx),
    )
    .with_owner_agent_id(Some(SubagentId::new("agent-1.4").expect("id")));
    let out2 = depth2_mgr
        .spawn(
            vec![SubagentTaskSpec::new("Great-grandchild", Some(1)).expect("t")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(out2.spawned[0].agent_id.as_str(), "agent-1.4.1");
    assert_eq!(out2.spawned[0].task_id.as_str(), "task-1.4.1");

    depth2_mgr.shutdown().await;
    depth1_mgr.shutdown().await;
}

#[derive(Debug)]
struct CountingWriteStore {
    inner: crate::InMemorySessionStore,
    writes: Arc<AtomicUsize>,
}

impl SessionStore for CountingWriteStore {
    fn read_journal<'a>(
        &'a self,
        id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        self.inner.read_journal(id)
    }

    fn append_journal<'a>(
        &'a self,
        id: &'a SessionId,
        header: &'a [u8],
        chunk: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.append_journal(id, header, chunk)
    }

    fn replace_journal<'a>(
        &'a self,
        id: &'a SessionId,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.replace_journal(id, data)
    }

    fn delete_session<'a>(
        &'a self,
        id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        self.inner.delete_session(id)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn batch_spawn_coalesces_persistence_to_single_flush_and_defers_queued_start_event() {
    let writes = Arc::new(AtomicUsize::new(0));
    let store = Arc::new(CountingWriteStore {
        inner: crate::InMemorySessionStore::new(),
        writes: Arc::clone(&writes),
    });
    let parent_id = SessionId::new("batch-flush-parent").expect("id");
    let factory = Arc::new(CountingChildFactory::always_pending());
    let manager = SubagentManager::new(
        parent_id.clone(),
        SubagentConfig::new(1, 2).expect("cfg"),
        factory.clone(),
    );
    let runtime = Runtime::builder(parent_id)
        .session_store(store)
        .subagent_manager(manager.clone())
        .build()
        .expect("runtime builds");
    let mut events_rx = runtime.subscribe_subagent_events();

    let tasks = (0..4)
        .map(|i| SubagentTaskSpec::new(format!("Batch task {i}"), Some(1)).expect("task"))
        .collect::<Vec<_>>();
    let out = manager
        .spawn(tasks, None, CancellationToken::new())
        .await
        .expect("spawn ok");
    assert_eq!(out.spawned.len(), 4);
    assert_eq!(out.spawned[0].status, SpawnedSubagentStatusLabel::Running);
    for view in &out.spawned[1..] {
        assert_eq!(view.status, SpawnedSubagentStatusLabel::Queued);
    }
    assert_eq!(
        writes.load(Ordering::SeqCst),
        1,
        "4-task batch spawn must coalesce into a single persistence flush"
    );
    assert_eq!(
        factory.started.load(Ordering::SeqCst),
        1,
        "queued children must not invoke factory before acquiring a slot"
    );

    // Queued children emit SubagentStatusChanged(Queued) and NO SubagentStarted yet.
    let mut queued_events = 0usize;
    let mut started_ids = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        match event.payload {
            RuntimeJournalPayload::SubagentStatusChanged {
                status: merry_core::SubagentStatus::Queued,
                ..
            } => queued_events += 1,
            RuntimeJournalPayload::SubagentStarted { agent_id, .. } => started_ids.push(agent_id),
            _ => {}
        }
    }
    assert_eq!(queued_events, 3);
    assert!(
        !started_ids.contains(&out.spawned[1].agent_id),
        "queued child must not emit SubagentStarted before acquiring slot"
    );

    // Increasing max_threads from 1 -> 3 promotes 2 queued children and returns with both Running.
    manager
        .update_policy(true, SubagentConfig::new(3, 2).expect("expanded"))
        .await
        .expect("expand ok");
    assert_eq!(factory.started.load(Ordering::SeqCst), 3);

    manager.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn transactional_peek_and_ack_matches_exact_agent_id_and_run_epoch() {
    let manager = SubagentManager::new(
        SessionId::new("transactional-ack-parent").expect("id"),
        SubagentConfig::new(2, 1).expect("cfg"),
        Arc::new(CountingChildFactory::new()),
    );

    let out = manager
        .spawn(
            vec![SubagentTaskSpec::new("Run epoch 1", Some(1)).expect("task")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn ok");
    let agent_id = out.spawned[0].agent_id.clone();

    // Wait for epoch 1 to reach terminal state without using `wait()` (which auto-acknowledges).
    tokio::time::timeout(Duration::from_secs(2), async {
        while !manager.has_completion_notifications().await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("epoch 1 notification arrived");

    // Peek does NOT consume or acknowledge.
    let (views1, keys1) = manager.peek_completion_notifications().await;
    assert_eq!(views1.len(), 1);
    assert_eq!(keys1, vec![(agent_id.clone(), 1)]);
    assert!(manager.has_completion_notifications().await);

    // Wake agent into epoch 2 and let epoch 2 reach terminal state too.
    let woke = manager
        .send_message_with_options(
            &agent_id,
            "Run epoch 2".to_owned(),
            crate::SendSubagentMessageOptions::default(),
        )
        .await
        .expect("wake ok");
    assert_eq!(woke.outcome, crate::SendSubagentMessageOutcome::Woken);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (_, keys) = manager.peek_completion_notifications().await;
            if keys
                .iter()
                .any(|(id, epoch)| id == &agent_id && *epoch == 2)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("epoch 2 notification arrived");

    // Stale ack for epoch 1 MUST NOT remove or acknowledge epoch 2's notification!
    manager.acknowledge_completion_notifications(&keys1).await;
    let (views2, keys2) = manager.peek_completion_notifications().await;
    assert_eq!(views2.len(), 1);
    assert_eq!(keys2, vec![(agent_id.clone(), 2)]);

    // Exact ack for epoch 2 clears the queue and marks acknowledged.
    manager.acknowledge_completion_notifications(&keys2).await;
    assert!(!manager.has_completion_notifications().await);
    manager.shutdown().await;
}

struct GatedBuildFactory {
    gate_after_first:
        std::sync::Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    started: AtomicUsize,
}

impl ChildAgentFactory for GatedBuildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        let idx = self.started.fetch_add(1, Ordering::SeqCst);
        if idx >= 1
            && let Some((entered_tx, release_rx)) =
                self.gate_after_first.lock().expect("gate lock").take()
        {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        }
        let provider = Arc::new(GatedStepProvider::pending());
        let rt = Runtime::builder(input.session_id)
            .model_provider(provider, ModelName::new("test-model").expect("model"))
            .build()?;
        Ok(wrap_child_agent(rt))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_queued_child_commits_terminal_status_and_releases_active_guard() {
    let pool = Arc::new(TreeSlotPool::new(1));
    let (settle_tx, _) = tokio::sync::watch::channel(0);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let factory = Arc::new(GatedBuildFactory {
        gate_after_first: std::sync::Mutex::new(Some((entered_tx, release_rx))),
        started: AtomicUsize::new(0),
    });
    let manager = SubagentManager::runtime_controlled_in_tree(
        SessionId::new("cancel-queued-parent").expect("id"),
        SubagentConfig::new(1, 2).expect("cfg"),
        factory,
        true,
        0,
        Arc::clone(&pool),
        Arc::new(settle_tx),
    );

    // Spawn Child 1 (Running on the 1 slot) and Child 2 (Queued under a controllable parent_token).
    let child1_token = CancellationToken::new();
    let c1 = manager
        .spawn(
            vec![SubagentTaskSpec::new("Holder", Some(1)).expect("t1")],
            None,
            child1_token,
        )
        .await
        .expect("spawn c1")
        .spawned[0]
        .agent_id
        .clone();
    let child2_token = CancellationToken::new();
    let c2 = manager
        .spawn(
            vec![SubagentTaskSpec::new("Queued victim", Some(1)).expect("t2")],
            None,
            child2_token.clone(),
        )
        .await
        .expect("spawn c2")
        .spawned[0]
        .agent_id
        .clone();
    assert_eq!(pool.active_agent_count(), 2);

    // Cancel Child 1 so Child 2 acquires the slot and enters `build_child_with_overrides` (offloaded).
    let _ = manager.cancel(&[c1]).await.expect("cancel c1");
    tokio::time::timeout(Duration::from_secs(2), async {
        while entered_rx.try_recv().is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child 2 entered gated factory build");

    // Cancel Child 2 via `parent_token` while its build is in flight -> hits `!still_live` path!
    child2_token.cancel();
    let _ = release_tx.send(());

    // Must commit terminal `Cancelled`, drop `active_guard` (count == 0), and clear descendants
    // promptly (well below the 5s CANCEL_GRACE timeout).
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let snap = manager.status_for(std::slice::from_ref(&c2)).await;
            if snap[0].status == SubagentStatusLabel::Cancelled
                && pool.active_agent_count() == 0
                && !manager.has_active_descendants().await
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled queued child must commit Cancelled and release active_guard promptly");

    // Also verify `manager.cancel(&[c3])` while `c3` is inside gated build finishes cleanly without
    // hitting the 5s drain timeout.
    let (entered2_tx, entered2_rx) = std::sync::mpsc::channel();
    let (release2_tx, release2_rx) = std::sync::mpsc::channel();
    let pool2 = Arc::new(TreeSlotPool::new(1));
    let (settle2_tx, _) = tokio::sync::watch::channel(0);
    let mgr2 = SubagentManager::runtime_controlled_in_tree(
        SessionId::new("cancel-queued-direct").expect("id"),
        SubagentConfig::new(1, 2).expect("cfg"),
        Arc::new(GatedBuildFactory {
            gate_after_first: std::sync::Mutex::new(Some((entered2_tx, release2_rx))),
            started: AtomicUsize::new(0),
        }),
        true,
        0,
        Arc::clone(&pool2),
        Arc::new(settle2_tx),
    );
    let a = mgr2
        .spawn(
            vec![SubagentTaskSpec::new("Holder", Some(1)).expect("a")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("a")
        .spawned[0]
        .agent_id
        .clone();
    let b = mgr2
        .spawn(
            vec![SubagentTaskSpec::new("Queued", Some(1)).expect("b")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("b")
        .spawned[0]
        .agent_id
        .clone();
    let _ = mgr2.cancel(&[a]).await.expect("cancel a");
    tokio::time::timeout(Duration::from_secs(2), async {
        while entered2_rx.try_recv().is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("b entered gated build");
    let cancel_fut = mgr2.cancel(std::slice::from_ref(&b));
    let _ = release2_tx.send(());
    let cancel_out = tokio::time::timeout(Duration::from_secs(1), cancel_fut)
        .await
        .expect("cancel() must not stall for CANCEL_GRACE")
        .expect("cancel ok");
    assert_eq!(cancel_out.agents[0].status, SubagentStatusLabel::Cancelled);
    assert_eq!(pool2.active_agent_count(), 0);
    manager.shutdown().await;
    mgr2.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn tree_slot_pool_expand_does_not_deadlock_when_non_startup_waiter_is_ahead_in_fifo() {
    let pool = Arc::new(TreeSlotPool::new(1));
    let (settle_tx, _) = tokio::sync::watch::channel(0);
    let p1 = pool.try_acquire_tree().expect("holder holds sole slot");

    // Non-startup waiter (e.g. HotWake or yielded parent reacquire) queues at FIFO #1.
    let pool_for_waiter = Arc::clone(&pool);
    let waiter_token = CancellationToken::new();
    let waiter_token_clone = waiter_token.clone();
    let non_startup_handle = tokio::spawn(async move {
        pool_for_waiter
            .acquire_tree_cancellable(&waiter_token_clone, None, None, TreeAcquireKind::NonStartup)
            .await
    });
    tokio::task::yield_now().await;

    // Queued startup child registers at FIFO #2 (`waiting_on_sem == 1`).
    let factory = Arc::new(CountingChildFactory::always_pending());
    let manager = SubagentManager::runtime_controlled_in_tree(
        SessionId::new("fifo-expand-parent").expect("id"),
        SubagentConfig::new(1, 2).expect("cfg"),
        factory.clone(),
        true,
        0,
        Arc::clone(&pool),
        Arc::new(settle_tx),
    );
    let out = manager
        .spawn(
            vec![SubagentTaskSpec::new("Queued behind non-startup", Some(1)).expect("t")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn ok");
    assert_eq!(out.spawned[0].status, SpawnedSubagentStatusLabel::Queued);
    tokio::task::yield_now().await;

    // Expand 1 -> 2 adds 1 permit: wakes FIFO #1 (non-startup waiter); resize MUST NOT deadlock!
    tokio::time::timeout(
        Duration::from_secs(1),
        manager.update_policy(true, SubagentConfig::new(2, 2).expect("expanded")),
    )
    .await
    .expect("update_policy expand must not deadlock when non-startup waiter precedes queued child")
    .expect("update_policy ok");

    let non_startup_permit = tokio::time::timeout(Duration::from_secs(1), non_startup_handle)
        .await
        .expect("non-startup waiter got added permit")
        .expect("joins")
        .expect("permit acquired");

    // Once p1 drops, FIFO #2 (the queued startup child) starts cleanly.
    drop(p1);
    tokio::time::timeout(Duration::from_secs(1), async {
        while factory.started.load(Ordering::SeqCst) < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued child eventually starts");

    drop(non_startup_permit);
    manager.shutdown().await;
}

struct FailingColdWakeFactory;

impl ChildAgentFactory for FailingColdWakeFactory {
    fn build_child(&self, _input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        Err(RuntimeError::ChildRuntimeBuild {
            message: "synthetic cold-wake build failure".to_owned(),
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn lent_permit_error_paths_preserve_shrink_debt_and_reacquire_parent_permit() {
    let pool = Arc::new(TreeSlotPool::new(2));
    let (settle_tx, _) = tokio::sync::watch::channel(0);
    let parent_permit = pool.try_acquire_tree().expect("parent permit");
    let sibling_permit = pool.try_acquire_tree().expect("sibling permit");

    // Shrink 2 -> 1 while both slots are active -> shrink_debt = 1.
    pool.resize(1).await;
    assert_eq!(pool.shrink_debt_for_test(), 1);

    let parent_ctrl = ChildSlotController::new(Arc::clone(&pool), None, parent_permit);
    let parent_id = SessionId::new("depth1-parent").expect("id");
    let manager = SubagentManager::runtime_controlled_in_tree(
        parent_id.clone(),
        SubagentConfig::new(1, 2).expect("cfg"),
        Arc::new(FailingColdWakeFactory),
        true,
        1,
        Arc::clone(&pool),
        Arc::new(settle_tx),
    );
    let persisted = PersistedSubagentRecord::from_managed(&test_managed_subagent(
        SubagentId::new("agent-1.1").expect("id"),
        SubagentTaskId::new("task-1.1").expect("tid"),
        SubagentTaskSpec::new("Persisted child", Some(1)).expect("t"),
        SubagentStatusLabel::Completed,
        "done",
    ));
    manager
        .hydrate_persisted(vec![persisted])
        .expect("hydrate succeeds");

    let parent_rt = Runtime::builder(parent_id)
        .session_store(Arc::new(crate::InMemorySessionStore::new()))
        .subagent_manager(manager.clone())
        .build()
        .expect("parent rt builds");
    parent_rt.set_slot_controller(Some(Arc::clone(&parent_ctrl)));

    let [spawn_tool, send_tool, _wait_tool, _cancel_tool] =
        subagent_registered_tools(manager.clone()).expect("tools");

    // 1. `send_subagent_message(wait=true)` hits ColdWake `prepare_cold_wake` error:
    //    MUST NOT deduct `shrink_debt`, and MUST reacquire parent's tree permit before returning Err!
    let send_call = PendingToolCall::new(
        ToolCallId::new("call-send-err").expect("cid"),
        ToolName::new("send_subagent_message").expect("tname"),
        ToolCallArguments::try_from(serde_json::json!({
            "agent_id": "agent-1.1",
            "message": "cold wake fail",
            "wait": true
        }))
        .expect("args"),
    );
    let send_res = send_tool
        .executor()
        .execute(send_call, ToolExecutionContext::default())
        .await;
    assert!(send_res.is_err(), "failing cold-wake must return Err");
    assert_eq!(
        pool.shrink_debt_for_test(),
        1,
        "failed lend/cold-wake rollback must NEVER deduct shrink_debt"
    );
    assert!(
        parent_ctrl.holds_tree_permit_for_test(),
        "live parent must reacquire its tree permit after tool Err"
    );
    assert_eq!(parent_ctrl.yield_count_for_test(), 0);

    // 2. `wait_with_guard_and_steer` returning `Err` (empty selection) MUST NOT deduct
    //    `shrink_debt`, and MUST reacquire parent's tree permit before returning `Err`!
    let wait_res = super::super::tools::wait_with_guard_and_steer(
        &manager,
        Some(&[]),
        WaitMode::All,
        None,
        &ToolExecutionContext::default(),
    )
    .await;
    assert!(wait_res.is_err(), "empty wait selection must return Err");
    assert_eq!(pool.shrink_debt_for_test(), 1);
    assert!(parent_ctrl.holds_tree_permit_for_test());
    assert_eq!(parent_ctrl.yield_count_for_test(), 0);

    // 3. `spawn_subagents(wait="all")` rejected when spawning is disabled MUST restore the
    //    unused lent permit directly to parent without deducting `shrink_debt`!
    manager
        .update_policy(false, SubagentConfig::new(1, 2).expect("cfg"))
        .await
        .expect("disable ok");
    let spawn_call = PendingToolCall::new(
        ToolCallId::new("call-spawn-rej").expect("cid"),
        ToolName::new("spawn_subagents").expect("tname"),
        ToolCallArguments::try_from(serde_json::json!({
            "tasks": [{ "task": "rejected child" }],
            "wait": "all"
        }))
        .expect("args"),
    );
    let spawn_out = spawn_tool
        .executor()
        .execute(spawn_call, ToolExecutionContext::default())
        .await
        .expect("rejected spawn returns failed tool outcome");
    assert_eq!(spawn_out.status(), merry_core::ToolCallResultStatus::Failed);
    assert_eq!(pool.shrink_debt_for_test(), 1);
    assert!(parent_ctrl.holds_tree_permit_for_test());
    assert_eq!(parent_ctrl.yield_count_for_test(), 0);

    parent_rt.set_slot_controller(None);
    parent_ctrl.release_permanently();
    drop(sibling_permit);
    manager.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn stream_error_teardown_syncs_agent_usage_so_hot_wake_does_not_double_count() {
    let child_provider = Arc::new(GatedStepProvider::new(vec![
        GatedStep::Events(vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("turn 1 before stream error")],
                FinishReason::Stop,
                Some(ModelUsage::new(100, 50)),
            ),
        })]),
        GatedStep::Events(vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("hot wake turn 2")],
                FinishReason::Stop,
                Some(ModelUsage::new(30, 20)),
            ),
        })]),
    ]));
    let root_id = SessionId::new("err-usage-root").expect("id");
    let mgr = SubagentManager::new(
        root_id.clone(),
        SubagentConfig::new(2, 1).expect("cfg"),
        Arc::new(CountingChildFactory::new()),
    );
    let root_rt = Runtime::builder(root_id)
        .subagent_manager(mgr.clone())
        .build()
        .expect("root builds");

    let child_rt = Runtime::builder(SessionId::new("err-usage-child").expect("cid"))
        .model_provider(child_provider, ModelName::new("test-model").expect("model"))
        .build()
        .expect("child builds");
    let child_agent = wrap_child_agent(child_rt.clone());
    // Run 1 step on child_rt so child_rt.usage() records 150 tokens.
    let _ = child_agent
        .run_turn(crate::TurnRequest::new(
            crate::StepInput::user_text("seed usage").expect("input"),
            crate::StepContext::default(),
        ))
        .await
        .expect("seed turn ok");
    assert_eq!(child_rt.usage().await.expect("u").total.total_tokens(), 150);

    let agent_id = SubagentId::new("agent-1").expect("aid");
    let task_id = SubagentTaskId::new("task-1").expect("tid");
    let task = SubagentTaskSpec::new("Err teardown child", Some(2)).expect("task");
    let token = CancellationToken::new();
    let mut managed = ManagedSubagent::new(
        agent_id.clone(),
        task_id.clone(),
        task.clone(),
        TaskAnchor::new("Err teardown child").expect("anchor"),
        SubagentStatusLabel::Running,
        token.clone(),
    );
    managed.agent = Some(child_agent.clone());
    managed.generation_config = Some(merry_llm::GenerationConfig::default());
    let event_tx = managed.event_tx.clone();
    mgr.inner
        .state
        .lock()
        .await
        .agents
        .insert(agent_id.clone(), managed);

    // Simulate `Err(AgentError::RunClosed)` teardown via the real production `settle_child_loop_outcome`.
    let launch = super::super::child::ChildLoopLaunch {
        agent_id: agent_id.clone(),
        task_id,
        run_epoch: 1,
        task,
        prompt: "p".to_owned(),
        token,
        agent: child_agent,
        generation_config: merry_llm::GenerationConfig::default(),
        activity_hub: None,
        event_tx,
        slot_controller: None,
        reported_usage_baseline: None,
    };
    let mut reducer = super::super::activity::SubagentActivityReducer::new(
        launch.agent_id.clone(),
        launch.task_id.clone(),
        1,
    );
    let sink = mgr.attached_event_sink();
    super::super::child::settle_child_loop_outcome(
        mgr.clone(),
        &launch,
        &mut reducer,
        sink.as_ref(),
        None,
        Err(crate::AgentError::RunClosed),
        ChildLoopProjection::default(),
    )
    .await;

    // 1. Teardown synced `agent.usage = Some(150)` and folded 150 into Root.
    assert_eq!(
        root_rt.usage().await.expect("root u").total.total_tokens(),
        150
    );
    let snap = mgr.status_for(std::slice::from_ref(&agent_id)).await;
    assert_eq!(snap[0].status, SubagentStatusLabel::Failed);
    assert_eq!(snap[0].usage.map(|u| u.total_tokens()), Some(150));

    // 2. Subsequent hot-wake adds 50 tokens -> Root total must be 200 (NOT 350!).
    let wake = mgr
        .send_message_with_options(
            &agent_id,
            "recover via hot wake".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake ok");
    assert_eq!(wake.outcome, crate::SendSubagentMessageOutcome::Woken);
    let waited = mgr
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(2)),
        )
        .await
        .expect("wait ok");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        root_rt.usage().await.expect("root u").total.total_tokens(),
        200,
        "hot-wake after Err teardown must seed reported_usage_baseline from synced agent.usage"
    );
    mgr.shutdown().await;
}
