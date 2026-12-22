use crate::{
    ScriptedProvider, apply_patch_tool, next_event_timed, run_step_and_execute_pending, tool_call,
    wait_for_waiting,
};
use merry_core::{PlanDocumentStatus, RuntimeJournalPayload, SessionId, ToolCallResultStatus};
use merry_llm::{FinishReason, ModelName, ModelOutput, ModelResponse};
use merry_runtime::{
    Agent, AgentConfig, AgentLoopConfig, AgentSettingsUpdate, ChildAgentFactory, ChildAgentInput,
    FileSessionStore, LoadedSession, Runtime, StepContext, SubagentConfig, SubagentManager,
    subagent_registered_tools,
};
use serde_json::json;
use std::{
    fs,
    path::Path,
    sync::{Arc, atomic::AtomicUsize},
};
use tempfile::tempdir;

fn build_workspace_plan_runtime(
    session_name: &str,
    workspace_root: &Path,
    workspace_writable: bool,
    provider: Arc<ScriptedProvider>,
    store: Option<FileSessionStore>,
) -> Runtime {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut builder = Runtime::builder(SessionId::new(session_name).expect("valid session id"))
        .model_provider(provider, ModelName::new("test/model").expect("valid model"))
        .workspace_root(workspace_root)
        .workspace_writable(workspace_writable)
        .allow_low_risk_apply_patches()
        .coordinator_plan_tools()
        .register_tool(apply_patch_tool(workspace_root, calls));
    if let Some(store) = store {
        builder = builder.session_store(store);
    }
    builder.build().expect("runtime builds")
}

fn resolved_diagnostic_code(events: &[merry_core::RuntimeJournalEvent]) -> Option<String> {
    events.iter().find_map(|event| match &event.payload {
        RuntimeJournalPayload::ToolCallResolved { result, .. } => {
            result.diagnostic().map(|d| d.code().to_owned())
        }
        _ => None,
    })
}

