use crate::{
    CodingPermissionPolicy, CodingRuntime, CodingRuntimeBuilder, CodingRuntimeInput,
    CodingSubagentsConfig,
    tests::{process_backend, run_turn},
};
use merry_core::{SessionId, ToolName};
use merry_llm::{
    FinishReason, ModelError, ModelEvent, ModelInputItem, ModelName, ModelOutput, ModelProvider,
    ModelRequest, ModelResponse, ModelRetryPolicy, ModelToolCall, ModelToolCallId, ToolArguments,
    testing::FakeModelProvider,
};
use merry_runtime::{
    AfterModelDecision, AfterModelStepContext, AfterToolCallContext, AfterToolDecision,
    BeforeModelDecision, BeforeModelStepContext, BeforeToolCallContext, BeforeToolDecision,
    CompactionConfig, HookFuture, HookSubscriptions, PromptBlock, RuntimeHookHandler, StepContext,
    StepInput, SubagentConfig, SubagentStatusLabel, SubagentTaskSpec, ToolHookFilter, WaitMode,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(path, content).expect("write fixture file");
    }
}

fn tool_turn(calls: &[(&str, &str, Value)]) -> Vec<Result<ModelEvent, ModelError>> {
    let outputs = calls
        .iter()
        .map(|(id, tool, args)| {
            ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new(id).expect("call id"),
                ToolName::new(tool).expect("tool name"),
                ToolArguments::try_from(args.clone()).expect("args"),
            ))
        })
        .collect();
    vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(outputs, FinishReason::ToolCalls, None),
    })]
}

fn read_turn(id: &str, path: &str) -> Vec<Result<ModelEvent, ModelError>> {
    tool_turn(&[(id, "read_file", json!({ "path": path }))])
}

fn done_turn(text: &str) -> Vec<Result<ModelEvent, ModelError>> {
    vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    })]
}

fn items_text(items: &[ModelInputItem]) -> String {
    items
        .iter()
        .filter_map(|item| match item {
            ModelInputItem::Message(msg) => Some(msg.content().as_text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn volatile_text(req: &ModelRequest) -> String {
    items_text(req.turn_volatile_input())
}

fn non_volatile_text(req: &ModelRequest) -> String {
    items_text(&req.input()[..req.turn_volatile_start()])
}

fn coding_input(
    session_id: &str,
    root: &Path,
    provider: Arc<dyn ModelProvider>,
) -> CodingRuntimeInput {
    CodingRuntimeInput::new(
        SessionId::new(session_id).expect("session id"),
        root,
        provider,
        ModelName::new("test-model").expect("model"),
        process_backend(),
    )
    .with_automatic_compaction(CompactionConfig::disabled())
    .with_retry_policy(ModelRetryPolicy::disabled())
}

async fn run_user(coding: &CodingRuntime, prompt: &str) {
    run_turn(
        coding.runtime(),
        StepInput::user_text(prompt).expect("input"),
        StepContext::default(),
        coding.loop_config(),
    )
    .await
    .expect("turn completes");
}

#[tokio::test(flavor = "current_thread")]
async fn read_and_patch_inject_subtree_rules_in_volatile_tail_with_identical_stable_prefix() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_tree(
        temp.path(),
        &[
            ("AGENTS.md", "Root project rule.\n"),
            ("web/AGENTS.md", "Use strict TypeScript.\n"),
            ("web/src/app.ts", "export const x = 1;\n"),
            ("crates/api/AGENTS.md", "No unwrap in api.\n"),
            ("crates/api/lib.rs", "pub fn v() -> u8 { 1 }\n"),
        ],
    );
    let patch = "*** Begin Patch\n*** Update File: crates/api/lib.rs\n@@\n-pub fn v() -> u8 { 1 }\n+pub fn v() -> u8 { 2 }\n*** End Patch";
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        read_turn("c1", "web/src/app.ts"),
        tool_turn(&[("c2", "apply_patch", json!({ "patch": patch }))]),
        done_turn("done"),
    ]));
    let coding = CodingRuntimeBuilder::new(coding_input(
        "subtree-read-patch",
        temp.path(),
        provider.clone(),
    ))
    .permission_policy(CodingPermissionPolicy::fully_trusted())
    .build()
    .expect("builds");

    run_user(&coding, "Inspect web and update api.").await;

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        reqs[0].stable_prefix_messages(),
        reqs[1].stable_prefix_messages()
    );
    assert_eq!(
        reqs[0].stable_prefix_messages(),
        reqs[2].stable_prefix_messages()
    );

    assert!(!volatile_text(&reqs[0]).contains("merry_subtree_project_rules"));
    let v1 = volatile_text(&reqs[1]);
    assert!(v1.contains("<merry_subtree_project_rules>"));
    assert!(v1.contains("project-rules-source:web/AGENTS.md"));
    assert!(v1.contains("Use strict TypeScript."));
    assert!(!v1.contains("Root project rule."));
    assert!(!non_volatile_text(&reqs[1]).contains("merry_subtree_project_rules"));

    let v2 = volatile_text(&reqs[2]);
    assert!(v2.contains("project-rules-source:web/AGENTS.md"));
    assert!(v2.contains("project-rules-source:crates/api/AGENTS.md"));
    assert!(v2.contains("No unwrap in api."));
}

