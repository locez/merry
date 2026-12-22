use crate::{
    ArchiveConfig, FileSessionStore, HistoryRetention, InMemorySessionStore, LoadedSession,
    RegisteredTool, RuntimeError, SessionBlobEntry, SessionBlobKey, SessionBlobPrefix,
    SessionReservation, SessionReservationGuard, SessionStore, SessionStoreError,
    SessionStoreFuture, SessionTranscriptItem, StepContext, SubagentConfig, SubagentManager,
    UserMessageInput,
    runtime::{
        Runtime,
        tests::support::{
            common::session_id,
            runtime_factories::{compacting_builder, compaction_policy, test_png},
            tool_executors::SuccessfulToolExecutor,
            tool_helpers::policy_tool_spec,
        },
    },
    session_store::SessionStoreStagePause,
    subagent::{ChildAgentFactory, ChildAgentInput, PersistedSubagentRecord},
};
use merry_core::{SessionId, ToolCallId};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

/// 4-method minimal store implementing ONLY the required core journal methods.
#[derive(Debug, Clone, Default)]
struct MinimalFourMethodStore {
    journals: Arc<StdMutex<BTreeMap<SessionId, Vec<u8>>>>,
    append_calls: Arc<AtomicUsize>,
    replace_calls: Arc<AtomicUsize>,
}

impl SessionStore for MinimalFourMethodStore {
    fn read_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        Box::pin(async move { Ok(self.journals.lock().unwrap().get(session_id).cloned()) })
    }

    fn append_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        header: &'a [u8],
        commit: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            self.append_calls.fetch_add(1, Ordering::Relaxed);
            let mut map = self.journals.lock().unwrap();
            let entry = map.entry(session_id.clone()).or_default();
            if entry.is_empty() {
                entry.extend_from_slice(header);
            }
            entry.extend_from_slice(commit);
            Ok(())
        })
    }

    fn replace_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            self.replace_calls.fetch_add(1, Ordering::Relaxed);
            self.journals
                .lock()
                .unwrap()
                .insert(session_id.clone(), data.to_vec());
            Ok(())
        })
    }

    fn delete_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        Box::pin(async move {
            self.journals.lock().unwrap().remove(session_id);
            Ok(())
        })
    }
}

macro_rules! delegate_journal_methods {
    () => {
        fn read_journal<'a>(
            &'a self,
            session_id: &'a SessionId,
        ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
            self.inner.read_journal(session_id)
        }
        fn append_journal<'a>(
            &'a self,
            session_id: &'a SessionId,
            header: &'a [u8],
            commit: &'a [u8],
        ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
            self.inner.append_journal(session_id, header, commit)
        }
        fn replace_journal<'a>(
            &'a self,
            session_id: &'a SessionId,
            data: &'a [u8],
        ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
            self.inner.replace_journal(session_id, data)
        }
        fn delete_session<'a>(
            &'a self,
            session_id: &'a SessionId,
        ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
            self.inner.delete_session(session_id)
        }
    };
}

/// Async-only locking store (no synchronous `try_reserve_session_sync` fast-path).
#[derive(Debug, Clone, Default)]
struct AsyncLockOnlyStore {
    inner: InMemorySessionStore,
    locks: Arc<StdMutex<BTreeSet<SessionId>>>,
    release_calls: Arc<AtomicUsize>,
}

#[derive(Debug)]
struct AsyncOnlyGuard {
    session_id: SessionId,
    locks: Arc<StdMutex<BTreeSet<SessionId>>>,
    release_calls: Arc<AtomicUsize>,
    released: AtomicBool,
}

impl SessionReservationGuard for AsyncOnlyGuard {
    fn release(self: Box<Self>) -> SessionStoreFuture<'static, ()> {
        Box::pin(async move {
            if !self.released.swap(true, Ordering::AcqRel) {
                self.locks.lock().unwrap().remove(&self.session_id);
                self.release_calls.fetch_add(1, Ordering::AcqRel);
            }
        })
    }
}

impl SessionStore for AsyncLockOnlyStore {
    delegate_journal_methods!();

