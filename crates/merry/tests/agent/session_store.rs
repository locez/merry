use crate::{model_name, session_id, text_provider};
use merry::{
    AgentBuildError, AgentBuilder, AgentError, AgentProfileError, HistoryRetention,
    InMemorySessionStore, SessionId, SessionReservation, SessionStore, SessionStoreError,
    SessionStoreFuture,
    binding::{
        BindingAgentRun, BindingRunError, MerryErrorDomain, MerryErrorInfo, MerryRetryability,
        diagnostics,
    },
};
use merry_runtime::RuntimeError;
use std::{path::PathBuf, sync::Arc};

/// Minimal 4-method async `SessionStore` (non-blob, no sync lock fast-path).
#[derive(Debug, Clone)]
struct AsyncCustomStore {
    inner: InMemorySessionStore,
    lock_supported: bool,
    fail_read_retryable: Option<bool>,
    fail_append_retryable: Option<bool>,
}

impl AsyncCustomStore {
    fn async_locked() -> Self {
        Self {
            inner: InMemorySessionStore::new(),
            lock_supported: true,
            fail_read_retryable: None,
            fail_append_retryable: None,
        }
    }

    fn without_locks() -> Self {
        Self {
            lock_supported: false,
            ..Self::async_locked()
        }
    }

    fn failing_read(retryable: bool) -> Self {
        Self {
            fail_read_retryable: Some(retryable),
            ..Self::without_locks()
        }
    }

    fn failing_append(retryable: bool) -> Self {
        Self {
            fail_append_retryable: Some(retryable),
            ..Self::without_locks()
        }
    }
}

impl SessionStore for AsyncCustomStore {
    fn read_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<Option<Vec<u8>>, SessionStoreError>> {
        if let Some(retryable) = self.fail_read_retryable {
            return Box::pin(std::future::ready(Err(SessionStoreError::Backend {
                message: "simulated read backend outage".to_owned(),
                retryable,
                source: None,
            })));
        }
        self.inner.read_journal(session_id)
    }

    fn append_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        header: &'a [u8],
        commit: &'a [u8],
    ) -> SessionStoreFuture<'a, Result<(), SessionStoreError>> {
        if let Some(retryable) = self.fail_append_retryable {
            return Box::pin(std::future::ready(Err(SessionStoreError::Backend {
                message: "simulated write backend outage".to_owned(),
                retryable,
                source: None,
            })));
        }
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

    fn reserve_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> SessionStoreFuture<'a, Result<SessionReservation, SessionStoreError>> {
        if !self.lock_supported {
            return Box::pin(std::future::ready(Err(SessionStoreError::LockUnsupported)));
        }
        self.inner.reserve_session(session_id)
    }
}

fn assert_info(
    info: &MerryErrorInfo,
    domain: MerryErrorDomain,
    code: &str,
    retryability: MerryRetryability,
    expected_session_id: Option<&str>,
) {
    assert_eq!(info.domain(), &domain);
    assert_eq!(info.code(), code);
    assert_eq!(info.retryability(), &retryability);
    assert_eq!(
        info.context().get("session_id").map(String::as_str),
        expected_session_id
    );
}

