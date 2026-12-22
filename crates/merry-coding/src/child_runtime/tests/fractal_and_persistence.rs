use super::*;
use crate::{CodingRuntimeBuilder, CodingRuntimeInput, CodingSubagentsConfig};
use merry_core::ProviderName;
use merry_llm::{
    ModelCapabilities, ModelError, ModelEventStream, ModelProviderFuture, ModelRequest,
    ModelStreamContext,
};
use merry_runtime::{
    AgentModelSelection, AgentSettingsUpdate, FileSessionStore, SubagentConfig,
    SubagentPersistencePolicy, SubagentStatusLabel, SubagentTaskSpec,
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::sync::Notify;

#[tokio::test(flavor = "current_thread")]
async fn fractal_depth_0_to_1_to_2_and_nested_persistence() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let sessions_dir = temp.path().join("sessions");
    std::fs::create_dir_all(workspace.join("crates/foo/sub")).expect("create sub");
    std::fs::write(workspace.join("root-marker.txt"), "root-visible\n").expect("root marker");
    std::fs::write(workspace.join("crates/foo/sub/file.txt"), "inside-sub\n").expect("sub file");
    std::fs::write(workspace.join("outside.txt"), "do-not-edit\n").expect("outside");

    let model_a = Arc::new(FakeModelProvider::new(Vec::new()));
    let model_b = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_calls_turn(&[
            (
                "gc-read-root",
                "read_file",
                json!({ "path": "../../../root-marker.txt" }),
            ),
            ("gc-read-sub", "read_file", json!({ "path": "file.txt" })),
            (
                "gc-illegal-patch",
                "apply_patch",
                json!({
                    "patch": "*** Begin Patch\n*** Update File: ../../../outside.txt\n@@\n-do-not-edit\n+hacked\n*** End Patch\n"
                }),
            ),
        ]))],
        vec![Ok(completed_text("grandchild complete"))],
    ]));

    let store = FileSessionStore::new(&sessions_dir);
    let root_id = SessionId::new("fractal-root").expect("id");
    let mut reservation = Some(store.reserve_session(&root_id).await.expect("reserve root"));
    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            root_id.clone(),
            &workspace,
            model_a,
            ModelName::new("model-a").expect("model"),
            process_backend_at(&workspace),
        )
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(4, 2).expect("max_depth=2"),
        )),
    )
    .session_store(store.clone())
    .build_with_reservation(&mut reservation)
    .expect("root builds")
    .into_runtime();

    let root_env = root
        .subagent_manager()
        .expect("root has manager")
        .live_env()
        .await
        .expect("root live env");
    assert_eq!(root_env.depth, 0);
    assert_eq!(root_env.workspace_root, workspace);
    assert_eq!(root_env.effective_working_dir, PathBuf::from("."));

    let d1_task = SubagentTaskSpec::new("Depth 1 lead.", Some(8))
        .expect("task")
        .with_working_dir(Some(PathBuf::from("crates/foo")))
        .expect("wd")
        .with_write_scope(["crates/foo"])
        .expect("ws")
        .with_persistence(SubagentPersistencePolicy::InheritParent);
    let d1_factory = CodingChildAgentFactory {
        host: host_for_test(&workspace, SubagentRoleCatalog::builtin(), 2),
    };
    let depth1 = d1_factory
        .build_child_with_overrides(ChildAgentInput {
            parent_session_id: root_env.owner_session_id.clone(),
            agent_id: Some(merry_core::SubagentId::new("agent-1").expect("id")),
            session_id: SessionId::new("agent-1").expect("id"),
            session_store: root_env.child_session_store.clone(),
            loaded_session: None,
            task_anchor: TaskAnchor::new(d1_task.task()).expect("anchor"),
            task: d1_task.clone(),
            allowed_tools: root_env.delegatable_tools.clone(),
            workspace_scope: ChildWorkspaceScope::from_task(&d1_task),
            depth: 1,
            generation_config: GenerationConfig::default(),
            live_env: Some(root_env),
            activity_hub: None,
        })
        .expect("depth=1 builds")
        .agent
        .runtime()
        .clone();

    apply_live_settings(
        &depth1,
        AgentSettingsUpdate::default().with_primary_model(AgentModelSelection::new(
            model_b.clone(),
            ModelName::new("model-b").expect("model-b"),
            ModelRetryPolicy::disabled(),
        )),
    )
    .await;

    let d1_manager = depth1.subagent_manager().expect("depth=1 manager");
    let d1_env = d1_manager.live_env().await.expect("depth=1 live env");
    assert_eq!(d1_env.depth, 1);
    assert_eq!(d1_env.primary_model.as_str(), "model-b");
    assert_eq!(d1_env.workspace_root, workspace);
    assert_eq!(d1_env.effective_working_dir, PathBuf::from("crates/foo"));

    let (gc_id, d2_status) = spawn_and_wait_one(
        d1_manager,
        SubagentTaskSpec::new("Grandchild task.", Some(6))
            .expect("task")
            .with_working_dir(Some(PathBuf::from("sub")))
            .expect("relative wd")
            .with_persistence(SubagentPersistencePolicy::InheritParent),
    )
    .await;
    assert_eq!(d2_status.status, SubagentStatusLabel::Completed);
    assert_eq!(model_b.recorded_requests().len(), 2);
    assert_eq!(model_b.recorded_requests()[0].model().as_str(), "model-b");
    assert_eq!(
        std::fs::read_to_string(workspace.join("outside.txt")).expect("o"),
        "do-not-edit\n"
    );
    assert!(
        !model_b.recorded_requests()[0]
            .tools()
            .iter()
            .any(|t| t.name().as_str() == "spawn_subagents")
    );

    let gc_journal = sessions_dir
        .join(root_id.as_str())
        .join("subagents")
        .join("agent-1")
        .join("subagents")
        .join(gc_id.as_str())
        .join("journal.jsonl");
    assert!(gc_journal.is_file());
    assert!(
        !sessions_dir
            .join(root_id.as_str())
            .join("subagents/agent-1/.session.lock")
            .exists()
    );
    assert!(!gc_journal.parent().unwrap().join(".session.lock").exists());
    assert!(
        sessions_dir
            .join(root_id.as_str())
            .join(".session.lock")
            .exists()
    );

    root.close().await.expect("root closes cleanly");
}