    fn reserve_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<SessionReservation, SessionStoreError>> {
        Box::pin(async move {
            let mut locks = self.locks.lock().unwrap();
            if locks.insert(session_id.clone()) {
                Ok(SessionReservation::new(AsyncOnlyGuard {
                    session_id: session_id.clone(),
                    locks: Arc::clone(&self.locks),
                    release_calls: Arc::clone(&self.release_calls),
                    released: AtomicBool::new(false),
                }))
            } else {
                Err(SessionStoreError::SessionAlreadyReserved {
                    session_id: session_id.clone(),
                })
            }
        })
    }

    fn is_session_reserved<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<bool, SessionStoreError>> {
        Box::pin(async move { Ok(self.locks.lock().unwrap().contains(session_id)) })
    }
}

/// Counting wrapper over [`InMemorySessionStore`] for blob dedup & failure injection tests.
#[derive(Debug, Clone)]
struct CountingMemoryStore {
    inner: InMemorySessionStore,
    put_blob_calls: Arc<AtomicUsize>,
    get_blob_calls: Arc<AtomicUsize>,
    fail_delete_blob: Arc<AtomicBool>,
    fail_md_put_blob: Arc<AtomicBool>,
}

impl CountingMemoryStore {
    fn new() -> Self {
        Self {
            inner: InMemorySessionStore::new(),
            put_blob_calls: Arc::new(AtomicUsize::new(0)),
            get_blob_calls: Arc::new(AtomicUsize::new(0)),
            fail_delete_blob: Arc::new(AtomicBool::new(false)),
            fail_md_put_blob: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl SessionStore for CountingMemoryStore {
    delegate_journal_methods!();

    fn supports_blobs(&self) -> bool {
        true
    }

    fn put_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
        data: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        self.put_blob_calls.fetch_add(1, Ordering::Relaxed);
        if self.fail_md_put_blob.load(Ordering::Acquire) && key.as_str().ends_with(".md") {
            return Box::pin(std::future::ready(Err(
                SessionStoreError::backend_retryable("injected markdown put_blob failure"),
            )));
        }
        self.inner.put_blob(session_id, key, data)
    }

    fn get_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        self.get_blob_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.get_blob(session_id, key)
    }

    fn list_blobs<'a>(
        &'a self,
        session_id: &'a SessionId,
        prefix: &'a SessionBlobPrefix,
    ) -> SessionStoreFuture<'a, Result<Vec<SessionBlobEntry>, SessionStoreError>> {
        self.inner.list_blobs(session_id, prefix)
    }

    fn delete_blob<'a>(
        &'a self,
        session_id: &'a SessionId,
        key: &'a SessionBlobKey,
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        if self.fail_delete_blob.load(Ordering::Acquire) {
            return Box::pin(std::future::ready(Err(
                SessionStoreError::backend_retryable("injected post-commit delete_blob failure"),
            )));
        }
        self.inner.delete_blob(session_id, key)
    }

    fn store_identity(&self) -> Option<String> {
        self.inner.store_identity()
    }
}

struct UnusedChildFactory;
impl ChildAgentFactory for UnusedChildFactory {
    fn build_child(&self, _input: ChildAgentInput) -> Result<crate::Agent, RuntimeError> {
        unreachable!("hydration failure test never spawns children")
    }
}

fn persisted_subagent(agent_id: &str, invalid_contract: bool) -> PersistedSubagentRecord {
    let mut value = serde_json::json!({
        "agent_id": agent_id,
        "task_id": "task-1",
        "task": "Subagent task",
        "status": "completed",
        "summary": "Done",
        "conclusion": "Done",
        "turns_used": 1,
        "tool_calls": 0,
        "elapsed_ms": 10
    });
    if invalid_contract {
        value["final_output_contract"] = serde_json::json!({
            "schema": { "type": "string" },
            "config": { "mode": "auto" }
        });
    }
    serde_json::from_value(value).expect("valid persisted subagent json")
}

async fn record_user_turns(runtime: &Runtime, turns: &[UserMessageInput]) {
    let mut session = runtime.inner.session.lock().await;
    for msg in turns {
        let turn_id = session.begin_model_turn().expect("turn begins");
        session
            .record_user_message(turn_id, msg)
            .expect("user message records");
        session
            .close_model_response(turn_id, false)
            .expect("turn completes");
    }
}