#[tokio::test(flavor = "current_thread")]
async fn root_files_and_subtrees_without_agents_emit_zero_ephemeral_blocks() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_tree(
        temp.path(),
        &[
            ("AGENTS.md", "Root rule.\n"),
            ("README.md", "hello\n"),
            ("plain/note.txt", "note\n"),
        ],
    );
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        read_turn("c1", "README.md"),
        read_turn("c2", "plain/note.txt"),
        done_turn("done"),
    ]));
    let coding =
        CodingRuntimeBuilder::new(coding_input("subtree-empty", temp.path(), provider.clone()))
            .build()
            .expect("builds");

    run_user(&coding, "Read root and plain file.").await;

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 3);
    for req in &reqs {
        assert!(!volatile_text(req).contains("merry_subtree_project_rules"));
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn symlinked_nested_agents_is_skipped_end_to_end() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let secret = temp.path().join("secret.txt");
    write_tree(&workspace, &[("web/app.ts", "export {};\n")]);
    std::fs::write(&secret, "TOP_SECRET_OUTSIDE_RULE\n").expect("secret");
    std::os::unix::fs::symlink(&secret, workspace.join("web/AGENTS.md")).expect("symlink");

    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        read_turn("c1", "web/app.ts"),
        done_turn("done"),
    ]));
    let coding = CodingRuntimeBuilder::new(coding_input(
        "subtree-symlink",
        &workspace,
        provider.clone(),
    ))
    .build()
    .expect("builds");

    run_user(&coding, "Read web/app.ts.").await;

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let tail = volatile_text(&reqs[1]);
    assert!(!tail.contains("merry_subtree_project_rules"));
    assert!(!tail.contains("TOP_SECRET_OUTSIDE_RULE"));
}

#[tokio::test(flavor = "current_thread")]
async fn read_only_workspace_skips_nested_subtree_agents() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_tree(
        temp.path(),
        &[
            ("AGENTS.md", "Untrusted root rule.\n"),
            ("web/AGENTS.md", "Untrusted subtree rule.\n"),
            ("web/src/app.ts", "export {};\n"),
        ],
    );
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        read_turn("c1", "web/src/app.ts"),
        done_turn("done"),
    ]));
    let coding = CodingRuntimeBuilder::new(
        coding_input("subtree-readonly", temp.path(), provider.clone()).read_only_workspace(),
    )
    .build()
    .expect("builds");

    run_user(&coding, "Inspect untrusted web.").await;

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert!(!volatile_text(&reqs[1]).contains("merry_subtree_project_rules"));
    assert!(!volatile_text(&reqs[1]).contains("Untrusted subtree rule."));
}

struct RecordingEphemeralHook {
    events: Arc<Mutex<Vec<&'static str>>>,
}

impl RuntimeHookHandler for RecordingEphemeralHook {
    fn subscriptions(&self) -> HookSubscriptions {
        HookSubscriptions::none()
            .with_before_model_step(true)
            .with_after_model_step(true)
            .with_before_tool_call(ToolHookFilter::All)
            .with_after_tool_call(ToolHookFilter::All)
    }