#[tokio::test]
async fn agent_builder_open_supports_in_memory_and_custom_async_session_stores() {
    let missing_provider = AgentBuilder::new(session_id("open-no-provider"))
        .open()
        .await
        .err()
        .expect("open without primary provider must fail");
    assert!(matches!(
        missing_provider,
        AgentBuildError::MissingPrimaryProvider
    ));

    // Built-in InMemorySessionStore round-trips through open -> run -> close -> resume.
    let mem_store = InMemorySessionStore::new();
    let mem_id = session_id("open-memory-session");
    let mem_agent = AgentBuilder::new(mem_id.clone())
        .model_provider(text_provider("memory reply"), model_name())
        .session_store(mem_store.clone())
        .open()
        .await
        .expect("open with InMemorySessionStore should succeed");
    mem_agent.run("hello memory").await.expect("run succeeds");
    mem_agent.close().await.expect("close releases memory lock");

    let resumed_mem = AgentBuilder::new(mem_id)
        .model_provider(text_provider("resumed memory"), model_name())
        .resume_from_store(mem_store)
        .await
        .expect("resume from InMemorySessionStore should succeed");
    assert!(resumed_mem.run("follow up").await.is_ok());
    resumed_mem.close().await.expect("resumed close");

    // Custom async-lock store: sync build() fails with AsyncLockRequired (Config domain).
    let async_store = AsyncCustomStore::async_locked();
    let async_id = session_id("async-lock-session");
    let sync_err = AgentBuilder::new(async_id.clone())
        .model_provider(text_provider("nope"), model_name())
        .session_store(async_store.clone())
        .build()
        .err()
        .expect("sync build on async-only lock store must fail");
    assert_info(
        &diagnostics::classify_agent_build_error(&sync_err),
        MerryErrorDomain::Config,
        "session_async_lock_required",
        MerryRetryability::UserActionRequired,
        Some("async-lock-session"),
    );

    // Async open() acquires the lock; concurrent open() hits SessionAlreadyReserved.
    let first = AgentBuilder::new(async_id.clone())
        .model_provider(text_provider("first async"), model_name())
        .session_store(async_store.clone())
        .open()
        .await
        .expect("async open should acquire async lock");
    let contention = AgentBuilder::new(async_id.clone())
        .model_provider(text_provider("second async"), model_name())
        .session_store(async_store.clone())
        .open()
        .await
        .err()
        .expect("concurrent async open must hit lock contention");
    assert_info(
        &diagnostics::classify_agent_build_error(&contention),
        MerryErrorDomain::Runtime,
        "session_already_reserved",
        MerryRetryability::Retryable,
        Some("async-lock-session"),
    );

    first
        .run("persist async")
        .await
        .expect("async run succeeds");
    first.close().await.expect("close releases async lock");

    let resumed = AgentBuilder::new(async_id)
        .model_provider(text_provider("after resume"), model_name())
        .resume_from_store(async_store)
        .await
        .expect("resume should succeed after lock release");
    resumed.close().await.expect("close resumed");

    // Store without lock support fails closed with LockUnsupported (Config domain) unless opted out.
    let no_lock_store = AsyncCustomStore::without_locks();
    let lock_err = AgentBuilder::new(session_id("no-lock-session"))
        .model_provider(text_provider("nope"), model_name())
        .session_store(no_lock_store.clone())
        .open()
        .await
        .err()
        .expect("open with session_lock=true on lockless store must fail closed");
    assert_info(
        &diagnostics::classify_agent_build_error(&lock_err),
        MerryErrorDomain::Config,
        "session_lock_unsupported",
        MerryRetryability::UserActionRequired,
        None,
    );

    let unlocked = AgentBuilder::new(session_id("no-lock-session"))
        .model_provider(text_provider("ok"), model_name())
        .session_store(no_lock_store)
        .session_lock(false)
        .open()
        .await
        .expect("open with session_lock=false on lockless store should succeed");
    unlocked.close().await.expect("close unlocked");
}