#[tokio::test]
async fn minimal_four_method_store_handles_retention_modes_archive_queries_and_lock_errors() {
    let store = MinimalFourMethodStore::default();
    let id = session_id("minimal-default-archive");
    assert!(!store.supports_blobs());

    // 1. Default (non-explicit) Archive keeps full history inline without pruning.
    let runtime = compacting_builder(id.clone(), vec!["Summarized turn without pruning."])
        .session_store(store.clone())
        .build()
        .expect("default retention builds on 4-method store");
    record_user_turns(
        &runtime,
        &[
            UserMessageInput::text_only("turn one inline").unwrap(),
            UserMessageInput::text_only("turn two tail").unwrap(),
        ],
    )
    .await;
    runtime.save_session().await.unwrap();
    runtime
        .compact_context_once(compaction_policy(), StepContext::default())
        .await
        .expect("default compaction succeeds")
        .expect("compaction installs");
    assert_eq!(store.replace_calls.load(Ordering::Relaxed), 0);
    assert!(store.append_calls.load(Ordering::Relaxed) >= 2);
    assert_eq!(runtime.session_transcript().await.unwrap().len(), 2);
    let checkpoint = runtime
        .context_snapshot()
        .await
        .compacted_checkpoint_for_tests()
        .unwrap()
        .text()
        .to_owned();
    assert!(!checkpoint.contains("INDEX.md"));

    // Read-only archive queries treat Unsupported as empty / None.
    assert!(runtime.archived_segment_numbers().await.unwrap().is_empty());
    assert!(
        runtime
            .read_archived_segment_transcript(1)
            .await
            .unwrap()
            .is_empty()
    );
    let missing_call = ToolCallId::new("call-none").unwrap();
    assert_eq!(runtime.read_tool_output(&missing_call).await.unwrap(), None);
    assert_eq!(
        runtime
            .read_tool_output_preview(&missing_call, 64)
            .await
            .unwrap(),
        None
    );

    // 2. Explicit Archive (export_markdown true OR false) fails closed at build/open/resume.
    for export_markdown in [true, false] {
        let retention = HistoryRetention::archive_with(
            ArchiveConfig::new().with_export_markdown(export_markdown),
        );
        for err in [
            Runtime::builder(id.clone())
                .session_store(store.clone())
                .history_retention(retention)
                .build()
                .err()
                .unwrap(),
            Runtime::builder(id.clone())
                .session_store(store.clone())
                .history_retention(retention)
                .open()
                .await
                .err()
                .unwrap(),
            Runtime::builder(id.clone())
                .history_retention(retention)
                .resume_from_store(store.clone())
                .await
                .err()
                .unwrap(),
        ] {
            assert_eq!(err.diagnostic_code(), "session_store_unsupported");
        }
    }

    // 3. ContextOnly prunes and rotates via replace_journal without touching blobs.
    let ctx_id = session_id("minimal-context-only");
    let ctx_rt = compacting_builder(ctx_id.clone(), vec!["ContextOnly summary."])
        .session_store(store.clone())
        .history_retention(HistoryRetention::context_only())
        .build()
        .unwrap();
    record_user_turns(
        &ctx_rt,
        &[
            UserMessageInput::text_only("evict me").unwrap(),
            UserMessageInput::text_only("keep me").unwrap(),
        ],
    )
    .await;
    ctx_rt.save_session().await.unwrap();
    ctx_rt
        .compact_context_once(compaction_policy(), StepContext::default())
        .await
        .unwrap()
        .expect("compaction installs");
    assert_eq!(store.replace_calls.load(Ordering::Relaxed), 1);

    let resumed = Runtime::builder(ctx_id)
        .history_retention(HistoryRetention::context_only())
        .resume_from_store(store.clone())
        .await
        .unwrap();
    assert_eq!(
        resumed.session_transcript().await.unwrap(),
        vec![SessionTranscriptItem::UserMessage {
            text: "keep me".to_owned(),
            images: Vec::new(),
        }]
    );

    // 4. Locking errors: sync build -> AsyncLockRequired, async open -> LockUnsupported.
    assert_eq!(
        Runtime::builder(session_id("minimal-sync-lock"))
            .session_store(store.clone())
            .session_lock(true)
            .build()
            .err()
            .unwrap()
            .diagnostic_code(),
        "session_async_lock_required"
    );
    assert_eq!(
        Runtime::builder(session_id("minimal-async-lock"))
            .session_store(store)
            .session_lock(true)
            .open()
            .await
            .err()
            .unwrap()
            .diagnostic_code(),
        "session_lock_unsupported"
    );
}