    fn before_model_step<'a>(
        &'a self,
        _ctx: BeforeModelStepContext,
        _tok: CancellationToken,
    ) -> HookFuture<'a, BeforeModelDecision> {
        self.events.lock().expect("lock").push("before_model_step");
        Box::pin(async {
            Ok(BeforeModelDecision::Continue {
                generation_override: None,
                dynamic_steering_note: None,
                force_compact: false,
                ephemeral_blocks: vec![
                    PromptBlock::new("custom_caller_block", "Caller injected context.")
                        .expect("valid block"),
                ],
                compaction_user_context: None,
            })
        })
    }

    fn after_model_step<'a>(
        &'a self,
        _ctx: AfterModelStepContext,
        _tok: CancellationToken,
    ) -> HookFuture<'a, AfterModelDecision> {
        self.events.lock().expect("lock").push("after_model_step");
        Box::pin(async { Ok(AfterModelDecision::accept()) })
    }

    fn before_tool_call<'a>(
        &'a self,
        _ctx: BeforeToolCallContext,
        _tok: CancellationToken,
    ) -> HookFuture<'a, BeforeToolDecision> {
        self.events.lock().expect("lock").push("before_tool_call");
        Box::pin(async { Ok(BeforeToolDecision::allow()) })
    }

    fn after_tool_call<'a>(
        &'a self,
        _ctx: AfterToolCallContext,
        _tok: CancellationToken,
    ) -> HookFuture<'a, AfterToolDecision> {
        self.events.lock().expect("lock").push("after_tool_call");
        Box::pin(async { Ok(AfterToolDecision::continue_normally()) })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn caller_native_hooks_still_run_and_merge_ephemeral_blocks() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_tree(
        temp.path(),
        &[
            ("web/AGENTS.md", "Web hook rule.\n"),
            ("web/app.ts", "export {};\n"),
        ],
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        read_turn("c1", "web/app.ts"),
        done_turn("done"),
    ]));
    let coding = CodingRuntimeBuilder::new(
        coding_input("subtree-caller-hook", temp.path(), provider.clone()).with_hooks(Arc::new(
            RecordingEphemeralHook {
                events: Arc::clone(&events),
            },
        )),
    )
    .build()
    .expect("builds");

    run_user(&coding, "Read web/app.ts.").await;

    let recorded = events.lock().expect("lock").clone();
    for point in [
        "before_model_step",
        "before_tool_call",
        "after_tool_call",
        "after_model_step",
    ] {
        assert!(
            recorded.contains(&point),
            "missing caller hook point {point}"
        );
    }
    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let tail = volatile_text(&reqs[1]);
    assert!(tail.contains("<custom_caller_block>"));
    assert!(tail.contains("Caller injected context."));
    assert!(tail.contains("<merry_subtree_project_rules>"));
    assert!(tail.contains("Web hook rule."));
}

#[tokio::test(flavor = "current_thread")]
async fn root_and_working_dir_child_sessions_track_subtrees_independently() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_tree(
        temp.path(),
        &[
            ("crates/foo/AGENTS.md", "Foo crate rule.\n"),
            ("crates/foo/lib.rs", "pub fn f() {}\n"),
            ("web/AGENTS.md", "Web subtree rule.\n"),
            ("web/src/app.ts", "export {};\n"),
        ],
    );
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        read_turn("r1", "crates/foo/lib.rs"),
        done_turn("root1 done"),
        read_turn("ch1", "src/app.ts"),
        done_turn("child done"),
        done_turn("root2 done"),
    ]));
    let coding = CodingRuntimeBuilder::new(
        coding_input("subtree-root-session", temp.path(), provider.clone()).with_subagents(
            CodingSubagentsConfig::enabled(SubagentConfig::new(2, 1).expect("subagent cfg")),
        ),
    )
    .build()
    .expect("builds");

    run_user(&coding, "Read crates/foo/lib.rs.").await;

    let manager = coding
        .runtime()
        .subagent_manager()
        .expect("subagent manager");
    let task = SubagentTaskSpec::new("Read src/app.ts in web.", Some(4))
        .expect("task")
        .with_working_dir(Some(PathBuf::from("web")))
        .expect("working dir");
    let spawned = manager
        .spawn(
            vec![task],
            None,
            StepContext::default().cancellation_token().clone(),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(spawned.spawned.len(), 1, "rejected={:?}", spawned.rejected);
    let child_id = spawned.spawned[0].agent_id.clone();
    let waited = manager
        .wait(
            std::slice::from_ref(&child_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait succeeds");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);

    run_user(&coding, "Wrap up.").await;

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 5);
    let root_step2 = volatile_text(&reqs[1]);
    assert!(root_step2.contains("Foo crate rule.") && !root_step2.contains("Web subtree rule."));
    let child_step1 = volatile_text(&reqs[2]);
    assert!(!child_step1.contains("Foo crate rule.") && !child_step1.contains("Web subtree rule."));
    let child_step2 = volatile_text(&reqs[3]);
    assert!(child_step2.contains("project-rules-source:web/AGENTS.md"));
    assert!(child_step2.contains("Web subtree rule.") && !child_step2.contains("Foo crate rule."));
    let root_turn2 = volatile_text(&reqs[4]);
    assert!(root_turn2.contains("Foo crate rule.") && !root_turn2.contains("Web subtree rule."));
}
