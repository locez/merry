use super::pillar_a::{apply_live_settings, spawn_and_wait_one};
use super::*;
use crate::{CodingRuntimeBuilder, CodingRuntimeInput, CodingSubagentsConfig, SubagentRoleOverlay};
use merry_core::{ProviderName, SessionId, ToolName};
use merry_llm::{
    FinishReason, GenerationConfig, ModelCapabilities, ModelError, ModelEvent, ModelEventStream,
    ModelName, ModelOutput, ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse,
    ModelRetryPolicy, ModelStreamContext, ModelToolCall, ModelToolCallId, ReasoningEffort,
    ToolArguments, testing::FakeModelProvider,
};
use merry_runtime::{
    Agent, AgentConfig, AgentModelSelection, AgentSettingsUpdate, FileSessionStore, LoadedSession,
    SendSubagentMessageOptions, SendSubagentMessageOutcome, StepContext, SubagentConfig,
    SubagentPersistencePolicy, SubagentStatusLabel, SubagentTaskSpec, TurnRequest, WaitMode,
};
use serde_json::json;
use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

fn tool_call_turn(call_id: &str, tool: &str, args: serde_json::Value) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new(call_id).expect("call id"),
                ToolName::new(tool).expect("tool name"),
                ToolArguments::try_from(args).expect("args"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
    }
}