struct DropFlagGuard(Arc<AtomicBool>);
impl Drop for DropFlagGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct BlockingGrandchildProvider {
    provider_name: ProviderName,
    capabilities: ModelCapabilities,
    depth1_called: AtomicBool,
    grandchild_started: Arc<Notify>,
    grandchild_dropped: Arc<AtomicBool>,
}

impl ModelProvider for BlockingGrandchildProvider {
    fn name(&self) -> &ProviderName {
        &self.provider_name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        _: ModelRequest,
        _: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            if !self.depth1_called.swap(true, Ordering::SeqCst) {
                let event = tool_calls_turn(&[(
                    "d1-spawn-d2",
                    "spawn_subagents",
                    json!({
                        "tasks": [{ "task": "Block forever until cancelled" }],
                        "wait": "all"
                    }),
                )]);
                return Ok(
                    Box::pin(futures_util::stream::once(async move { Ok(event) }))
                        as ModelEventStream,
                );
            }
            let started = Arc::clone(&self.grandchild_started);
            let dropped = Arc::clone(&self.grandchild_dropped);
            Ok(Box::pin(futures_util::stream::once(async move {
                let _guard = DropFlagGuard(dropped);
                started.notify_waiters();
                std::future::pending::<Result<ModelEvent, ModelError>>().await
            })) as ModelEventStream)
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn root_close_cancels_and_reaps_blocking_depth2_grandchild() {
    let temp = tempfile::tempdir().expect("tempdir");
    let grandchild_started = Arc::new(Notify::new());
    let grandchild_dropped = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(BlockingGrandchildProvider {
        provider_name: ProviderName::new("blocking-grandchild").expect("name"),
        capabilities: ModelCapabilities::new(true, true, true, true, None, None).expect("caps"),
        depth1_called: AtomicBool::new(false),
        grandchild_started: Arc::clone(&grandchild_started),
        grandchild_dropped: Arc::clone(&grandchild_dropped),
    });

    let root = build_coding_root(
        "depth2-close-root",
        temp.path(),
        provider,
        "test-model",
        CodingSubagentsConfig::enabled(SubagentConfig::new(4, 2).expect("cfg")),
        None,
        None,
    );

    let manager = root.subagent_manager().expect("root manager");
    let started_waiter = grandchild_started.notified();
    tokio::pin!(started_waiter);
    started_waiter.as_mut().enable();

    let spawned = manager
        .spawn(
            vec![SubagentTaskSpec::new("Spawn depth=2 worker.", Some(4)).expect("task")],
            None,
            StepContext::default().cancellation_token().clone(),
        )
        .await
        .expect("spawn depth=1");
    assert_eq!(spawned.spawned.len(), 1);

    tokio::time::timeout(Duration::from_secs(5), started_waiter)
        .await
        .expect("depth=2 grandchild starts");
    assert!(!grandchild_dropped.load(Ordering::SeqCst));

    tokio::time::timeout(Duration::from_secs(5), root.close())
        .await
        .expect("root.close() must not hang")
        .expect("root.close() succeeds");
    assert!(grandchild_dropped.load(Ordering::SeqCst));
}

#[derive(Debug, Clone)]
struct JournalOnlyStore {
    inner: Arc<dyn merry_runtime::SessionStore>,
}

impl JournalOnlyStore {
    fn new() -> Self {
        Self {
            inner: Arc::new(merry_runtime::InMemorySessionStore::new()),
        }
    }
}

impl merry_runtime::SessionStore for JournalOnlyStore {
    fn read_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> merry_runtime::SessionStoreFuture<
        'a,
        Result<Option<Vec<u8>>, merry_runtime::SessionStoreError>,
    > {
        self.inner.read_journal(session_id)
    }

    fn append_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        header: &'a [u8],
        commit: &'a [u8],
    ) -> merry_runtime::SessionStoreFuture<'a, Result<(), merry_runtime::SessionStoreError>> {
        self.inner.append_journal(session_id, header, commit)
    }

