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

use merry_runtime::{InMemorySessionStore, SessionStore, SessionStoreError, SessionStoreFuture};
#[derive(Debug, Clone)]
struct JournalOnlyStore(Arc<dyn SessionStore>);
type SFut<'a, T = ()> = SessionStoreFuture<'a, Result<T, SessionStoreError>>;
impl SessionStore for JournalOnlyStore {
    fn read_journal<'a>(&'a self, id: &'a SessionId) -> SFut<'a, Option<Vec<u8>>> {
        self.0.read_journal(id)
    }
    fn append_journal<'a>(&'a self, id: &'a SessionId, h: &'a [u8], c: &'a [u8]) -> SFut<'a> {
        self.0.append_journal(id, h, c)
    }
    fn replace_journal<'a>(&'a self, id: &'a SessionId, d: &'a [u8]) -> SFut<'a> {
        self.0.replace_journal(id, d)
    }
    fn delete_session<'a>(&'a self, id: &'a SessionId) -> SFut<'a> {
        self.0.delete_session(id)
    }
    fn subagents_store(&self, id: &SessionId) -> Option<Arc<dyn SessionStore>> {
        self.0.subagents_store(id).map(|c| Arc::new(Self(c)) as _)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn coding_runtime_non_blob_store_history_retention() {
    use {CodingRuntimeBuildError::RuntimeBuild as Rb, RuntimeError::ChildRuntimeBuild as Crb};
    let (tmp, m) = (tempfile::tempdir().unwrap(), ModelName::new("m").unwrap());
    let (p, rid) = (tmp.path(), SessionId::new("root").unwrap());
    let s = JournalOnlyStore(Arc::new(InMemorySessionStore::new()));
    let prov = Arc::new(FakeModelProvider::new(vec![Ok(completed_text("done"))]));
    let inp = |id| CodingRuntimeInput::new(id, p, prov.clone(), m.clone(), process_backend_at(p));
    let b = |i| CodingRuntimeBuilder::new(i).session_store(s.clone());
    let sub = CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).unwrap());
    let r = b(inp(rid.clone()).with_subagents(sub));
    let root = r.build().unwrap().into_runtime();
    let mgr = root.subagent_manager().unwrap();
    let mut env = mgr.live_env().await.unwrap();
    let task = SubagentTaskSpec::new("w", Some(4)).unwrap();
    let task = task.with_persistence(SubagentPersistencePolicy::InheritParent);
    let (cid, st) = spawn_and_wait_one(mgr, task.clone()).await;
    let cid = SessionId::new(cid.as_str()).unwrap();
    let j = s.subagents_store(&rid).unwrap().read_journal(&cid).await;
    let ok = !env.history_retention_explicit && j.unwrap().is_some();
    assert!(st.status == SubagentStatusLabel::Completed && ok && root.close().await.is_ok());
    let (eid, ar) = (SessionId::new("e").unwrap(), HistoryRetention::archive());
    let err = b(inp(eid).with_history_retention(ar)).build();
    assert!(matches!(err, Err(Rb { source: s }) if s.to_string().contains("'archive'")));
    (env.history_retention, env.history_retention_explicit) = (ar, true);
    let host = host_for_test(p, SubagentRoleCatalog::builtin(), 1);
    let cin = child_input_with_env("c", task, vec![], env);
    let cerr = CodingChildAgentFactory { host }.build_child_with_overrides(cin);
    assert!(matches!(cerr, Err(Crb { message: m }) if m.contains("archive")));
}