/// Blocker 1: `apply_parent_capabilities` must NOT mark `allowed_tools_explicit = true`,
/// so role-default tool profiles (`review` denies `apply_patch`; `explore` denies
/// `request_permissions` / `browser_tab`) remain active through `SubagentManager::spawn`
/// AND across 0.2 session resume cold-wake.
#[tokio::test(flavor = "current_thread")]
async fn blocker1_role_default_tools_enforced_through_manager_spawn_and_0_2_cold_wake() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let sessions_dir = temp.path().join("sessions");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("target.txt"), "original\n").expect("seed file");

    // 1. review role attempts apply_patch -> must be denied (target.txt stays untouched).
    let review_provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_turn(
            "rev-patch",
            "apply_patch",
            json!({
                "patch": "*** Begin Patch\n*** Update File: target.txt\n@@\n-original\n+mutated\n*** End Patch\n"
            }),
        ))],
        vec![Ok(completed_text("review done"))],
    ]));
    let review_root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("blocker1-review-root").expect("id"),
            &workspace,
            review_provider.clone(),
            ModelName::new("test-model").expect("model"),
            process_backend_at(&workspace),
        )
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(2, 1).expect("cfg"),
        )),
    )
    .build()
    .expect("review root builds")
    .into_runtime();

    let (_, review_status) = spawn_and_wait_one(
        review_root.subagent_manager().expect("mgr"),
        SubagentTaskSpec::new("Review target.txt.", Some(4))
            .expect("task")
            .with_role(Some("review".to_owned()))
            .expect("role"),
    )
    .await;
    assert_eq!(review_status.status, SubagentStatusLabel::Completed);
    assert_eq!(
        std::fs::read_to_string(workspace.join("target.txt")).expect("read target"),
        "original\n",
        "review role default tools must deny apply_patch"
    );
    review_root.close().await.expect("close review root");

    // 2. explore role attempts request_permissions & browser_tab -> both denied;
    //    then persists to store and cold-wakes on a resumed parent to run read_file.
    let explore_provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![
                    ModelOutput::tool_call(ModelToolCall::new(
                        ModelToolCallId::new("exp-perm").expect("id"),
                        ToolName::new("request_permissions").expect("tool"),
                        ToolArguments::try_from(json!({
                            "reason": "should be denied",
                            "requested": {"network": true},
                            "for_action": { "command": "printf nope", "cwd": "." }
                        }))
                        .expect("args"),
                    )),
                    ModelOutput::tool_call(ModelToolCall::new(
                        ModelToolCallId::new("exp-browser").expect("id"),
                        ToolName::new("browser_tab").expect("tool"),
                        ToolArguments::try_from(json!({"action": "list"})).expect("args"),
                    )),
                ],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        vec![Ok(completed_text("explore initial done"))],
    ]));
    let store = FileSessionStore::new(&sessions_dir);
    let root_id = SessionId::new("blocker1-explore-root").expect("id");
    let explore_root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            root_id.clone(),
            &workspace,
            explore_provider,
            ModelName::new("test-model").expect("model"),
            process_backend_at(&workspace),
        )
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(2, 1).expect("cfg"),
        )),
    )
    .session_store(store.clone())
    .build()
    .expect("explore root builds")
    .into_runtime();

    let (explore_id, explore_status) = spawn_and_wait_one(
        explore_root.subagent_manager().expect("mgr"),
        SubagentTaskSpec::new("Explore workspace.", Some(4))
            .expect("task")
            .with_role(Some("explore".to_owned()))
            .expect("role")
            .with_persistence(SubagentPersistencePolicy::InheritParent),
    )
    .await;
    assert_eq!(explore_status.status, SubagentStatusLabel::Completed);
    let inspect_before = explore_root
        .inspect_subagent(&explore_id)
        .await
        .expect("inspect explore");
    let failed_call_ids: Vec<&str> = inspect_before
        .transcript
        .iter()
        .filter_map(|item| match item {
            merry_runtime::SessionTranscriptItem::ToolResult {
                call_id, result, ..
            } if result.status() == merry_core::ToolCallResultStatus::Failed => {
                Some(call_id.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(
        failed_call_ids.contains(&"exp-perm"),
        "explore role must deny request_permissions: {failed_call_ids:?}"
    );
    assert!(
        failed_call_ids.contains(&"exp-browser"),
        "explore role must deny browser_tab: {failed_call_ids:?}"
    );
    explore_root.save_session().await.expect("save root");
    explore_root.close().await.expect("close explore root");

    // 3. Resume parent session and cold-wake the 0.2 persisted explore child:
    //    `read_file` (role default) must succeed, while `apply_patch` stays denied.
    let wake_provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![
                    ModelOutput::tool_call(ModelToolCall::new(
                        ModelToolCallId::new("wake-read").expect("id"),
                        ToolName::new("read_file").expect("tool"),
                        ToolArguments::try_from(json!({ "path": "target.txt" })).expect("args"),
                    )),
                    ModelOutput::tool_call(ModelToolCall::new(
                        ModelToolCallId::new("wake-patch").expect("id"),
                        ToolName::new("apply_patch").expect("tool"),
                        ToolArguments::try_from(json!({
                            "patch": "*** Begin Patch\n*** Update File: target.txt\n@@\n-original\n+hacked\n*** End Patch\n"
                        }))
                        .expect("args"),
                    )),
                ],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        vec![Ok(completed_text("cold wake done"))],
    ]));
    let loaded = LoadedSession::load(&store, &root_id)
        .await
        .expect("load saved root");
    let resumed_root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            root_id.clone(),
            &workspace,
            wake_provider,
            ModelName::new("test-model").expect("model"),
            process_backend_at(&workspace),
        )
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(2, 1).expect("cfg"),
        )),
    )
    .session_store(store)
    .with_loaded_session(loaded)
    .build()
    .expect("resume root")
    .into_runtime();

    let resumed_mgr = resumed_root.subagent_manager().expect("resumed mgr");
    let wake_out = resumed_mgr
        .send_message_with_options(
            &explore_id,
            "Read target.txt after resume.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("cold wake");
    assert_eq!(wake_out.outcome, SendSubagentMessageOutcome::Woken);
    let waited = resumed_mgr
        .wait(
            std::slice::from_ref(&explore_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait cold wake");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);

    let inspect_after = resumed_root
        .inspect_subagent(&explore_id)
        .await
        .expect("inspect after cold wake");
    let read_succeeded = inspect_after.transcript.iter().any(|item| {
        matches!(
            item,
            merry_runtime::SessionTranscriptItem::ToolResult {
                call_id,
                result,
                ..
            } if call_id.as_str() == "wake-read"
                && result.status() == merry_core::ToolCallResultStatus::Succeeded
        )
    });
    assert!(
        read_succeeded,
        "0.2 persisted explore child must keep role-default read_file on cold-wake"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("target.txt")).expect("read target"),
        "original\n",
        "cold-woken explore child must still deny apply_patch"
    );
    resumed_root.close().await.expect("close resumed root");
}

struct BlockingGrandchildProvider {
    provider_name: ProviderName,
    capabilities: ModelCapabilities,
    depth1_called: AtomicBool,
    grandchild_started: Arc<Notify>,
    grandchild_dropped: Arc<AtomicBool>,
}

struct DropFlagGuard(Arc<AtomicBool>);

impl Drop for DropFlagGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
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
        _request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            if !self.depth1_called.swap(true, Ordering::SeqCst) {
                let event = tool_call_turn(
                    "d1-spawn-d2",
                    "spawn_subagents",
                    json!({
                        "tasks": [{
                            "task": "Block forever until cancelled"
                        }],
                        "wait": "all"
                    }),
                );
                let stream: ModelEventStream =
                    Box::pin(futures_util::stream::once(async move { Ok(event) }));
                return Ok(stream);
            }
            let started = Arc::clone(&self.grandchild_started);
            let dropped = Arc::clone(&self.grandchild_dropped);
            let stream: ModelEventStream = Box::pin(futures_util::stream::once(async move {
                let _guard = DropFlagGuard(dropped);
                started.notify_waiters();
                std::future::pending::<Result<ModelEvent, ModelError>>().await
            }));
            Ok(stream)
        })
    }
}

