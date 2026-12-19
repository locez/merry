mod fractal_and_persistence;
mod governance_and_tools;
mod roles;
mod support;
mod wake_and_turn_caps;

use support::*;
pub(crate) use support::{default_governance, live_env_for};

#[test]
fn explicit_empty_write_scope_requests_read_only_child_workspace() {
    let temp = tempfile::tempdir().expect("tempdir");
    let catalog = SubagentRoleCatalog::builtin();
    let env = live_env_for(
        temp.path(),
        Arc::new(FakeModelProvider::new(Vec::new())),
        "fallback",
        Vec::new(),
        default_governance(),
    );

    let ro_task = SubagentTaskSpec::new("Read assigned files.", Some(1))
        .expect("task")
        .with_write_scope(Vec::<&str>::new())
        .expect("ro");
    let ro = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &env,
            task: &ro_task,
            workspace_scope: &ChildWorkspaceScope::from_task(&ro_task),
            max_depth: 1,
            max_model_turns_cap: Some(80),
        },
    )
    .expect("ro resolves");
    assert!(!ro.workspace_writable);

    let rw_task = SubagentTaskSpec::new("Edit assigned files.", Some(1))
        .expect("task")
        .with_write_scope(["src"])
        .expect("rw");
    let rw = resolve_subagent_runtime(
        &catalog,
        &SubagentResolutionInput {
            parent_env: &env,
            task: &rw_task,
            workspace_scope: &ChildWorkspaceScope::from_task(&rw_task),
            max_depth: 1,
            max_model_turns_cap: Some(80),
        },
    )
    .expect("rw resolves");
    assert!(rw.workspace_writable);
}