#[tokio::test(flavor = "current_thread")]
async fn exit_plan_mode_rejects_invalid_disallowed_symlink_and_oversized_paths() {
    let workspace = tempdir().expect("workspace tempdir");

    // Seed workspace files and an oversized plan file (> 256 KiB).
    fs::write(workspace.path().join("AGENTS.md"), "# Rules\n").expect("AGENTS.md");
    fs::write(workspace.path().join(".env"), "SECRET=1\n").expect(".env");
    fs::create_dir_all(workspace.path().join("docs")).expect("docs");
    fs::write(workspace.path().join("docs/design.md"), "# Docs\n").expect("docs/design.md");
    fs::create_dir_all(workspace.path().join("local_docs")).expect("local_docs");
    fs::write(workspace.path().join("local_docs/note.md"), "# Note\n").expect("local_docs/note.md");
    fs::create_dir_all(workspace.path().join(".merry/plans")).expect(".merry/plans");
    fs::write(
        workspace.path().join(".merry/plans/huge.md"),
        "a".repeat(256 * 1024 + 64),
    )
    .expect("oversized plan");

    #[cfg(unix)]
    let _outside = {
        use std::os::unix::fs::symlink;
        let outside = tempdir().expect("outside tempdir");
        let outside_file = outside.path().join("outside-plan.md");
        fs::write(&outside_file, "# Outside Secret\n").expect("outside plan");
        symlink(
            &outside_file,
            workspace.path().join(".merry/plans/escape-outside.md"),
        )
        .expect("external symlink");
        symlink(
            workspace.path().join(".env"),
            workspace.path().join(".merry/plans/escape-env.md"),
        )
        .expect("in-workspace symlink to .env");
        outside
    };

    let cases: Vec<(&str, &str)> = vec![
        ("/tmp/outside.md", "plan_invalid_file_path"),
        (".merry/plans/../../src/lib.rs", "plan_invalid_file_path"),
        ("AGENTS.md", "plan_invalid_file_path"),
        ("docs/design.md", "plan_invalid_file_path"),
        ("local_docs/note.md", "plan_invalid_file_path"),
        (".env", "plan_invalid_file_path"),
        (".merry/roles/coder.toml", "plan_invalid_file_path"),
        (".merry/config.toml", "plan_invalid_file_path"),
        (".merry/plans/huge.md", "plan_content_too_large"),
        #[cfg(unix)]
        (".merry/plans/escape-outside.md", "plan_symlink_escape"),
        #[cfg(unix)]
        (".merry/plans/escape-env.md", "plan_symlink_escape"),
    ];

    let responses = cases
        .iter()
        .enumerate()
        .map(|(idx, (path, _))| {
            ModelResponse::new(
                vec![tool_call(
                    &format!("call-bad-{idx}"),
                    "exit_plan_mode",
                    json!({ "file_path": path }),
                )],
                FinishReason::ToolCalls,
                None,
            )
        })
        .collect();
    let provider = Arc::new(ScriptedProvider::new(responses));
    let runtime = build_workspace_plan_runtime(
        "exit-plan-security-boundaries",
        workspace.path(),
        true,
        provider,
        None,
    );
    runtime
        .set_plan_mode(true, true)
        .await
        .expect("plan mode enables");

    for (path, expected_code) in cases {
        let events = run_step_and_execute_pending(&runtime, &format!("try {path}")).await;
        assert_eq!(
            resolved_diagnostic_code(&events).as_deref(),
            Some(expected_code),
            "expected {path} to fail with {expected_code}"
        );
        assert!(
            !runtime.awaiting_plan_approval().await,
            "rejected exit_plan_mode for {path} must not park awaiting approval"
        );
    }
    assert!(runtime.plan_documents().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn exit_plan_mode_without_file_path_uses_only_session_written_plan_and_updates_git_exclude() {
    let workspace = tempdir().expect("workspace tempdir");
    // Initialize a real git dir structure so we also prove `.git/info/exclude` is maintained.
    let git_dir = workspace.path().join(".git");
    fs::create_dir_all(git_dir.join("objects")).expect("objects");
    fs::create_dir_all(git_dir.join("info")).expect("info");
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");

    // Pre-existing unrelated plan from an earlier session on disk.
    let old_plan = ".merry/plans/20261216-090000-old-session.md";
    fs::create_dir_all(workspace.path().join(".merry/plans")).expect(".merry/plans");
    fs::write(
        workspace.path().join(old_plan),
        "# Old Unrelated Plan\n\nDo not grab me.\n",
    )
    .expect("old plan");

    let current_plan = ".merry/plans/20261217-120000-current.md";
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: exit_plan_mode({}) with NO plan written in this session -> must fail!
        ModelResponse::new(
            vec![tool_call("c-missing", "exit_plan_mode", json!({}))],
            FinishReason::ToolCalls,
            None,
        ),
        // Turn 2: write current plan via apply_patch, then call exit_plan_mode({})
        ModelResponse::new(
            vec![
                tool_call(
                    "c-patch",
                    "apply_patch",
                    json!({
                        "path": current_plan,
                        "content": "# Current Session Plan\n\n- Fresh work\n"
                    }),
                ),
                tool_call("c-exit", "exit_plan_mode", json!({})),
            ],
            FinishReason::ToolCalls,
            None,
        ),
    ]));

    let runtime = build_workspace_plan_runtime(
        "exit-plan-session-scoped-fallback",
        workspace.path(),
        true,
        provider,
        None,
    );
    runtime
        .set_plan_mode(true, true)
        .await
        .expect("plan mode enables");

    // Entering Plan Mode on a writable git workspace ensures `.git/info/exclude`.
    let exclude = fs::read_to_string(git_dir.join("info/exclude")).expect("git exclude written");
    assert!(exclude.lines().any(|line| line.trim() == ".merry/plans/"));
    assert!(
        exclude
            .lines()
            .any(|line| line.trim() == ".merry/handoffs/")
    );
    assert!(
        exclude
            .lines()
            .any(|line| line.trim() == ".merry/worktrees/")
    );

    // Turn 1: must NOT scan global `.merry/plans/` and grab `old-session.md`!
    let events = run_step_and_execute_pending(&runtime, "try exit without writing").await;
    assert_eq!(
        resolved_diagnostic_code(&events).as_deref(),
        Some("plan_missing_file")
    );
    assert!(runtime.plan_documents().await.is_empty());

    // Delete info/exclude to independently prove apply_patch targeting `.merry/plans/**`
    // also triggers `.git/info/exclude` creation before writing the plan file.
    fs::remove_file(git_dir.join("info/exclude")).expect("remove exclude before patch");
    assert!(!git_dir.join("info/exclude").exists());

    // Turn 2: writing via apply_patch records session path so omitted file_path succeeds.
    let _ = run_step_and_execute_pending(&runtime, "write and submit").await;
    let patch_exclude =
        fs::read_to_string(git_dir.join("info/exclude")).expect("apply_patch recreated exclude");
    assert!(
        patch_exclude
            .lines()
            .any(|line| line.trim() == ".merry/plans/")
    );
    let docs = runtime.plan_documents().await;
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].summary.title, "Current Session Plan");
    assert_eq!(docs[0].summary.file_name, "20261217-120000-current.md");
    assert_eq!(
        docs[0].summary.workspace_path.as_deref(),
        Some(current_plan)
    );
    assert_eq!(docs[0].summary.status, PlanDocumentStatus::AwaitingApproval);
}

