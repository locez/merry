use crate::unified_agent::support::{
    GatedTool, ProviderStep, ScriptedProvider, await_notified, model_name, session_id, text_event,
    tool_call, tool_calls_event,
};
use merry_core::{SessionId, SubagentId};
use merry_runtime::{
    Agent, ChildAgentFactory, ChildAgentInput, FileSessionStore, Runtime, RuntimeError,
    SendSubagentMessageOptions, SendSubagentMessageOutput, SubagentConfig, SubagentManager,
    SubagentTaskSpec, WaitMode, WaitSubagentsOutput, child_agent_config, subagent_registered_tools,
};
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;

pub(crate) struct ClosureChildFactory<F>(pub(crate) F);

impl<F> ChildAgentFactory for ClosureChildFactory<F>
where
    F: Fn(ChildAgentInput) -> Result<Agent, RuntimeError> + Send + Sync,
{
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        (self.0)(input)
    }
}

pub(crate) fn child_factory<F>(f: F) -> Arc<dyn ChildAgentFactory>
where
    F: Fn(ChildAgentInput) -> Result<Agent, RuntimeError> + Send + Sync + 'static,
{
    Arc::new(ClosureChildFactory(f))
}

pub(crate) struct BlockedFirstBuildFactory<F> {
    calls: AtomicUsize,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    first_error: Option<&'static str>,
    subsequent: F,
}

impl<F> BlockedFirstBuildFactory<F>
where
    F: Fn(ChildAgentInput) -> Result<Agent, RuntimeError> + Send + Sync,
{
    pub(crate) fn new(
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
        first_error: Option<&'static str>,
        subsequent: F,
    ) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            entered: Mutex::new(Some(entered)),
            release: Mutex::new(Some(release)),
            first_error,
            subsequent,
        }
    }
}

impl<F> ChildAgentFactory for BlockedFirstBuildFactory<F>
where
    F: Fn(ChildAgentInput) -> Result<Agent, RuntimeError> + Send + Sync,
{
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            if let Some(tx) = self.entered.lock().expect("lock").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().expect("lock").take() {
                let _ = rx.recv();
            }
            if let Some(msg) = self.first_error {
                return Err(RuntimeError::ChildRuntimeBuild {
                    message: msg.to_owned(),
                });
            }
            let rt = Runtime::builder(input.session_id)
                .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
                .build()?;
            return Ok(Agent::new(rt, child_agent_config()));
        }
        (self.subsequent)(input)
    }
}

pub(crate) struct NestedChildFactory {
    pub(crate) middle_provider: ScriptedProvider,
    pub(crate) middle_tool: GatedTool,
    pub(crate) middle_store: Option<FileSessionStore>,
    pub(crate) middle_session_slot: Arc<Mutex<Option<SessionId>>>,
    pub(crate) grand_factory: Arc<dyn ChildAgentFactory>,
    pub(crate) grand_mgr_slot: Arc<Mutex<Option<SubagentManager>>>,
}

impl ChildAgentFactory for NestedChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
        *self.middle_session_slot.lock().expect("lock") = Some(input.session_id.clone());
        let grand_mgr = SubagentManager::new(
            input.session_id.clone(),
            SubagentConfig::default(),
            Arc::clone(&self.grand_factory),
        );
        *self.grand_mgr_slot.lock().expect("lock") = Some(grand_mgr.clone());
        let mut builder = Runtime::builder(input.session_id)
            .model_provider(Arc::new(self.middle_provider.clone()), model_name())
            .register_tool(self.middle_tool.registered("c_tool"))
            .subagent_manager(grand_mgr);
        if let Some(store) = &self.middle_store {
            builder = builder.session_store(store.clone());
        }
        Ok(Agent::new(builder.build()?, child_agent_config()))
    }
}

pub(crate) fn runtime_with_subagents(
    id: &str,
    provider: ScriptedProvider,
    config: SubagentConfig,
    factory: Arc<dyn ChildAgentFactory>,
) -> (Runtime, SubagentManager) {
    let sid = session_id(id);
    let manager = SubagentManager::new(sid.clone(), config, factory);
    let mut builder = Runtime::builder(sid)
        .model_provider(Arc::new(provider), model_name())
        .subagent_manager(manager.clone());
    for tool in subagent_registered_tools(manager.clone()).expect("subagent tools") {
        builder = builder.register_tool(tool);
    }
    (builder.build().expect("runtime builds"), manager)
}

pub(crate) async fn spawn_one(mgr: &SubagentManager, task: &str, turns: u32) -> SubagentId {
    mgr.spawn(
        vec![SubagentTaskSpec::new(task, Some(turns)).expect("valid spec")],
        None,
        CancellationToken::new(),
    )
    .await
    .expect("spawn succeeds")
    .spawned[0]
        .agent_id
        .clone()
}

pub(crate) async fn wait_one(
    mgr: &SubagentManager,
    id: &SubagentId,
    secs: u64,
) -> WaitSubagentsOutput {
    timeout(
        Duration::from_secs(secs),
        mgr.wait(
            std::slice::from_ref(id),
            WaitMode::All,
            Some(Duration::from_secs(secs)),
        ),
    )
    .await
    .expect("wait completes")
    .expect("wait ok")
}