#[tokio::test]
async fn async_open_and_resume_release_reservation_on_close_build_error_and_hydrate_failure() {
    let store = AsyncLockOnlyStore::default();
    let id = session_id("async-open-lock");

    // Sync build fails fast with AsyncLockRequired for async-only locking stores.
    assert_eq!(
        Runtime::builder(id.clone())
            .session_store(store.clone())
            .session_lock(true)
            .build()
            .err()
            .unwrap()
            .diagnostic_code(),
        "session_async_lock_required"
    );

    // Async open acquires lock, blocks duplicate open, and releases on close().
    let runtime = Runtime::builder(id.clone())
        .session_store(store.clone())
        .session_lock(true)
        .open()
        .await
        .expect("async open acquires lock");
    assert!(store.is_session_reserved(&id).await.unwrap());
    assert_eq!(
        Runtime::builder(id.clone())
            .session_store(store.clone())
            .session_lock(true)
            .open()
            .await
            .err()
            .unwrap()
            .diagnostic_code(),
        "session_already_reserved"
    );

    // Persist an invalid persisted subagent contract to test hydrate_persisted rollback below.
    {
        let mut session = runtime.inner.session.lock().await;
        session.upsert_persisted_subagent(persisted_subagent("agent-bad-contract", true));
    }
    runtime.save_session().await.unwrap();
    runtime.close().await.unwrap();
    assert!(!store.is_session_reserved(&id).await.unwrap());
    assert_eq!(store.release_calls.load(Ordering::Acquire), 1);

    // Duplicate tool failure inside open() rolls back via reservation.release().
    let dup_tool = || {
        RegisteredTool::read_only(
            policy_tool_spec("dup_tool"),
            Arc::new(SuccessfulToolExecutor::new()),
        )
    };
    assert_eq!(
        Runtime::builder(id.clone())
            .session_store(store.clone())
            .session_lock(true)
            .register_tool(dup_tool())
            .register_tool(dup_tool())
            .open()
            .await
            .err()
            .unwrap()
            .diagnostic_code(),
        "duplicate_tool_registration"
    );
    assert!(!store.is_session_reserved(&id).await.unwrap());
    assert_eq!(store.release_calls.load(Ordering::Acquire), 2);

    // Failure inside SubagentManager::hydrate_persisted during resume_from_store MUST
    // leave the reservation intact for resume_from_store to call `reservation.release().await`.
    let manager = SubagentManager::new(
        id.clone(),
        SubagentConfig::default(),
        Arc::new(UnusedChildFactory),
    );
    let hydrate_err = Runtime::builder(id.clone())
        .subagent_manager(manager)
        .session_lock(true)
        .resume_from_store(store.clone())
        .await
        .err()
        .expect("invalid persisted subagent contract must fail hydrate_persisted");
    assert_eq!(hydrate_err.diagnostic_code(), "child_runtime_build");
    assert!(
        !store.is_session_reserved(&id).await.unwrap(),
        "failed hydrate_persisted must release acquired async reservation"
    );
    assert_eq!(store.release_calls.load(Ordering::Acquire), 3);
}

#[tokio::test]
async fn with_loaded_session_attached_to_different_store_resets_cursor_and_writes_full_journal() {
    let store_a = InMemorySessionStore::new();
    let store_b = InMemorySessionStore::new();
    let id = session_id("cross-store-loaded-reset");

    let rt_a = Runtime::builder(id.clone())
        .session_store(store_a.clone())
        .build()
        .unwrap();
    record_user_turns(
        &rt_a,
        &[UserMessageInput::text_only("turn from store A").unwrap()],
    )
    .await;
    rt_a.save_session().await.unwrap();

    let loaded = LoadedSession::load(&store_a, &id).await.unwrap();
    let rt_b = Runtime::builder(id.clone())
        .with_loaded_session(loaded)
        .session_store(store_b.clone())
        .build()
        .unwrap();
    record_user_turns(
        &rt_b,
        &[UserMessageInput::text_only("turn added on store B").unwrap()],
    )
    .await;
    rt_b.save_session().await.unwrap();

    let resumed_b = Runtime::builder(id)
        .resume_from_store(store_b)
        .await
        .unwrap();
    assert_eq!(
        resumed_b.session_transcript().await.unwrap(),
        vec![
            SessionTranscriptItem::UserMessage {
                text: "turn from store A".to_owned(),
                images: Vec::new(),
            },
            SessionTranscriptItem::UserMessage {
                text: "turn added on store B".to_owned(),
                images: Vec::new(),
            },
        ]
    );
}