#[tokio::test(flavor = "current_thread")]
async fn plan_documents_and_approve_plan_reread_external_disk_edits_without_overwriting_disk() {
    let store_dir = tempdir().expect("store tempdir");
    let workspace = tempdir().expect("workspace tempdir");
    let store = FileSessionStore::new(store_dir.path());
    let session_id = SessionId::new("plan-disk-single-source-of-truth").expect("valid id");
    let plan_path = ".merry/plans/20261217-140000-live-edit.md";

    let provider = Arc::new(ScriptedProvider::new(vec![ModelResponse::new(
        vec![
            tool_call(
                "c1",
                "apply_patch",
                json!({ "path": plan_path, "content": "# Live Edit\n\nInitial version.\n" }),
            ),
            tool_call("c2", "exit_plan_mode", json!({})),
        ],
        FinishReason::ToolCalls,
        None,
    )]));

    let runtime = build_workspace_plan_runtime(
        session_id.as_str(),
        workspace.path(),
        true,
        provider,
        Some(store.clone()),
    );
    runtime
        .set_plan_mode(true, true)
        .await
        .expect("plan mode enables");
    let _ = run_step_and_execute_pending(&runtime, "draft live plan").await;

    let initial_docs = runtime.plan_documents().await;
    assert_eq!(initial_docs.len(), 1);
    assert_eq!(initial_docs[0].content, "# Live Edit\n\nInitial version.\n");
    let plan_id = initial_docs[0].summary.id.clone();

    // User externally edits the plan file on disk -> plan_documents() re-reads disk truth.
    let edited_v1 = "# Live Edit\n\nUser edited in external editor.\n";
    let disk_file = workspace.path().join(plan_path);
    fs::write(&disk_file, edited_v1).expect("external edit 1");
    let refreshed_docs = runtime.plan_documents().await;
    assert_eq!(refreshed_docs[0].content, edited_v1);

    // User edits again before clicking Approve -> approve_plan() re-reads latest disk truth,
    // updates the in-session cache, and never creates `<session_dir>/plans/` or overwrites the workspace file.
    let edited_v2 = "# Live Edit\n\nFinal external edit before approval.\n";
    fs::write(&disk_file, edited_v2).expect("external edit 2");
    let (approved_doc, _events) = runtime
        .approve_plan(plan_id, None, false)
        .await
        .expect("approve succeeds");
    assert_eq!(approved_doc.content, edited_v2);
    assert_eq!(
        fs::read_to_string(&disk_file).expect("disk file intact"),
        edited_v2
    );
    assert!(
        !store_dir
            .path()
            .join(session_id.as_str())
            .join("plans")
            .exists(),
        "session store must not create legacy plans/ backup directory"
    );

    // If workspace file is later deleted, plan_documents() falls back gracefully to in-session cache.
    fs::remove_file(&disk_file).expect("delete workspace plan");
    let fallback_docs = runtime.plan_documents().await;
    assert_eq!(fallback_docs.len(), 1);
    assert_eq!(fallback_docs[0].content, edited_v2);
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_journal_without_workspace_path_replays_cleanly_with_empty_content() {
    let store_dir = tempdir().expect("store tempdir");
    let store = FileSessionStore::new(store_dir.path());
    let session_id = SessionId::new("legacy-plan-replay").expect("valid session id");
    let session_dir = store_dir.path().join(session_id.as_str());
    fs::create_dir_all(session_dir.join("plans")).expect("legacy plans dir");
    fs::write(
        session_dir.join("plans/001-legacy-plan.md"),
        "# Stray Legacy Plan\n\nMust be ignored on reload.\n",
    )
    .expect("stray legacy md");

    let header = json!({
        "type": "header",
        "format_version": 1,
        "session_id": session_id.as_str(),
    });
    let commit = json!({
        "type": "commit",
        "state": {
            "next_sequence": 3,
            "plan_mode": {
                "op": "set",
                "value": {
                    "mode": "inactive",
                    "was_previously_active": true,
                    "reminder_count": 0,
                    "pending_exit_reminder": false,
                    "next_plan_sequence": 2,
                    "plans": [{
                        "id": "plan-1",
                        "title": "Legacy Plan",
                        "file_name": "001-legacy-plan.md",
                        "status": "approved",
                        "revision": 1,
                        "created_at_ms": 1000,
                        "updated_at_ms": 2000
                    }]
                }
            }
        }
    });
    fs::write(
        session_dir.join("journal.jsonl"),
        format!("{header}\n{commit}\n"),
    )
    .expect("legacy journal");

    let loaded = LoadedSession::load(&store, &session_id)
        .await
        .expect("legacy journal loads cleanly");
    let runtime = Runtime::builder(session_id)
        .session_store(store)
        .with_loaded_session(loaded)
        .coordinator_plan_tools()
        .build()
        .expect("runtime builds");

    let docs = runtime.plan_documents().await;
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].summary.title, "Legacy Plan");
    assert_eq!(docs[0].summary.file_name, "001-legacy-plan.md");
    assert_eq!(docs[0].summary.workspace_path, None);
    assert_eq!(docs[0].summary.status, PlanDocumentStatus::Approved);
    assert!(docs[0].content.is_empty());
}