pub(crate) async fn spawn_slot_held_pair<F>(
    parent_id: &str,
    second_spec: (&str, u32),
    build_second: F,
) -> (SubagentManager, GatedTool, SubagentId, SubagentId)
where
    F: Fn(ChildAgentInput) -> Result<Agent, RuntimeError> + Send + Sync + 'static,
{
    let slot_tool = GatedTool::new();
    let slot_tool_clone = slot_tool.clone();
    let built = AtomicUsize::new(0);
    let manager = SubagentManager::new(
        session_id(parent_id),
        SubagentConfig::default(),
        child_factory(move |input| {
            if built.fetch_add(1, Ordering::SeqCst) == 0 {
                let p1 = ScriptedProvider::new(vec![
                    ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                        "slot-hold",
                        "slot_tool",
                        json!({"query": "hold"}),
                    )]))]),
                    ProviderStep::Events(vec![Ok(text_event("slot holder done"))]),
                ]);
                let rt = Runtime::builder(input.session_id)
                    .model_provider(Arc::new(p1), model_name())
                    .register_tool(slot_tool_clone.registered("slot_tool"))
                    .build()?;
                Ok(Agent::new(rt, child_agent_config()))
            } else {
                build_second(input)
            }
        }),
    );
    let spawned = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("hold slot", Some(4)).expect("spec 1"),
                SubagentTaskSpec::new(second_spec.0, Some(second_spec.1)).expect("spec 2"),
            ],
            Some(1),
            CancellationToken::new(),
        )
        .await
        .expect("spawn batch");
    let c1 = spawned.spawned[0].agent_id.clone();
    let c2 = spawned.spawned[1].agent_id.clone();
    await_notified(&slot_tool.entered, "child 1 entered slot_tool").await;
    (manager, slot_tool, c1, c2)
}

pub(crate) async fn start_blocked_cold_wake<F>(
    parent_id: &str,
    config: SubagentConfig,
    store: FileSessionStore,
    first_error: &'static str,
    subsequent: F,
) -> (
    SubagentManager,
    Runtime,
    SubagentId,
    JoinHandle<Result<SendSubagentMessageOutput, RuntimeError>>,
    std::sync::mpsc::Sender<()>,
)
where
    F: Fn(ChildAgentInput) -> Result<Agent, RuntimeError> + Send + Sync + 'static,
{
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let sid = session_id(parent_id);
    let manager = SubagentManager::new(
        sid.clone(),
        config,
        Arc::new(BlockedFirstBuildFactory::new(
            entered_tx,
            release_rx,
            Some(first_error),
            subsequent,
        )),
    );
    let parent_rt = Runtime::builder(sid)
        .model_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name())
        .session_store(store)
        .subagent_manager(manager.clone())
        .build()
        .expect("parent builds");
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let agent_id = manager
        .spawn(
            vec![SubagentTaskSpec::new("pre-cancelled for cold wake", Some(4)).expect("spec")],
            None,
            pre_cancel,
        )
        .await
        .expect("spawn")
        .spawned[0]
        .agent_id
        .clone();
    let (wake_mgr, wake_id) = (manager.clone(), agent_id.clone());
    let wake_task = tokio::spawn(async move {
        wake_mgr
            .send_message_with_options(
                &wake_id,
                "failing cold wake".to_owned(),
                SendSubagentMessageOptions::default(),
            )
            .await
    });
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cold wake entered factory");
    })
    .await
    .expect("join");
    (manager, parent_rt, agent_id, wake_task, release_tx)
}

pub(crate) async fn spawn_three_level_hierarchy(
    root_id: &str,
    middle_store: Option<FileSessionStore>,
    grand_factory: Arc<dyn ChildAgentFactory>,
    grand_tool: &GatedTool,
) -> (
    SubagentManager,
    SubagentManager,
    SessionId,
    SubagentId,
    SubagentId,
) {
    let middle_tool = GatedTool::new();
    let middle_provider =
        ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(tool_calls_event(
            vec![tool_call("c-hold", "c_tool", json!({"query": "hold"}))],
        ))])]);
    let middle_session_slot = Arc::new(Mutex::new(None));
    let grand_mgr_slot = Arc::new(Mutex::new(None));
    let root_mgr = SubagentManager::new(
        session_id(root_id),
        SubagentConfig::default(),
        Arc::new(NestedChildFactory {
            middle_provider,
            middle_tool: middle_tool.clone(),
            middle_store,
            middle_session_slot: Arc::clone(&middle_session_slot),
            grand_factory,
            grand_mgr_slot: Arc::clone(&grand_mgr_slot),
        }),
    );
    let child_id = spawn_one(&root_mgr, "middle child", 4).await;
    await_notified(&middle_tool.entered, "middle child active").await;
    let middle_sid = middle_session_slot
        .lock()
        .expect("lock")
        .clone()
        .expect("middle sid");
    let grand_mgr = grand_mgr_slot
        .lock()
        .expect("lock")
        .clone()
        .expect("grand_mgr");
    let gc_id = spawn_one(&grand_mgr, "grandchild", 6).await;
    await_notified(&grand_tool.entered, "grandchild active").await;
    (root_mgr, grand_mgr, middle_sid, child_id, gc_id)
}