#[tokio::test]
async fn diagnostics_classify_session_store_errors_and_binding_run_saves_to_store() {
    // SessionNotFound from real resume_from_store carries session_id context.
    let missing_err = AgentBuilder::new(session_id("missing-session"))
        .model_provider(text_provider("x"), model_name())
        .session_lock(false)
        .resume_from_store(InMemorySessionStore::new())
        .await
        .err()
        .expect("resuming absent session must fail");
    assert_info(
        &diagnostics::classify_agent_build_error(&missing_err),
        MerryErrorDomain::Runtime,
        "session_not_found",
        MerryRetryability::UserActionRequired,
        Some("missing-session"),
    );

    // Unsupported: Config in build (explicit archive on non-blob store), Runtime in AgentError.
    let unsupported_build = AgentBuilder::new(session_id("explicit-archive-non-blob"))
        .model_provider(text_provider("x"), model_name())
        .session_store(AsyncCustomStore::without_locks())
        .session_lock(false)
        .history_retention(HistoryRetention::archive())
        .open()
        .await
        .err()
        .expect("explicit archive on non-blob store must fail closed");
    assert_info(
        &diagnostics::classify_agent_build_error(&unsupported_build),
        MerryErrorDomain::Config,
        "session_store_unsupported",
        MerryRetryability::UserActionRequired,
        None,
    );
    assert_info(
        &diagnostics::classify_agent_error(&AgentError::Runtime {
            source: RuntimeError::SessionStore {
                source: SessionStoreError::Unsupported {
                    operation: "put_blob",
                },
            },
        }),
        MerryErrorDomain::Runtime,
        "session_store_unsupported",
        MerryRetryability::UserActionRequired,
        None,
    );

    // Backend { retryable: true/false } in BOTH build (resume) and runtime (save_session_to).
    for (retryable, expected_retry) in [
        (true, MerryRetryability::Retryable),
        (false, MerryRetryability::NotRetryable),
    ] {
        let build_backend = AgentBuilder::new(session_id("backend-build"))
            .model_provider(text_provider("x"), model_name())
            .session_lock(false)
            .resume_from_store(AsyncCustomStore::failing_read(retryable))
            .await
            .err()
            .expect("failing read backend must error");
        assert_info(
            &diagnostics::classify_agent_build_error(&build_backend),
            MerryErrorDomain::Runtime,
            "session_store",
            expected_retry.clone(),
            None,
        );

        let agent = AgentBuilder::new(session_id("backend-save"))
            .model_provider(text_provider("ok"), model_name())
            .build()
            .expect("agent builds");
        agent.run("seed").await.expect("seed run");
        let save_backend = agent
            .save_session_to(AsyncCustomStore::failing_append(retryable))
            .await
            .expect_err("failing write backend must error");
        assert_info(
            &diagnostics::classify_agent_error(&save_backend),
            MerryErrorDomain::Runtime,
            "session_store",
            expected_retry,
            None,
        );
    }

    // CommittedButNotSynced and UnsupportedFormatVersion classification.
    assert_info(
        &diagnostics::classify_agent_error(&AgentError::Runtime {
            source: RuntimeError::SessionStore {
                source: SessionStoreError::CommittedButNotSynced {
                    path: PathBuf::from("/tmp/journal.jsonl"),
                    source: std::io::Error::other("dir fsync failed"),
                },
            },
        }),
        MerryErrorDomain::Runtime,
        "session_store",
        MerryRetryability::Unknown,
        None,
    );
    assert_info(
        &diagnostics::classify_agent_build_error(&AgentBuildError::Runtime {
            source: RuntimeError::SessionStore {
                source: SessionStoreError::UnsupportedFormatVersion {
                    path: None,
                    actual: 99,
                    expected: 7,
                },
            },
        }),
        MerryErrorDomain::Runtime,
        "session_store",
        MerryRetryability::UserActionRequired,
        None,
    );

    // Profile-wrapped build error and Run-wrapped agent error preserve SessionStore classification.
    assert_info(
        &diagnostics::classify_agent_build_error(&AgentBuildError::Profile {
            source: AgentProfileError::Runtime {
                source: RuntimeError::SessionStore {
                    source: SessionStoreError::LockUnsupported,
                },
            },
        }),
        MerryErrorDomain::Config,
        "session_lock_unsupported",
        MerryRetryability::UserActionRequired,
        None,
    );
    assert_info(
        &diagnostics::classify_agent_error(&AgentError::Run {
            source: merry_runtime::AgentError::Runtime {
                source: RuntimeError::SessionStore {
                    source: SessionStoreError::SessionAlreadyReserved {
                        session_id: session_id("busy-run"),
                    },
                },
            },
        }),
        MerryErrorDomain::Runtime,
        "session_already_reserved",
        MerryRetryability::Retryable,
        Some("busy-run"),
    );

    // BindingAgentRun::save_session / save_session_to: missing store, blank path, explicit & fallback store.
    let agent = AgentBuilder::new(session_id("binding-store-save"))
        .model_provider(text_provider("ok"), model_name())
        .build()
        .expect("agent builds");
    let run = BindingAgentRun::new(agent.start_session_owned().expect("start session"), None);
    let no_store_err = run
        .save_session_to(None)
        .await
        .expect_err("save_session_to(None) without configured store must fail");
    assert!(matches!(no_store_err, BindingRunError::Config(_)));
    let blank_path_err = run
        .save_session(Some("   ".to_owned()))
        .await
        .expect_err("blank save_session path must fail");
    assert!(matches!(blank_path_err, BindingRunError::Config(_)));
    let mem_store = Arc::new(InMemorySessionStore::new());
    run.save_session_to(Some(Arc::clone(&mem_store) as Arc<dyn SessionStore>))
        .await
        .expect("save_session_to with explicit InMemorySessionStore should succeed");
    assert!(
        mem_store
            .contains_session(agent.session_id())
            .await
            .expect("contains_session")
    );
    run.close().await.expect("run closes");

    let configured_store = Arc::new(InMemorySessionStore::new());
    let fallback_run = BindingAgentRun::new(
        agent.start_session_owned().expect("start second session"),
        Some(Arc::clone(&configured_store) as Arc<dyn SessionStore>),
    );
    fallback_run
        .save_session_to(None)
        .await
        .expect("save_session_to(None) should fall back to configured session store");
    assert!(
        configured_store
            .contains_session(agent.session_id())
            .await
            .expect("contains_session on fallback store")
    );
    fallback_run.close().await.expect("fallback run closes");
}