/// Blocker 2: `root.close().await` recursively cancels and reaps a blocking
/// `depth = 2` grandchild spawned by `depth = 1` before returning.
#[tokio::test(flavor = "current_thread")]
async fn blocker2_root_close_cancels_and_reaps_blocking_depth2_grandchild() {
    let temp = tempfile::tempdir().expect("tempdir");
    let grandchild_started = Arc::new(Notify::new());
    let grandchild_dropped = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(BlockingGrandchildProvider {
        provider_name: ProviderName::new("blocking-grandchild").expect("provider name"),
        capabilities: ModelCapabilities::new(true, true, true, true, None, None).expect("caps"),
        depth1_called: AtomicBool::new(false),
        grandchild_started: Arc::clone(&grandchild_started),
        grandchild_dropped: Arc::clone(&grandchild_dropped),
    });

    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("blocker2-root").expect("id"),
            temp.path(),
            provider,
            ModelName::new("test-model").expect("model"),
            process_backend_at(temp.path()),
        )
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(4, 2).expect("cfg"),
        )),
    )
    .build()
    .expect("root builds")
    .into_runtime();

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
        .expect("depth=2 grandchild must start");
    assert!(
        !grandchild_dropped.load(Ordering::SeqCst),
        "grandchild should still be blocked before root.close()"
    );

    tokio::time::timeout(Duration::from_secs(5), root.close())
        .await
        .expect("root.close() must not hang")
        .expect("root.close() succeeds");

    assert!(
        grandchild_dropped.load(Ordering::SeqCst),
        "depth=2 grandchild task must be cancelled and reaped before root.close() returns"
    );
}

