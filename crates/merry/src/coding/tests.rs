use super::*;
use merry_llm::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelName,
    ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse,
    ModelStreamContext,
};
use merry_process::{LocalProcessBackend, ProcessBackendMode, ProcessBackendOptions};
use std::sync::{Arc, OnceLock};

struct StaticProvider;

impl ModelProvider for StaticProvider {
    fn name(&self) -> &merry_core::ProviderName {
        static NAME: OnceLock<merry_core::ProviderName> = OnceLock::new();
        NAME.get_or_init(|| merry_core::ProviderName::new("coding-session-test").unwrap())
    }

    fn capabilities(&self) -> &ModelCapabilities {
        static CAPS: OnceLock<ModelCapabilities> = OnceLock::new();
        CAPS.get_or_init(|| ModelCapabilities::new(true, true, false, true, None, None).unwrap())
    }

    fn stream_model<'a>(
        &'a self,
        _request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            let response =
                ModelResponse::new(vec![ModelOutput::text("ok")], FinishReason::Stop, None);
            let stream: ModelEventStream = Box::pin(futures_util::stream::iter([
                Ok(ModelEvent::Started),
                Ok(ModelEvent::Completed { response }),
            ]));
            Ok(stream)
        })
    }
}

fn test_input(session_id: &str, workspace: &std::path::Path) -> CodingRuntimeInput {
    let backend = Arc::new(
        LocalProcessBackend::new(
            workspace,
            ProcessBackendMode::Host,
            ProcessBackendOptions::new(),
        )
        .expect("host backend should build"),
    );
    CodingRuntimeInput::new(
        SessionId::new(session_id).expect("valid session id"),
        workspace,
        Arc::new(StaticProvider),
        ModelName::new("test-model").expect("valid model"),
        backend,
    )
}

#[tokio::test]
async fn coding_session_open_enforces_lock_and_new_collision_and_resume() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let store = FileSessionStore::new(temp.path().join("sessions"));

    let session = CodingSession::builder(test_input("webui-session-1", &workspace))
        .open(store.clone(), CodingSessionOpenMode::New)
        .await
        .expect("new coding session should open");
    assert_eq!(session.session_id().as_str(), "webui-session-1");
    assert_eq!(
        session.trajectory_handle().session_id().as_str(),
        "webui-session-1"
    );

    let locked = CodingSession::builder(test_input("webui-session-1", &workspace))
        .open(store.clone(), CodingSessionOpenMode::Resume)
        .await;
    assert!(matches!(
        locked,
        Err(CodingSessionOpenError::ResumeUnavailable {
            kind: CodingSessionResumeFailure::AlreadyOpen,
            ..
        })
    ));

    session
        .handle()
        .save_session_to(store.clone())
        .await
        .expect("session should save");
    drop(session);

    let collision = CodingSession::builder(test_input("webui-session-1", &workspace))
        .open(store.clone(), CodingSessionOpenMode::New)
        .await;
    assert!(matches!(
        collision,
        Err(CodingSessionOpenError::SessionAlreadyExists { .. })
    ));

    let resumed = CodingSession::builder(test_input("webui-session-1", &workspace))
        .open(store.clone(), CodingSessionOpenMode::Resume)
        .await
        .expect("saved session should resume");
    let session_run = resumed
        .start_session(GenerationConfig::default())
        .await
        .expect("session run should start");
    assert!(session_run.skills.is_empty());
}

#[test]
fn classify_resume_error_matches_locked_and_corrupt_store_errors() {
    assert_eq!(
        classify_resume_error(&RuntimeError::SessionStore {
            source: SessionStoreError::UnsupportedFormatVersion {
                path: Some(PathBuf::from("/tmp/session/journal.jsonl")),
                actual: 6,
                expected: 7,
            },
        }),
        Some(CodingSessionResumeFailure::IncompatibleFormat)
    );
    assert_eq!(
        classify_resume_error(&RuntimeError::SessionStore {
            source: SessionStoreError::InvalidDocument {
                path: Some(PathBuf::from("/tmp/session/journal.jsonl")),
                reason: "legacy journal",
            },
        }),
        Some(CodingSessionResumeFailure::IncompatibleFormat)
    );
    assert_eq!(
        classify_resume_error(&RuntimeError::SessionStore {
            source: SessionStoreError::SessionAlreadyReserved {
                session_id: SessionId::new("busy").expect("valid id"),
            },
        }),
        Some(CodingSessionResumeFailure::AlreadyOpen)
    );
}