struct UnusedChildFactory;

impl ChildAgentFactory for UnusedChildFactory {
    fn build_child(&self, _input: ChildAgentInput) -> Result<Agent, merry_runtime::RuntimeError> {
        unreachable!("write-capable subagent must be blocked in Plan Mode before build_child")
    }
}

#[tokio::test(flavor = "current_thread")]
async fn plan_mode_still_blocks_write_capable_subagents_through_runtime_dispatch() {
    let session_id = SessionId::new("plan-subagent-write-gate").expect("valid id");
    let manager = SubagentManager::new(
        session_id.clone(),
        SubagentConfig::default(),
        Arc::new(UnusedChildFactory),
    );
    let subagent_tools = subagent_registered_tools(manager.clone()).expect("subagent tools");
    let provider = Arc::new(ScriptedProvider::new(vec![ModelResponse::new(
        vec![tool_call(
            "call-spawn-coder",
            "spawn_subagents",
            json!({
                "tasks": [{
                    "role": "coder",
                    "task": "Edit src/lib.rs"
                }]
            }),
        )],
        FinishReason::ToolCalls,
        None,
    )]));

    let mut builder = Runtime::builder(session_id)
        .model_provider(provider, ModelName::new("test/model").expect("valid model"))
        .coordinator_plan_tools()
        .subagent_manager(manager);
    for tool in subagent_tools {
        builder = builder.register_tool(tool);
    }
    let runtime = builder.build().expect("runtime builds");
    runtime
        .set_plan_mode(true, true)
        .await
        .expect("plan mode enables");

    let events = run_step_and_execute_pending(&runtime, "spawn coder").await;
    assert!(events.iter().any(|event| matches!(
        &event.payload,
        RuntimeJournalPayload::ToolCallResolved { result, .. }
            if result.status() == ToolCallResultStatus::Failed
                && result.diagnostic().map(|d| d.code()) == Some("plan_mode_read_only")
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn live_workspace_writable_settings_update_toggles_readonly_hint_and_git_exclude() {
    let workspace = tempdir().expect("workspace tempdir");
    let git_dir = workspace.path().join(".git");
    fs::create_dir_all(git_dir.join("objects")).expect("objects");
    fs::create_dir_all(git_dir.join("info")).expect("info");
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");

    let provider = Arc::new(ScriptedProvider::new(vec![
        ModelResponse::new(
            vec![ModelOutput::text("Untrusted planning turn.")],
            FinishReason::Stop,
            None,
        ),
        ModelResponse::new(
            vec![ModelOutput::text("Trusted planning turn.")],
            FinishReason::Stop,
            None,
        ),
    ]));

    let runtime = build_workspace_plan_runtime(
        "live-workspace-writable-toggle",
        workspace.path(),
        false,
        provider.clone(),
        None,
    );
    let agent = Agent::new(
        runtime.clone(),
        AgentConfig::from_loop_config(AgentLoopConfig::new(8).expect("valid config")),
    );
    let (mut stream, input, control) = agent
        .start_session(StepContext::default())
        .expect("agent starts")
        .split();
    let _ = next_event_timed(&mut stream)
        .await
        .expect("initial waiting");

    // 1. Untrusted workspace: Plan Mode must NOT touch `.git/info/exclude` and MUST show read-only hint.
    control.set_plan_mode(true).await.expect("enable plan mode");
    input
        .submit("Explore while untrusted")
        .await
        .expect("submit turn 1");
    wait_for_waiting(&mut stream).await;
    assert!(
        !git_dir.join("info/exclude").exists(),
        "untrusted workspace must not write .git/info/exclude"
    );

    // 2. Promote workspace to writable live via AgentSettingsUpdate.
    control
        .update_settings(AgentSettingsUpdate::default().with_workspace_writable(true))
        .await
        .expect("live settings update");
    control.set_plan_mode(false).await.expect("toggle off");
    control
        .set_plan_mode(true)
        .await
        .expect("toggle back on while writable");
    input
        .submit("Now plan while trusted")
        .await
        .expect("submit turn 2");
    wait_for_waiting(&mut stream).await;
    assert!(
        git_dir.join("info/exclude").exists(),
        "writable workspace must update .git/info/exclude upon entering Plan Mode"
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let req0_text = requests[0]
        .messages()
        .iter()
        .map(|m| m.content().as_text())
        .collect::<Vec<_>>()
        .join("\n");
    let req1_text = requests[1]
        .messages()
        .iter()
        .map(|m| m.content().as_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(req0_text.contains("currently read-only"));
    assert!(!req1_text.contains("currently read-only"));

    control.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn apply_patch_emptying_plan_clears_matching_last_written_path_only() {
    let workspace = tempdir().expect("workspace tempdir");
    let main_plan = ".merry/plans/20261217-150000-main.md";
    let other_plan = ".merry/plans/20261217-150000-other.md";
    let second_plan = ".merry/plans/20261217-150500-second.md";

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: write main_plan, then empty unrelated other_plan -> exit_plan_mode({}) still finds main_plan.
        ModelResponse::new(
            vec![
                tool_call(
                    "c1",
                    "apply_patch",
                    json!({ "path": main_plan, "content": "# Main Plan\n\nBody.\n" }),
                ),
                tool_call(
                    "c2",
                    "apply_patch",
                    json!({ "path": other_plan, "content": "" }),
                ),
                tool_call("c3", "exit_plan_mode", json!({})),
            ],
            FinishReason::ToolCalls,
            None,
        ),
        // Turn 2: write second_plan then empty second_plan itself -> last_written_plan_path cleared.
        ModelResponse::new(
            vec![
                tool_call(
                    "c4",
                    "apply_patch",
                    json!({ "path": second_plan, "content": "# Second\n\nDraft.\n" }),
                ),
                tool_call(
                    "c5",
                    "apply_patch",
                    json!({ "path": second_plan, "content": "" }),
                ),
                tool_call("c6", "exit_plan_mode", json!({})),
            ],
            FinishReason::ToolCalls,
            None,
        ),
    ]));

    let runtime = build_workspace_plan_runtime(
        "empty-plan-clears-last-written",
        workspace.path(),
        true,
        provider,
        None,
    );
    runtime
        .set_plan_mode(true, true)
        .await
        .expect("plan mode enables");

    let _ = run_step_and_execute_pending(&runtime, "write main and clear other").await;
    let docs = runtime.plan_documents().await;
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].summary.workspace_path.as_deref(), Some(main_plan));

    // Approve plan 1 and re-enter Plan Mode so active_plan_id is cleared before testing Turn 2.
    runtime
        .approve_plan(docs[0].summary.id.clone(), None, false)
        .await
        .expect("approve plan 1");
    runtime
        .set_plan_mode(true, true)
        .await
        .expect("re-enter plan mode");

    let events = run_step_and_execute_pending(&runtime, "write then clear second plan").await;
    assert_eq!(
        resolved_diagnostic_code(&events).as_deref(),
        Some("plan_missing_file")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn distinct_workspace_plans_with_same_basename_disambiguate_file_names_and_reload_cleanly() {
    let store_dir = tempdir().expect("store tempdir");
    let workspace = tempdir().expect("workspace tempdir");
    let store = FileSessionStore::new(store_dir.path());
    let session_id = SessionId::new("plan-basename-disambiguation").expect("valid session id");

    let alpha_plan = ".merry/plans/alpha/plan.md";
    let beta_plan = ".merry/plans/beta/plan.md";
    let provider = Arc::new(ScriptedProvider::new(vec![
        ModelResponse::new(
            vec![
                tool_call(
                    "c1",
                    "apply_patch",
                    json!({ "path": alpha_plan, "content": "# Alpha Plan\n\nAlpha.\n" }),
                ),
                tool_call("c2", "exit_plan_mode", json!({ "file_path": alpha_plan })),
            ],
            FinishReason::ToolCalls,
            None,
        ),
        ModelResponse::new(
            vec![
                tool_call(
                    "c3",
                    "apply_patch",
                    json!({ "path": beta_plan, "content": "# Beta Plan\n\nBeta v1.\n" }),
                ),
                tool_call("c4", "exit_plan_mode", json!({ "file_path": beta_plan })),
            ],
            FinishReason::ToolCalls,
            None,
        ),
        // Revising .merry/plans/beta/plan.md must keep its disambiguated file_name.
        ModelResponse::new(
            vec![
                tool_call(
                    "c5",
                    "apply_patch",
                    json!({ "path": beta_plan, "content": "# Beta Plan\n\nBeta v2.\n" }),
                ),
                tool_call("c6", "exit_plan_mode", json!({ "file_path": beta_plan })),
            ],
            FinishReason::ToolCalls,
            None,
        ),
    ]));

    let runtime = build_workspace_plan_runtime(
        session_id.as_str(),
        workspace.path(),
        true,
        provider,
        Some(store.clone()),
    );
    runtime
        .set_plan_mode(true, true)
        .await
        .expect("plan mode enables");

    let _ = run_step_and_execute_pending(&runtime, "submit .merry/plans/alpha/plan.md").await;
    let _ = run_step_and_execute_pending(&runtime, "submit .merry/plans/beta/plan.md v1").await;
    let _ = run_step_and_execute_pending(&runtime, "revise .merry/plans/beta/plan.md v2").await;

    let docs = runtime.plan_documents().await;
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0].summary.file_name, "plan.md");
    assert_eq!(docs[0].summary.workspace_path.as_deref(), Some(alpha_plan));
    assert_eq!(docs[1].summary.file_name, "002-plan.md");
    assert_eq!(docs[1].summary.workspace_path.as_deref(), Some(beta_plan));
    assert_eq!(docs[1].summary.revision, 2);

    assert!(
        !store_dir
            .path()
            .join(session_id.as_str())
            .join("plans")
            .exists(),
        "session store must not create legacy plans/ backup directory"
    );

    // Delete both workspace files and cold-reload: metadata is preserved and missing disk bodies yield empty content.
    fs::remove_file(workspace.path().join(alpha_plan)).expect("remove alpha plan");
    fs::remove_file(workspace.path().join(beta_plan)).expect("remove beta plan");

    let loaded = LoadedSession::load(&store, &session_id)
        .await
        .expect("session reloads");
    let resumed = Runtime::builder(session_id)
        .session_store(store)
        .workspace_root(workspace.path())
        .workspace_writable(true)
        .with_loaded_session(loaded)
        .coordinator_plan_tools()
        .build()
        .expect("resumed runtime builds");
    let resumed_docs = resumed.plan_documents().await;
    assert_eq!(resumed_docs.len(), 2);
    assert_eq!(resumed_docs[0].summary.file_name, "plan.md");
    assert_eq!(
        resumed_docs[0].summary.workspace_path.as_deref(),
        Some(alpha_plan)
    );
    assert!(resumed_docs[0].content.is_empty());
    assert_eq!(resumed_docs[1].summary.file_name, "002-plan.md");
    assert_eq!(
        resumed_docs[1].summary.workspace_path.as_deref(),
        Some(beta_plan)
    );
    assert_eq!(resumed_docs[1].summary.revision, 2);
    assert!(resumed_docs[1].content.is_empty());
}