/// Blocker 4: Hot-waking a role child with pinned `reasoning_effort = "low"`
/// after parent switches model/window while keeping `reasoning_effort = "high"`
/// must keep `"low"` on the child.
#[tokio::test(flavor = "current_thread")]
async fn blocker4_hot_wake_preserves_role_pinned_reasoning_effort() {
    let temp = tempfile::tempdir().expect("tempdir");
    let provider_v1 = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        "turn 1 low",
    ))]));
    let provider_v2 = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        "turn 2 low on v2",
    ))]));

    let mut catalog = SubagentRoleCatalog::builtin();
    catalog
        .apply_role_overlay(
            "explore",
            SubagentRoleOverlay {
                reasoning_effort: Some(ReasoningEffort::new("low").expect("low")),
                ..Default::default()
            },
        )
        .expect("overlay");

    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("blocker4-root").expect("id"),
            temp.path(),
            provider_v1.clone(),
            ModelName::new("model-v1").expect("model"),
            process_backend_at(temp.path()),
        )
        .with_subagents(
            CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("cfg"))
                .with_role_catalog(catalog),
        ),
    )
    .build()
    .expect("root builds")
    .into_runtime();

    let high_gen = GenerationConfig::default()
        .with_reasoning_effort(Some(ReasoningEffort::new("high").expect("high")));
    apply_live_settings(
        &root,
        AgentSettingsUpdate::default().with_generation_config(high_gen.clone()),
    )
    .await;

    let manager = root.subagent_manager().expect("mgr");
    let (agent_id, status1) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Explore with low reasoning.", Some(4))
            .expect("task")
            .with_role(Some("explore".to_owned()))
            .expect("role"),
    )
    .await;
    assert_eq!(status1.status, SubagentStatusLabel::Completed);
    assert_eq!(
        provider_v1.recorded_requests()[0]
            .generation()
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("low"),
        "turn 1 must honor role reasoning_effort = low"
    );

    // Parent switches primary model and window while keeping parent reasoning_effort = high.
    apply_live_settings(
        &root,
        AgentSettingsUpdate::default()
            .with_primary_model(AgentModelSelection::new(
                provider_v2.clone(),
                ModelName::new("model-v2").expect("model"),
                ModelRetryPolicy::disabled(),
            ))
            .with_context_window_tokens(NonZeroU64::new(180_000))
            .with_generation_config(high_gen),
    )
    .await;

    let wake = manager
        .send_message_with_options(
            &agent_id,
            "Continue exploring.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);
    let waited2 = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait 2");
    assert_eq!(waited2.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(provider_v2.recorded_requests().len(), 1);
    assert_eq!(
        provider_v2.recorded_requests()[0].model().as_str(),
        "model-v2"
    );
    assert_eq!(
        provider_v2.recorded_requests()[0]
            .generation()
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("low"),
        "hot-wake must preserve role-pinned reasoning_effort = low instead of overwriting with parent high"
    );
}

/// Parallel `role = "explore"` children sharing the same `working_dir` (with
/// `write_scope` omitted) must NOT trigger `OverlappingWriteScope`, must resolve
/// to `write_scope == []`, and must stay read-only at tool/sandbox boundaries.
#[tokio::test(flavor = "current_thread")]
async fn parallel_explore_children_sharing_working_dir_stay_read_only_without_conflict() {
    use merry_runtime::{AgentLoopConfig, AgentLoopStatus, StepInput};

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let crate_dir = workspace.join("crates/foo");
    std::fs::create_dir_all(&crate_dir).expect("create crates/foo");
    std::fs::write(crate_dir.join("lib.rs"), "pub fn untouched() {}\n").expect("seed lib.rs");

    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        // Parent spawns two parallel explore children sharing working_dir = "crates/foo".
        vec![Ok(tool_call_turn(
            "spawn-two-explore",
            "spawn_subagents",
            json!({
                "tasks": [
                    {
                        "task": "Explore crates/foo (child A).",
                        "name": "explore-a",
                        "role": "explore",
                        "working_dir": "crates/foo"
                    },
                    {
                        "task": "Explore crates/foo (child B).",
                        "name": "explore-b",
                        "role": "explore",
                        "working_dir": "crates/foo"
                    }
                ],
                "wait": "all"
            }),
        ))],
        // Child A tries apply_patch (must be denied).
        vec![Ok(tool_call_turn(
            "a-patch",
            "apply_patch",
            json!({
                "patch": "*** Begin Patch\n*** Update File: lib.rs\n@@\n-pub fn untouched() {}\n+pub fn mutated() {}\n*** End Patch\n"
            }),
        ))],
        // Child B finishes directly.
        vec![Ok(completed_text("explore B done"))],
        // Child A finishes after patch denial.
        vec![Ok(completed_text("explore A done"))],
        // Parent finishes.
        vec![Ok(completed_text("parent synthesized both explores"))],
    ]));

    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("parallel-explore-working-dir").expect("id"),
            &workspace,
            provider.clone(),
            ModelName::new("test-model").expect("model"),
            process_backend_at(&workspace),
        )
        .with_subagents(CodingSubagentsConfig::enabled(
            SubagentConfig::new(4, 1).expect("cfg"),
        )),
    )
    .build()
    .expect("root builds")
    .into_runtime();

    let result = Agent::new(
        root.clone(),
        AgentConfig::from_loop_config(AgentLoopConfig::new(4).expect("valid loop config")),
    )
    .run_turn(TurnRequest::new(
        StepInput::user_text("Run two parallel explore checks.").expect("valid input"),
        StepContext::default(),
    ))
    .await
    .expect("agent loop succeeds");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);

    // Inspect the spawn_subagents tool result recorded in parent runtime:
    // both tasks must be spawned (zero rejected) with empty write_scope omitted in slim JSON.
    let spawn_output = root
        .read_tool_output(&merry_core::ToolCallId::new("spawn-two-explore").expect("valid"))
        .await
        .expect("read tool output")
        .expect("spawn output present");
    let spawn_json: serde_json::Value =
        serde_json::from_str(spawn_output.as_str()).expect("spawn output JSON");
    assert_eq!(spawn_json["spawned"].as_array().map(Vec::len), Some(2));
    assert_eq!(spawn_json["rejected"].as_array().map(Vec::len), Some(0));
    for spawned in spawn_json["spawned"].as_array().expect("spawned array") {
        assert!(
            spawned.get("write_scope").is_none(),
            "read-only explore child must have empty write_scope omitted: {spawned}"
        );
    }

    // Both children must have observed `write_scope: []` in their runtime scope context
    // and lib.rs must remain untouched.
    let child_scope_requests: Vec<_> = provider
        .recorded_requests()
        .into_iter()
        .filter(|req| {
            req.dynamic_messages().iter().any(|msg| {
                let text = msg.content().as_text();
                text.contains("<merry_subagent_workspace_scope>")
                    && text.contains("working_dir: \"crates/foo\"")
            })
        })
        .collect();
    assert!(
        child_scope_requests.len() >= 2,
        "expected both explore children to run with working_dir crates/foo"
    );
    for req in &child_scope_requests {
        let scope_text = req
            .dynamic_messages()
            .iter()
            .map(|msg| msg.content().as_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            scope_text.contains("write_scope: []"),
            "explore child scope must be read-only: {scope_text}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(crate_dir.join("lib.rs")).expect("read lib.rs"),
        "pub fn untouched() {}\n",
        "read-only explore child must not mutate crates/foo/lib.rs"
    );
    root.close().await.expect("close root");
}