#[tokio::test(flavor = "current_thread")]
async fn child_runtime_uses_inherited_compaction_and_approval_providers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let primary = Arc::new(FakeModelProvider::new(vec![
        Ok(completed_text("first child turn")),
        Ok(completed_text("second child turn")),
    ]));
    let compactor = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        r#"{"confirmed_decisions":[],"rejected_approaches":[],"constraints_preferences_boundaries":[],"corrected_misunderstandings":[],"durable_conclusions":[{"id":"c1","text":"compacted","refs":["h0"]}],"open_questions":[],"current_progress_and_next_steps":[],"exact_details":[],"handoffs":[]}"#,
    ))]));
    let approval = Arc::new(FakeModelProvider::new(vec![Ok(completed_text(
        r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"low","user_authorization":"high","rationale":"approved"}"#,
    ))]));

    let mut env = live_env_for(
        temp.path(),
        primary,
        "child-primary",
        vec![ToolName::new("request_permissions").expect("tool")],
        default_governance(),
    );
    env.compaction_role = Some(RoleProviderSnapshot {
        provider: compactor.clone(),
        model: ModelName::new("child-compactor").expect("model"),
        retry_policy: ModelRetryPolicy::disabled(),
        reasoning_effort: None,
    });
    env.approval_review_role = Some(RoleProviderSnapshot {
        provider: approval.clone(),
        model: ModelName::new("child-approval").expect("model"),
        retry_policy: ModelRetryPolicy::disabled(),
        reasoning_effort: None,
    });

    let factory = CodingChildAgentFactory {
        host: host_for_test(temp.path(), SubagentRoleCatalog::builtin(), 1),
    };
    let task = SubagentTaskSpec::new("Exercise roles.", Some(4)).expect("task");
    let runtime = factory
        .build_child(child_input_with_env(
            "child-compaction",
            task.clone(),
            Vec::new(),
            env.clone(),
        ))
        .expect("child builds")
        .runtime()
        .clone();
    run_text_step(&runtime, "old history").await;
    run_text_step(&runtime, "retained history").await;
    let outcome = runtime
        .compact_context_once(
            CitationCompactionPolicy::new(None, None, 1).expect("policy"),
            StepContext::default(),
        )
        .await
        .expect("compaction succeeds")
        .expect("history compactable");
    assert!(outcome.covered_history_item_count() > 0);
    assert_eq!(
        compactor.recorded_requests()[0].model().as_str(),
        "child-compactor"
    );

    env.primary_provider = Arc::new(FakeModelProvider::new(vec![Ok(permission_call_event(
        "child-permission-call",
        "printf child-permission",
    ))]));
    let approval_child = factory
        .build_child(child_input_with_env(
            "child-approval",
            task,
            vec![ToolName::new("request_permissions").expect("tool")],
            env,
        ))
        .expect("approval child builds")
        .runtime()
        .clone();
    run_text_step(&approval_child, "Run permissioned command.").await;
    let pending = approval_child.pending_tool_calls().await;
    let resolved = approval_child
        .execute_tool_call(pending[0].id(), ToolExecutionContext::default())
        .await
        .expect("permission resolves");
    assert!(resolved_success(&resolved));
    assert_eq!(
        approval.recorded_requests()[0].model().as_str(),
        "child-approval"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn writable_child_keeps_accepted_process_session_and_working_dir_anchoring() {
    let temp = tempfile::tempdir().expect("tempdir");
    let sub = temp.path().join("crates/foo");
    std::fs::create_dir_all(sub.join("src")).expect("subdir");
    std::fs::write(temp.path().join("root.txt"), "root-ok\n").expect("root");
    std::fs::write(sub.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("lib");

    let provider = Arc::new(FakeModelProvider::new(vec![Ok(tool_calls_turn(&[
        ("call-read", "read_file", json!({ "path": "src/lib.rs" })),
        (
            "call-patch",
            "apply_patch",
            json!({
                "patch": "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-pub fn v() -> u32 { 1 }\n+pub fn v() -> u32 { 2 }\n*** End Patch\n"
            }),
        ),
        (
            "call-proc",
            "run_process",
            json!({ "command": "printf child-write > written.txt && pwd && cat ../../root.txt" }),
        ),
    ]))]));

    let host_backend: Arc<dyn ProcessBackend> = Arc::new(
        LocalProcessBackend::new(
            temp.path(),
            merry_process::ProcessBackendMode::Host,
            merry_process::ProcessBackendOptions::new(),
        )
        .expect("host backend"),
    );
    let mut host = (*host_for_test(temp.path(), SubagentRoleCatalog::builtin(), 1)).clone();
    host.process_backend = Some(host_backend);
    let factory = CodingChildAgentFactory {
        host: Arc::new(host),
    };

    let tools = vec![
        ToolName::new("read_file").expect("tool"),
        ToolName::new("apply_patch").expect("tool"),
        ToolName::new("run_process").expect("tool"),
    ];
    let env = live_env_for(
        temp.path(),
        provider,
        "child-primary",
        tools.clone(),
        default_governance(),
    );
    let task = SubagentTaskSpec::new("Edit and verify crate foo.", Some(4))
        .expect("task")
        .with_working_dir(Some(PathBuf::from("crates/foo")))
        .expect("wd")
        .with_read_scope(["."])
        .expect("read_scope")
        .with_write_scope(["crates/foo"])
        .expect("write_scope");
    let runtime = factory
        .build_child(child_input_with_env("child-wd", task, tools, env))
        .expect("child builds")
        .runtime()
        .clone();

    run_text_step(&runtime, "Run all three tools.").await;
    for call_id in ["call-read", "call-patch", "call-proc"] {
        let events = runtime
            .execute_tool_call(
                &ToolCallId::new(call_id).expect("id"),
                ToolExecutionContext::default(),
            )
            .await
            .expect("tool executes");
        assert!(
            resolved_success(&events),
            "tool {call_id} failed: {events:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(sub.join("src/lib.rs")).expect("p"),
        "pub fn v() -> u32 { 2 }\n"
    );
    assert_eq!(
        std::fs::read_to_string(sub.join("written.txt")).expect("w"),
        "child-write"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn child_uses_dedicated_subagent_prompt_handoff_and_shared_role_cache_key() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("src")).expect("src dir");
    std::fs::write(
        temp.path().join("src/lib.rs"),
        "pub fn alpha() {}\npub fn beta() {}\npub fn gamma() {}\n",
    )
    .expect("seed file");

    let provider = Arc::new(FakeModelProvider::new(vec![
        Ok(completed_text("done 1")),
        Ok(completed_text("done 2")),
    ]));
    let mut host = (*host_for_test(temp.path(), SubagentRoleCatalog::builtin(), 1)).clone();
    host.global_instructions = Some(
        merry_runtime::GlobalInstructions::single(
            "AGENTS.md",
            "Inherited subagent global sentinel.",
        )
        .expect("valid global instructions"),
    );
    let factory = CodingChildAgentFactory {
        host: Arc::new(host),
    };
    let env = live_env_for(
        temp.path(),
        provider.clone(),
        "child-primary",
        vec![ToolName::new("read_file").expect("tool")],
        default_governance(),
    );

    let build_explore = |session: &str| {
        let task = SubagentTaskSpec::new("Find beta definition.", Some(8))
            .expect("task")
            .with_role(Some("explore".to_owned()))
            .expect("role")
            .with_read_scope(["."])
            .expect("rs")
            .with_write_scope(Vec::<&str>::new())
            .expect("ro")
            .with_context_files(["src/lib.rs:2-3"])
            .expect("ctx")
            .with_expected_output(Some("Return path:line only.".to_owned()));
        factory
            .build_child(child_input_with_env(
                session,
                task,
                vec![ToolName::new("read_file").expect("tool")],
                env.clone(),
            ))
            .expect("explore builds")
            .runtime()
            .clone()
    };

    run_text_step(&build_explore("child-explore-1"), "Find beta.").await;
    run_text_step(&build_explore("child-explore-2"), "Find beta.").await;

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    let system_text = requests[0]
        .input()
        .iter()
        .filter_map(|item| match item {
            merry_llm::ModelInputItem::Message(m)
                if m.role() == merry_llm::ModelMessageRole::System =>
            {
                Some(m.content().as_text())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(system_text.contains("<merry_subagent_instructions>"));
    assert!(!system_text.contains("<merry_runtime_instructions>"));
    assert!(!system_text.contains("<merry_task_anchor>"));
    assert!(system_text.contains("<merry_subagent_role>"));
    assert!(system_text.contains("<merry_global_instructions>"));
    assert!(system_text.contains("Inherited subagent global sentinel."));

    let full_input = requests[0]
        .input()
        .iter()
        .filter_map(|item| match item {
            merry_llm::ModelInputItem::Message(m) => Some(m.content().as_text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(full_input.contains("<merry_subagent_handoff>"));
    assert!(full_input.contains("<expected_output>"));
    assert!(full_input.contains("<context_file path=\"src/lib.rs:2-3\">"));
    assert!(full_input.contains("2: pub fn beta() {}"));

    let prefix_len = requests[0].stable_prefix_item_count();
    assert_eq!(prefix_len, requests[1].stable_prefix_item_count());
    assert_eq!(
        requests[0].stable_prefix_hash(),
        requests[1].stable_prefix_hash()
    );
    assert_eq!(
        &requests[0].input()[..prefix_len],
        &requests[1].input()[..prefix_len]
    );
}