#[tokio::test]
async fn coding_session_discard_if_empty_removes_untouched_dir() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let store = FileSessionStore::new(temp.path().join("sessions"));
    let session_id = SessionId::new("untouched-session").expect("valid session id");

    let mut session = CodingSession::builder(test_input("untouched-session", &workspace))
        .open(store.clone(), CodingSessionOpenMode::New)
        .await
        .expect("session should open");
    assert!(store.session_dir(&session_id).exists());

    session.discard_if_empty().await;
    assert!(!store.session_dir(&session_id).exists());

    use CodingSessionOpenError::ResumeUnavailable as Ru;
    use CodingSessionResumeFailure::IncompatibleFormat as If;
    let b = CodingSession::builder(test_input("untouched-session", &workspace));
    let err = b.open(store.clone(), CodingSessionOpenMode::Resume).await;
    assert!(matches!(err, Err(Ru { kind: If, .. })));
    assert!(!store.session_dir(&session_id).exists());
}

#[tokio::test]
async fn coding_session_builder_with_durable_memory_at_creates_scoped_memory_without_env() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let memory_root = temp.path().join("explicit-memory");
    std::fs::create_dir_all(&workspace).expect("workspace dir");

    let _session = CodingSession::builder(test_input("memory-root-session", &workspace))
        .with_durable_memory_at(&memory_root)
        .build()
        .expect("session with explicit memory root should build");

    assert!(memory_root.join("global").join("MEMORY.md").is_file());
    assert!(memory_root.join("workspaces").is_dir());
}

#[tokio::test]
async fn coding_session_delegates_to_unified_agent_facade() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");

    let session = CodingSession::builder(test_input("unified-agent-session", &workspace))
        .build()
        .expect("coding session should build");
    assert_eq!(session.session_id(), session.as_agent().session_id());

    let result = session
        .as_agent()
        .run("hello from unified facade")
        .await
        .expect("agent run should succeed");
    assert_eq!(result.final_output(), Some("ok"));

    let transcript = session
        .handle()
        .session_transcript()
        .await
        .expect("transcript should load");
    assert!(
        !transcript.is_empty(),
        "CodingSession and its underlying Agent must share one runtime session"
    );

    let agent = session.into_agent();
    assert_eq!(
        agent.session_handle().session_id().as_str(),
        "unified-agent-session"
    );
}

#[tokio::test]
async fn coding_session_into_agent_preserves_session_reservation_until_agent_drops() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let store = FileSessionStore::new(temp.path().join("sessions"));

    let session = CodingSession::builder(test_input("into-agent-lock", &workspace))
        .open(store.clone(), CodingSessionOpenMode::New)
        .await
        .expect("coding session should open");
    session
        .handle()
        .save_session_to(store.clone())
        .await
        .expect("session should save");

    let agent = session.into_agent();
    let agent_clone = agent.clone();

    let locked = CodingSession::builder(test_input("into-agent-lock", &workspace))
        .open(store.clone(), CodingSessionOpenMode::Resume)
        .await;
    assert!(matches!(
        locked,
        Err(CodingSessionOpenError::ResumeUnavailable {
            kind: CodingSessionResumeFailure::AlreadyOpen,
            ..
        })
    ));

    drop(agent);
    let still_locked = CodingSession::builder(test_input("into-agent-lock", &workspace))
        .open(store.clone(), CodingSessionOpenMode::Resume)
        .await;
    assert!(matches!(
        still_locked,
        Err(CodingSessionOpenError::ResumeUnavailable {
            kind: CodingSessionResumeFailure::AlreadyOpen,
            ..
        })
    ));

    drop(agent_clone);
    let resumed = CodingSession::builder(test_input("into-agent-lock", &workspace))
        .open(store, CodingSessionOpenMode::Resume)
        .await
        .expect("resume should succeed after Agent drops");
    assert_eq!(resumed.session_id().as_str(), "into-agent-lock");
}