#[tokio::test]
async fn image_upload_dedup_cross_store_export_replay_dedup_missing_blob_and_post_gc_reupload() {
    let store_a = CountingMemoryStore::new();
    let store_b = CountingMemoryStore::new();
    let id = session_id("image-dedup-lifecycle");
    let png = test_png(0x42);

    let runtime = compacting_builder(id.clone(), vec!["Compacted turns with image."])
        .session_store(store_a.clone())
        .history_retention(HistoryRetention::context_only())
        .build()
        .unwrap();

    record_user_turns(
        &runtime,
        &[UserMessageInput::new("turn 1 [Image #1]", vec![png.clone()]).unwrap()],
    )
    .await;
    runtime.save_session().await.unwrap();
    assert_eq!(store_a.put_blob_calls.load(Ordering::Relaxed), 1);

    // Same image on tracked store is skipped via flushed_image_ids.
    record_user_turns(
        &runtime,
        &[UserMessageInput::new("turn 2 [Image #1]", vec![png.clone()]).unwrap()],
    )
    .await;
    runtime.save_session().await.unwrap();
    assert_eq!(store_a.put_blob_calls.load(Ordering::Relaxed), 1);

    // Cross-store export uploads all live images to store_b.
    runtime.save_session_to(store_b.clone()).await.unwrap();
    assert_eq!(store_b.put_blob_calls.load(Ordering::Relaxed), 1);

    // Replay of 2 turns referencing the same image deduplicates get_blob to 1 call.
    let _loaded = LoadedSession::load(&store_a, &id).await.unwrap();
    assert_eq!(store_a.get_blob_calls.load(Ordering::Relaxed), 1);

    // Missing image blob returns typed SessionStoreError::InvalidDocument.
    let blobs = store_b
        .list_blobs(&id, &SessionBlobPrefix::new("images/").unwrap())
        .await
        .unwrap();
    store_b.delete_blob(&id, &blobs[0].key).await.unwrap();
    assert!(matches!(
        LoadedSession::load(&store_b, &id).await,
        Err(RuntimeError::SessionStore {
            source: SessionStoreError::InvalidDocument { .. }
        })
    ));

    // ContextOnly compaction GCs the unreferenced image; re-attaching later re-uploads it.
    record_user_turns(
        &runtime,
        &[UserMessageInput::text_only("turn 3 text only").unwrap()],
    )
    .await;
    runtime.save_session().await.unwrap();
    runtime
        .compact_context_once(compaction_policy(), StepContext::default())
        .await
        .unwrap()
        .expect("compaction installs");
    assert!(
        store_a
            .list_blobs(&id, &SessionBlobPrefix::new("images/").unwrap())
            .await
            .unwrap()
            .is_empty()
    );

    record_user_turns(
        &runtime,
        &[UserMessageInput::new("turn 4 reattach [Image #1]", vec![png]).unwrap()],
    )
    .await;
    runtime.save_session().await.unwrap();
    assert_eq!(store_a.put_blob_calls.load(Ordering::Relaxed), 2);
    assert!(LoadedSession::load(&store_a, &id).await.is_ok());
}