    fn replace_journal<'a>(
        &'a self,
        session_id: &'a SessionId,
        data: &'a [u8],
    ) -> merry_runtime::SessionStoreFuture<'a, Result<(), merry_runtime::SessionStoreError>> {
        self.inner.replace_journal(session_id, data)
    }

    fn delete_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> merry_runtime::SessionStoreFuture<'a, Result<(), merry_runtime::SessionStoreError>> {
        self.inner.delete_session(session_id)
    }

    fn subagents_store(
        &self,
        parent_session_id: &SessionId,
    ) -> Option<Arc<dyn merry_runtime::SessionStore>> {
        self.inner
            .subagents_store(parent_session_id)
            .map(|child| Arc::new(Self { inner: child }) as Arc<dyn merry_runtime::SessionStore>)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn coding_runtime_and_subagent_respect_explicit_history_retention_on_non_blob_store() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = JournalOnlyStore::new();
    let root_id = SessionId::new("non-blob-coding-root").expect("id");
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(
        completed_text("child done"),
    )]]));

    // 1. Default (non-explicit) history_retention succeeds for both root and persisted child.
    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            root_id.clone(),
            temp.path(),
            Arc::clone(&provider),
            ModelName::new("test-model").expect("model"),
            process_backend_at(temp.path()),
        )
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(2, 1).expect("cfg"),
        )),
    )
    .session_store(store.clone())
    .build()
    .expect("non-explicit coding runtime should build on 4-method non-blob store")
    .into_runtime();

    let manager = root.subagent_manager().expect("root manager");
    let root_env = manager.live_env().await.expect("live env");
    assert!(!root_env.history_retention_explicit);

    let (child_id, status) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Run on non-blob store.", Some(4))
            .expect("task")
            .with_persistence(SubagentPersistencePolicy::InheritParent),
    )
    .await;
    assert_eq!(status.status, SubagentStatusLabel::Completed);
    let child_store =
        merry_runtime::SessionStore::subagents_store(&store, &root_id).expect("child store view");
    let child_session_id = SessionId::new(child_id.as_str()).expect("child session id");
    assert!(
        child_store
            .read_journal(&child_session_id)
            .await
            .expect("read child journal")
            .is_some(),
        "child subagent must persist its journal onto the non-blob store"
    );
    root.close().await.expect("root closes");

    // 2. Explicit HistoryRetention::archive() fails closed on root AND propagated child.
    let explicit_err = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("explicit-archive-root").expect("id"),
            temp.path(),
            Arc::clone(&provider),
            ModelName::new("test-model").expect("model"),
            process_backend_at(temp.path()),
        )
        .with_history_retention(HistoryRetention::archive()),
    )
    .session_store(store.clone())
    .build()
    .err()
    .expect("explicit archive on non-blob store must fail closed");
    assert!(matches!(
        explicit_err,
        CodingRuntimeBuildError::RuntimeBuild {
            source: RuntimeError::SessionStore {
                source: merry_runtime::SessionStoreError::Unsupported {
                    operation: "archive",
                },
            },
        }
    ));

    let mut explicit_env = live_env_for(
        temp.path(),
        provider,
        "test-model",
        Vec::new(),
        default_governance(),
    );
    explicit_env.history_retention = HistoryRetention::archive();
    explicit_env.history_retention_explicit = true;
    explicit_env.child_session_store = Some(Arc::new(store));
    let factory = CodingChildAgentFactory {
        host: host_for_test(temp.path(), SubagentRoleCatalog::builtin(), 1),
    };
    let task = SubagentTaskSpec::new("Should fail closed.", Some(4))
        .expect("task")
        .with_persistence(SubagentPersistencePolicy::InheritParent);
    let child_err = factory
        .build_child_with_overrides(child_input_with_env(
            "explicit-archive-child",
            task,
            Vec::new(),
            explicit_env,
        ))
        .err()
        .expect("child inheriting explicit archive on non-blob store must fail closed");
    assert!(
        matches!(&child_err, RuntimeError::ChildRuntimeBuild { message } if message.contains("archive")),
        "expected child fail-closed archive error, got {child_err:?}"
    );
}