#[tokio::test]
async fn coding_session_into_runtime_retains_lock_and_into_agent_close_releases_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let store = FileSessionStore::new(temp.path().join("sessions"));

    let session = CodingSession::builder(test_input("into-runtime-lock", &workspace))
        .open(store.clone(), CodingSessionOpenMode::New)
        .await
        .expect("coding session should open");
    session
        .handle()
        .save_session_to(store.clone())
        .await
        .expect("session should save");

    let runtime = session.into_runtime();
    let locked = CodingSession::builder(test_input("into-runtime-lock", &workspace))
        .open(store.clone(), CodingSessionOpenMode::Resume)
        .await;
    assert!(
        matches!(
            locked,
            Err(CodingSessionOpenError::ResumeUnavailable {
                kind: CodingSessionResumeFailure::AlreadyOpen,
                ..
            })
        ),
        "into_runtime() must preserve exclusive session reservation"
    );
    runtime.close().await.expect("runtime close should succeed");

    let reopened = CodingSession::builder(test_input("into-runtime-lock", &workspace))
        .open(store.clone(), CodingSessionOpenMode::Resume)
        .await
        .expect("resume should succeed immediately after runtime.close()");
    let agent = reopened.into_agent();
    let _clone_still_alive = agent.clone();
    agent.close().await.expect("agent close should succeed");

    let reopened_again = CodingSession::builder(test_input("into-runtime-lock", &workspace))
        .open(store, CodingSessionOpenMode::Resume)
        .await
        .expect("into_agent().close() must release session reservation even with live clones");
    assert_eq!(reopened_again.session_id().as_str(), "into-runtime-lock");
}

#[tokio::test]
async fn runtime_builder_with_profile_preserves_explicit_retry_policy() {
    use merry_llm::{ModelError, ModelRetryPolicy};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct AlwaysTransientErrorProvider {
        attempts: Arc<AtomicUsize>,
    }

    impl ModelProvider for AlwaysTransientErrorProvider {
        fn name(&self) -> &merry_core::ProviderName {
            static NAME: OnceLock<merry_core::ProviderName> = OnceLock::new();
            NAME.get_or_init(|| merry_core::ProviderName::new("retry-test").unwrap())
        }

        fn capabilities(&self) -> &ModelCapabilities {
            static CAPS: OnceLock<ModelCapabilities> = OnceLock::new();
            CAPS.get_or_init(|| {
                ModelCapabilities::new(true, true, false, true, None, None).unwrap()
            })
        }

        fn stream_model<'a>(
            &'a self,
            _request: ModelRequest,
            _context: ModelStreamContext,
        ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
            let attempts = Arc::clone(&self.attempts);
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(ModelError::provider(
                    merry_llm::ProviderErrorKind::Unavailable,
                    "transient outage",
                ))
            })
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");

    let attempts = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(AlwaysTransientErrorProvider {
        attempts: Arc::clone(&attempts),
    });
    let single_attempt = ModelRetryPolicy::disabled();
    let profile = crate::profiles::coding_agent(&workspace)
        .build()
        .expect("coding profile");
    let agent = crate::AgentBuilder::new(SessionId::new("retry-order-check").expect("session id"))
        .provider(
            crate::providers::ConfiguredModelProvider::primary(
                provider,
                ModelName::new("test-model").expect("valid model"),
            )
            .with_retry_policy(single_attempt),
        )
        .profile(profile)
        .expect("profile apply")
        .build()
        .expect("agent build");

    let _ = agent.run("hello").await;
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "profile default retry policy must not clobber explicit provider retry policy"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn coding_session_handle_forwards_descendant_tree_inspection_and_control() {
    let runtime = merry_runtime::Runtime::builder(
        SessionId::new("facade-descendant-handle").expect("valid session id"),
    )
    .build()
    .expect("runtime builds");
    let handle = crate::coding::CodingSessionHandle::from_runtime(runtime);
    let missing = merry_core::SubagentId::new("agent-1.1").expect("valid subagent id");

    assert!(handle.subagent_tree_snapshot().await.is_none());
    assert!(handle.inspect_subagent_descendant(&missing).await.is_none());
    assert!(
        handle
            .send_subagent_descendant_message(&missing, "hello".to_owned())
            .await
            .is_err()
    );
    assert!(handle.cancel_subagent_descendant(&missing).await.is_err());
}