#[tokio::test]
async fn compaction_preserves_side_state_cleans_up_failed_archive_md_and_tolerates_gc_errors() {
    // Part A: failing markdown archive write rolls back the pre-commit jsonl segment.
    let md_fail_store = CountingMemoryStore::new();
    md_fail_store
        .fail_md_put_blob
        .store(true, Ordering::Release);
    let md_id = session_id("compaction-md-rollback");
    let md_rt = compacting_builder(md_id.clone(), vec!["Summary before md error."])
        .session_store(md_fail_store.clone())
        .build()
        .unwrap();
    record_user_turns(
        &md_rt,
        &[
            UserMessageInput::text_only("turn 1").unwrap(),
            UserMessageInput::text_only("turn 2").unwrap(),
        ],
    )
    .await;
    md_rt.save_session().await.unwrap();
    let err = md_rt
        .compact_context_once(compaction_policy(), StepContext::default())
        .await
        .expect_err("md write error must abort compaction before replace_journal");
    assert_eq!(err.diagnostic_code(), "session_store");
    assert!(
        md_fail_store
            .list_blobs(&md_id, &SessionBlobPrefix::new("archive/").unwrap())
            .await
            .unwrap()
            .is_empty(),
        "pre-commit jsonl blob must be cleaned up when md blob write fails"
    );

    // Part B: lock-reencode preserves concurrent topic + subagents; post-commit GC error is tolerated.
    let store = CountingMemoryStore::new();
    store.fail_delete_blob.store(true, Ordering::Release);
    let pause = SessionStoreStagePause::new();
    let id = session_id("compaction-reencode-side-state");

    let runtime = compacting_builder(id.clone(), vec!["Compacted turn 1 cleanly."])
        .session_store(store.clone())
        .history_retention(HistoryRetention::context_only())
        .with_compaction_stage_pause_for_tests(pause.clone())
        .build()
        .unwrap();
    record_user_turns(
        &runtime,
        &[
            UserMessageInput::new("turn 1 [Image #1]", vec![test_png(0x99)]).unwrap(),
            UserMessageInput::text_only("turn 2 tail").unwrap(),
        ],
    )
    .await;
    runtime.save_session().await.unwrap();

    let compaction = runtime.compact_context_once(compaction_policy(), StepContext::default());
    tokio::pin!(compaction);
    tokio::select! {
        () = pause.wait_until_staged() => {}
        result = &mut compaction => panic!("compaction finished before stage pause: {result:?}"),
    }

    {
        let mut session = runtime.inner.session.lock().await;
        session.set_generated_topic("Concurrent Topic".to_owned());
        session.upsert_persisted_subagent(persisted_subagent("agent-9", false));
    }

    pause.resume();
    compaction
        .await
        .expect("best-effort cleanup failure must not fail compaction")
        .expect("compaction installs");

    let resumed = Runtime::builder(id)
        .history_retention(HistoryRetention::context_only())
        .resume_from_store(store)
        .await
        .unwrap();
    assert_eq!(
        resumed.cached_session_topic().await.as_deref(),
        Some("Concurrent Topic")
    );
    assert_eq!(
        resumed
            .inner
            .session
            .lock()
            .await
            .persisted_subagents()
            .len(),
        1
    );
}

#[tokio::test]
async fn save_session_advances_cursor_on_committed_but_not_synced() {
    let temp = tempfile::tempdir().expect("tempdir");
    let healthy_store = FileSessionStore::new(temp.path());
    let dir_sync_fail_store = healthy_store
        .clone()
        .with_directory_sync_failure_for_tests();
    let id = session_id("save-committed-not-synced");

    let runtime = Runtime::builder(id.clone())
        .session_store(dir_sync_fail_store)
        .build()
        .unwrap();
    record_user_turns(
        &runtime,
        &[UserMessageInput::text_only("durable before sync fail").unwrap()],
    )
    .await;

    let error = runtime
        .save_session()
        .await
        .expect_err("directory sync failure must be reported");
    assert!(matches!(
        error,
        RuntimeError::SessionStore {
            source: SessionStoreError::CommittedButNotSynced { .. }
        }
    ));

    let after_first = String::from_utf8(healthy_store.read_journal_bytes(&id).await.unwrap())
        .expect("journal is UTF-8");
    assert_eq!(after_first.lines().count(), 2, "header + initial commit");

    // Cursor MUST have advanced despite CommittedButNotSynced, so saving again to the
    // same backing store is a no-op and appends zero duplicate commit lines.
    runtime
        .save_session_to(healthy_store.clone())
        .await
        .expect("subsequent save to healthy handle succeeds as no-op");
    let after_second = String::from_utf8(healthy_store.read_journal_bytes(&id).await.unwrap())
        .expect("journal is UTF-8");
    assert_eq!(
        after_second, after_first,
        "cursor advancement must prevent duplicate commit append after CommittedButNotSynced"
    );
}