/// Waking a role-capped `explore` child (role `max_model_turns = 2`, global ceiling `80`)
/// after it hits `Blocked` via LLM `send_subagent_message` must preserve the role's 2-turn
/// limit on both hot-wake AND post-restart cold-wake (never elevating to 80).
#[tokio::test(flavor = "current_thread")]
async fn waking_blocked_role_child_preserves_role_turn_cap_on_hot_and_cold_wake() {
    use crate::SubagentModelOverride;
    use merry_runtime::{AgentLoopConfig, AgentLoopStatus, StepInput};

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let sessions_dir = temp.path().join("sessions");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&sessions_dir).expect("sessions");
    std::fs::write(workspace.join("README.md"), "hello\n").expect("seed readme");

    let many_read_turns = |prefix: &str, count: usize| {
        (1..=count)
            .map(|idx| {
                vec![Ok(tool_call_turn(
                    &format!("{prefix}-t{idx}"),
                    "read_file",
                    json!({ "path": "README.md" }),
                ))]
            })
            .collect::<Vec<_>>()
    };

    let store = FileSessionStore::new(&sessions_dir);
    let root_id = SessionId::new("role-cap-wake-root").expect("session id");
    let build_root = |parent_provider: Arc<FakeModelProvider>,
                      explore_provider: Arc<FakeModelProvider>,
                      loaded: Option<LoadedSession>| {
        let mut catalog = SubagentRoleCatalog::builtin();
        catalog
            .apply_role_overlay(
                "explore",
                SubagentRoleOverlay {
                    max_model_turns: Some(2),
                    model_override: Some(SubagentModelOverride {
                        provider: explore_provider,
                        model: ModelName::new("explore-model").expect("model"),
                        context_window_tokens: None,
                        catalog_context_window: None,
                    }),
                    ..Default::default()
                },
            )
            .expect("explore role overlay");
        let mut builder = CodingRuntimeBuilder::new(
            CodingRuntimeInput::new(
                root_id.clone(),
                &workspace,
                parent_provider,
                ModelName::new("parent-model").expect("model"),
                process_backend_at(&workspace),
            )
            .with_subagents(
                CodingSubagentsConfig::enabled(
                    SubagentConfig::new(2, 1)
                        .expect("cfg")
                        .with_model_turn_bounds(1, Some(80))
                        .expect("bounds"),
                )
                .with_role_catalog(catalog),
            ),
        )
        .session_store(store.clone());
        if let Some(loaded) = loaded {
            builder = builder.with_loaded_session(loaded);
        }
        builder.build().expect("root builds").into_runtime()
    };

    // Phase 1 + 2 (same process):
    // Explore provider has 10 scripted tool-call turns available, so if either the initial run
    // or hot-wake elevated max_model_turns to 80, the child would burn >2 turns per wake.
    let parent_v1 = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_turn(
            "parent-spawn-explore",
            "spawn_subagents",
            json!({
                "tasks": [{
                    "task": "Explore README.md thoroughly.",
                    "role": "explore"
                }],
                "wait": "all"
            }),
        ))],
        vec![Ok(tool_call_turn(
            "parent-hot-wake",
            "send_subagent_message",
            json!({
                "agent_id": "agent-1",
                "message": "Continue exploring (hot wake).",
                "wait": true
            }),
        ))],
        vec![Ok(completed_text("parent phase 1+2 done"))],
    ]));
    let explore_v1 = Arc::new(FakeModelProvider::new_turns(many_read_turns("hot", 10)));

    let root = build_root(parent_v1, explore_v1.clone(), None);
    let result = Agent::new(
        root.clone(),
        AgentConfig::from_loop_config(AgentLoopConfig::new(5).expect("loop cfg")),
    )
    .run_turn(TurnRequest::new(
        StepInput::user_text("Delegate and hot-wake explore.").expect("input"),
        StepContext::default(),
    ))
    .await
    .expect("phase 1+2 loop");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);

    assert_eq!(
        explore_v1.recorded_requests().len(),
        4,
        "initial (2) + hot-wake (2) must strictly stop at role max_model_turns=2"
    );
    let snapshot_after_hot = root
        .subagent_snapshot()
        .await
        .expect("subagent snapshot present");
    assert_eq!(snapshot_after_hot.len(), 1);
    assert_eq!(snapshot_after_hot[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(snapshot_after_hot[0].turns_used, 4);
    let hot_wake_json: serde_json::Value = serde_json::from_str(
        root.read_tool_output(&merry_core::ToolCallId::new("parent-hot-wake").expect("valid"))
            .await
            .expect("read hot wake output")
            .expect("hot wake output present")
            .as_str(),
    )
    .expect("hot wake output JSON");
    assert_eq!(hot_wake_json["status"], "blocked");
    assert_eq!(
        hot_wake_json["wait_result"]["agents"][0]["error"]["code"],
        "subagent_max_model_turns_reached"
    );

    root.save_session().await.expect("save root session");
    root.close().await.expect("close root");

    // Phase 3 (cold-wake after session resume):
    // Explore provider again offers 10 turns; cold-wake must strictly stop at 2 turns (not 80).
    let parent_v2 = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_turn(
            "parent-cold-wake",
            "send_subagent_message",
            json!({
                "agent_id": "agent-1",
                "message": "Continue exploring (cold wake).",
                "wait": true
            }),
        ))],
        vec![Ok(completed_text("parent cold-wake done"))],
    ]));
    let explore_v2 = Arc::new(FakeModelProvider::new_turns(many_read_turns("cold", 10)));
    let loaded = LoadedSession::load(&store, &root_id)
        .await
        .expect("load saved root");
    let resumed_root = build_root(parent_v2, explore_v2.clone(), Some(loaded));
    let cold_result = Agent::new(
        resumed_root.clone(),
        AgentConfig::from_loop_config(AgentLoopConfig::new(4).expect("loop cfg")),
    )
    .run_turn(TurnRequest::new(
        StepInput::user_text("Cold-wake explore child.").expect("input"),
        StepContext::default(),
    ))
    .await
    .expect("cold-wake loop");
    assert_eq!(cold_result.status(), &AgentLoopStatus::Completed);

    assert_eq!(
        explore_v2.recorded_requests().len(),
        2,
        "cold-wake must strictly honor role max_model_turns=2 (not global 80)"
    );
    let snapshot_after_cold = resumed_root
        .subagent_snapshot()
        .await
        .expect("subagent snapshot after cold wake");
    assert_eq!(snapshot_after_cold[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(snapshot_after_cold[0].turns_used, 6);
    let cold_wake_json: serde_json::Value = serde_json::from_str(
        resumed_root
            .read_tool_output(&merry_core::ToolCallId::new("parent-cold-wake").expect("valid"))
            .await
            .expect("read cold wake output")
            .expect("cold wake output present")
            .as_str(),
    )
    .expect("cold wake output JSON");
    assert_eq!(cold_wake_json["status"], "blocked");
    assert_eq!(
        cold_wake_json["wait_result"]["agents"][0]["error"]["code"],
        "subagent_max_model_turns_reached"
    );
    resumed_root.close().await.expect("close resumed root");
}

/// Under an unbounded global ceiling (`None`) and a role-capped `explore` (`max_model_turns = 2`),
/// an explicit `Some(1)` child hitting `subagent_max_model_turns_reached` and hot-woken without
/// `extra_model_turns` must renew to the role cap (`2`), never elevating to unbounded (`None`).
#[tokio::test(flavor = "current_thread")]
async fn hot_waking_explicit_capped_role_child_under_unbounded_global_obeys_role_cap() {
    use crate::SubagentModelOverride;

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("README.md"), "hello\n").expect("seed readme");

    let explore_provider = Arc::new(FakeModelProvider::new_turns(
        (1..=10)
            .map(|idx| {
                vec![Ok(tool_call_turn(
                    &format!("exp-t{idx}"),
                    "read_file",
                    json!({ "path": "README.md" }),
                ))]
            })
            .collect(),
    ));
    let mut catalog = SubagentRoleCatalog::builtin();
    catalog
        .apply_role_overlay(
            "explore",
            SubagentRoleOverlay {
                max_model_turns: Some(2),
                model_override: Some(SubagentModelOverride {
                    provider: explore_provider.clone(),
                    model: ModelName::new("explore-model").expect("model"),
                    context_window_tokens: None,
                    catalog_context_window: None,
                }),
                ..Default::default()
            },
        )
        .expect("explore overlay");

    let root = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("role-cap-hot-wake-unbounded").expect("id"),
            &workspace,
            Arc::new(FakeModelProvider::new(Vec::new())),
            ModelName::new("parent-model").expect("model"),
            process_backend_at(&workspace),
        )
        .with_subagents(
            CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("unbounded cfg"))
                .with_role_catalog(catalog),
        ),
    )
    .build()
    .expect("root builds")
    .into_runtime();

    let manager = root.subagent_manager().expect("mgr");
    let (agent_id, blocked) = spawn_and_wait_one(
        manager,
        SubagentTaskSpec::new("Explore with explicit 1-turn cap.", Some(1))
            .expect("task")
            .with_role(Some("explore".to_owned()))
            .expect("role"),
    )
    .await;
    assert_eq!(blocked.status, SubagentStatusLabel::Blocked);
    assert_eq!(
        blocked.diagnostics.as_ref().map(|d| d.code()),
        Some("subagent_max_model_turns_reached")
    );
    assert_eq!(explore_provider.recorded_requests().len(), 1);

    let wake = manager
        .send_message_with_options(
            &agent_id,
            "Continue exploring.".to_owned(),
            SendSubagentMessageOptions::default(),
        )
        .await
        .expect("hot wake succeeds");
    assert_eq!(wake.outcome, SendSubagentMessageOutcome::Woken);
    let waited = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait completes");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(
        explore_provider.recorded_requests().len(),
        3,
        "explicit initial (1) + hot wake renewed to role cap (2) = 3 total turns"
    );
    root.close().await.expect("close root");
}
