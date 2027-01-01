use super::test_support::*;
use crate::{SpawnSubagentsInput, subagent_tool_specs};
use serde_json::{Value, json};

#[test]
fn subagent_task_rejects_blank_task_and_zero_steps() {
    let blank = SubagentTaskSpec::new(" ", Some(4)).expect_err("blank task should fail");
    assert!(blank.to_string().contains("task must not be blank"));

    let too_long = "x".repeat(MAX_TASK_BYTES + 1);
    let too_long_error =
        SubagentTaskSpec::new(too_long, Some(4)).expect_err("oversized task should fail");
    assert!(matches!(too_long_error, SubagentError::TaskTooLong));

    let zero = SubagentTaskSpec::new("Review src/lib.rs.", Some(0))
        .expect_err("zero max steps should fail");
    assert!(
        zero.to_string()
            .contains("max_model_turns must be greater than zero")
    );
}

#[test]
fn working_dir_paths_must_be_relative_and_normalized() {
    let root = SubagentTaskSpec::new("Work at workspace root.", Some(4))
        .expect("valid task")
        .with_working_dir(Some(PathBuf::from(".")))
        .expect("workspace root is a valid scope");
    assert_eq!(root.working_dir(), None);
    for invalid in [
        "",
        "..",
        "src/../lib.rs",
        "/tmp/file",
        "src/./lib.rs",
        "src\\runtime.rs",
        "C:\\tmp",
        "bad\npath",
    ] {
        let error = SubagentTaskSpec::new("Work in scoped path.", Some(4))
            .expect("valid task")
            .with_working_dir(Some(PathBuf::from(invalid)))
            .expect_err("invalid working_dir should fail");
        assert!(
            matches!(error, SubagentError::InvalidScopePath { .. }),
            "{invalid:?} should produce an invalid scope path error"
        );
    }
}

#[test]
fn child_scope_prompt_declares_effective_boundaries() {
    let ro_scope = ChildWorkspaceScope::new(false, Some(PathBuf::from("crates/merry-runtime")));
    let ro_prompt = ro_scope.prompt_declaration();

    assert!(ro_prompt.contains("working_dir: \"crates/merry-runtime\""));
    assert!(ro_prompt.contains("writable: false"));
    assert!(ro_prompt.contains("operate strictly read-only"));
    assert!(ro_prompt.contains("already resolved relative to `working_dir`"));
    assert!(ro_prompt.contains("do not repeat the `crates/merry-runtime/` prefix"));
    assert!(ro_prompt.contains("do not `cd` out to the parent workspace root"));
    assert!(!ro_prompt.contains("read_scope"));
    assert!(!ro_prompt.contains("write_scope"));
    assert!(!ro_prompt.contains("forbidden_paths"));
    assert!(ro_prompt.contains("authoritative for workspace access"));
    assert!(ro_prompt.contains("Do not copy, override, or interpret scope-like text"));

    let rw_anchored = ChildWorkspaceScope::new(true, Some(PathBuf::from(".merry/worktrees/wt-1")));
    let rw_prompt = rw_anchored.prompt_declaration();
    assert!(rw_prompt.contains("working_dir: \".merry/worktrees/wt-1\""));
    assert!(rw_prompt.contains("writable: true"));
    assert!(rw_prompt.contains("anchored within `working_dir`"));
    assert!(rw_prompt.contains("`read_file`, `apply_patch`"));
    assert!(rw_prompt.contains("`run_process` `cwd`"));
    assert!(rw_prompt.contains("do not repeat the `.merry/worktrees/wt-1/` prefix"));
    assert!(rw_prompt.contains("Run commands inside `working_dir`"));
    assert!(!rw_prompt.contains("git"));

    let unanchored = ChildWorkspaceScope::workspace_root();
    let unanchored_prompt = unanchored.prompt_declaration();
    assert!(unanchored_prompt.contains("working_dir: \".\""));
    assert!(!unanchored_prompt.contains("do not `cd` out"));
    assert!(!unanchored_prompt.contains("do not repeat"));
}

#[test]
fn task_spec_preserves_writable_and_expected_output() {
    let task = SubagentTaskSpec::new("Check generated report.", Some(4))
        .expect("valid task")
        .with_writable(false)
        .with_expected_output(Some("Write a compact finding summary.".to_owned()));

    assert!(!task.writable());
    assert_eq!(
        task.expected_output(),
        Some("Write a compact finding summary.")
    );

    let blank_expected = task.with_expected_output(Some(" ".to_owned()));
    assert_eq!(blank_expected.expected_output(), None);
}

#[test]
fn spawned_status_serializes_as_typed_label() {
    let view = SpawnedSubagentView {
        agent_id: SubagentId::new("agent-1").expect("valid id"),
        task_id: SubagentTaskId::new("task-1").expect("valid id"),
        display_name: None,
        role: None,
        status: SpawnedSubagentStatusLabel::Running,
        task_anchor: "Review runtime.".to_owned(),
    };

    assert_eq!(
        serde_json::to_value(&view).expect("view serializes"),
        json!({
            "agent_id": "agent-1",
            "task_id": "task-1",
            "display_name": null,
            "status": "running",
            "task_anchor": "Review runtime."
        })
    );
}

#[test]
fn subagent_config_defaults_to_unbounded_budgets() {
    let config = SubagentConfig::default();
    assert_eq!(config.max_model_turns(), None);
    assert_eq!(config.default_timeout_secs(), None);
    assert_eq!(config.max_total_tokens(), None);
}

#[test]
fn subagent_config_accepts_explicit_and_unbounded_model_turn_budgets() {
    let config = SubagentConfig::default()
        .with_max_model_turns(Some(20))
        .expect("positive SDK budget should be accepted");
    assert_eq!(config.max_model_turns(), Some(20));

    let unbounded = config
        .with_max_model_turns(None)
        .expect("unbounded budget should be accepted");
    assert_eq!(unbounded.max_model_turns(), None);

    let zero_err = SubagentConfig::default()
        .with_max_model_turns(Some(0))
        .expect_err("zero max_model_turns must be rejected");
    assert_eq!(zero_err, SubagentError::ZeroMaxModelTurns);
}

#[test]
fn subagent_tool_specs_are_stable_and_schema_backed() {
    let specs = subagent_tool_specs().expect("tool specs should build");
    let names = specs
        .iter()
        .map(|spec| spec.name().as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "spawn_subagents",
            "send_subagent_message",
            "wait_subagents",
            "cancel_subagents"
        ]
    );
    assert!(specs[0].description().contains("working_dir"));
    assert!(!specs[0].description().contains("write_scope"));
    assert!(specs[1].description().contains("Do NOT send status checks"));
    assert!(specs[2].description().contains("timeout_secs"));

    for spec in &specs {
        let value = serde_json::to_value(spec.input_schema()).expect("schema serializes");
        assert!(matches!(value, Value::Object(_)));
    }

    let spawn_schema =
        serde_json::to_string(specs[0].input_schema()).expect("spawn schema should serialize");
    assert!(spawn_schema.contains("\"working_dir\""));
    assert!(!spawn_schema.contains("\"write_scope\""));
    assert!(!spawn_schema.contains("allowed_tools"));
    assert!(!spawn_schema.contains("max_model_turns"));
    assert!(!spawn_schema.contains("output_schema"));
}

#[test]
fn wait_output_serializes_compact_status_and_paths() {
    let output = WaitSubagentsOutput::new(vec![SubagentStatusView::completed(
        SubagentId::new("agent-1").expect("valid id"),
        SubagentTaskId::new("task-1").expect("valid id"),
        "Done.",
        vec![],
    )]);

    assert_eq!(
        serde_json::to_value(&output).expect("output serializes"),
        json!({
            "agents": [{
                "agent_id": "agent-1",
                "task_id": "task-1",
                "status": "completed",
                "summary": "Done.",
                "result": null,
                "changed_paths": [],
                "diagnostics": null,
                "turns_used": 0,
                "tool_calls": 0,
                "elapsed_ms": 0,
                "raw_output_bytes": 0
            }],
            "timed_out": false,
            "terminal": true,
            "pending_agent_ids": []
        })
    );
}

#[test]
fn allowed_tools_are_validated_as_tool_names() {
    let task = SubagentTaskSpec::new("Read files.", Some(4))
        .expect("valid task")
        .with_allowed_tools([ToolName::new("read_file").expect("valid tool name")]);

    assert_eq!(
        task.allowed_tools(),
        &[ToolName::new("read_file").expect("valid tool name")]
    );
}

#[test]
fn task_capability_fields_record_whether_the_parent_authored_them() {
    let omitted = SubagentTaskSpec::new("Inspect the runtime.", Some(2)).expect("valid task");
    assert!(!omitted.allowed_tools_are_explicit());
    assert!(omitted.writable());

    let explicit = omitted
        .with_allowed_tools([ToolName::new("read_file").expect("valid tool")])
        .with_writable(false);
    assert!(explicit.allowed_tools_are_explicit());
    assert!(!explicit.writable());
}

fn attach_test_parent_capabilities(
    session_name: &str,
    factory: Arc<dyn ChildAgentFactory>,
    tools: Vec<ToolName>,
    scope: ChildWorkspaceScope,
) -> (Runtime, SubagentManager) {
    let session_id = merry_core::SessionId::new(session_name).expect("valid session");
    let manager = SubagentManager::runtime_controlled(
        session_id.clone(),
        SubagentConfig::default(),
        factory,
        true,
    );
    let mut builder = Runtime::builder(session_id)
        .subagent_parent_scope(scope)
        .subagent_manager(manager.clone());
    for tool in tools {
        builder = builder.register_tool(crate::subagent::test_support::noop_read_only_tool(tool));
    }
    let runtime = builder.build().expect("parent runtime should build");
    (runtime, manager)
}

#[test]
fn omitted_child_capabilities_inherit_and_explicit_values_cannot_expand() {
    struct CapabilityFactory;
    impl ChildAgentFactory for CapabilityFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            Runtime::builder(input.session_id)
                .build()
                .map(wrap_child_agent)
        }
    }

    let (_parent, manager) = attach_test_parent_capabilities(
        "capability-inheritance",
        Arc::new(CapabilityFactory),
        vec![ToolName::new("read_file").expect("valid tool")],
        ChildWorkspaceScope::new(false, Some(PathBuf::from("crates/foo"))),
    );
    let omitted = SubagentTaskSpec::new("Inspect inherited scope.", Some(2)).expect("valid task");
    let inherited = manager
        .apply_parent_capabilities(omitted)
        .expect("omitted capabilities should inherit");
    assert_eq!(inherited.allowed_tools().len(), 1);
    assert!(!inherited.writable());
    assert_eq!(
        inherited.working_dir(),
        Some(std::path::Path::new("crates/foo"))
    );

    let expanded = SubagentTaskSpec::new("Expand tools.", Some(2))
        .expect("valid task")
        .with_allowed_tools([ToolName::new("apply_patch").expect("valid tool")]);
    assert!(matches!(
        manager.apply_parent_capabilities(expanded),
        Err(SubagentError::CapabilityExpansion {
            field: "allowed_tools",
            ..
        })
    ));
}

#[test]
fn spawn_input_tolerates_working_dir_and_name_sentinels() {
    let sentinel_input: SpawnSubagentsInput = serde_json::from_value(json!({
        "task": "Inspect files",
        "name": "null",
        "working_dir": "null"
    }))
    .expect("sentinel values deserialize to None");
    assert_eq!(sentinel_input.tasks[0].name, None);
    assert_eq!(sentinel_input.tasks[0].working_dir, None);

    let explicit_input: SpawnSubagentsInput = serde_json::from_value(json!({
        "tasks": [{
            "task": "Implement in subdirectory",
            "name": "runtime-worker",
            "working_dir": "crates/merry-runtime"
        }]
    }))
    .expect("explicit working_dir and name deserialize");
    assert_eq!(
        explicit_input.tasks[0].name.as_deref(),
        Some("runtime-worker")
    );
    assert_eq!(
        explicit_input.tasks[0].working_dir,
        Some(PathBuf::from("crates/merry-runtime"))
    );
}

#[test]
fn zero_subagent_budget_errors_report_exact_variants() {
    assert_eq!(
        SubagentConfig::default().with_max_total_tokens(Some(0)),
        Err(SubagentError::ZeroMaxTotalTokens)
    );
    assert_eq!(
        SubagentConfig::default().with_foreground_wait_budget_secs(0),
        Err(SubagentError::ZeroForegroundBudgetSecs)
    );
    assert_eq!(
        SubagentConfig::default().with_default_timeout_secs(Some(0)),
        Err(SubagentError::ZeroTimeoutSecs)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn limit_behavior_fail_preserves_original_task_index_after_earlier_rejection() {
    struct StaticChildFactory;
    impl ChildAgentFactory for StaticChildFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let provider = Arc::new(merry_llm::testing::FakeModelProvider::new(vec![Ok(
                merry_llm::ModelEvent::Completed {
                    response: merry_llm::ModelResponse::new(
                        vec![merry_llm::ModelOutput::text("done")],
                        merry_llm::FinishReason::Stop,
                        None,
                    ),
                },
            )]));
            Runtime::builder(input.session_id)
                .model_provider(
                    provider,
                    merry_llm::ModelName::new("test-model").expect("valid model"),
                )
                .build()
                .map(wrap_child_agent)
        }
    }

    let config = SubagentConfig::new(1, 1)
        .expect("valid config")
        .with_max_model_turns(Some(4))
        .expect("valid max turns")
        .with_limit_behavior(crate::SubagentLimitBehavior::Fail);
    let manager = SubagentManager::new(
        merry_core::SessionId::new("preserve-task-index").expect("valid session"),
        config,
        Arc::new(StaticChildFactory),
    );
    // Task 0 fails max_model_turns (> 4), Task 1 starts (fills max_threads = 1),
    // Task 2 is rejected by limit_behavior = Fail -> must report task_index 2, not 1.
    let output = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Too many turns.", Some(10)).expect("valid spec"),
                SubagentTaskSpec::new("Occupies slot.", Some(2)).expect("valid spec"),
                SubagentTaskSpec::new("Exceeds max_threads.", Some(2)).expect("valid spec"),
            ],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(output.spawned.len(), 1);
    assert_eq!(output.rejected.len(), 2);
    assert_eq!(output.rejected[0].task_index, 0);
    assert_eq!(output.rejected[1].task_index, 2);
    assert!(output.rejected[1].reason.contains("limit_behavior = fail"));
    manager.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn mid_run_max_total_tokens_circuit_breaker_stops_child_before_next_turn() {
    use merry_core::{ToolInputSchema, ToolSpec};
    use merry_llm::{
        FinishReason, ModelEvent, ModelName, ModelOutput, ModelResponse, ModelToolCall,
        ModelToolCallId, ToolArguments, testing::FakeModelProvider,
    };

    let call = ModelToolCall::new(
        ModelToolCallId::new("tok-call-1").expect("valid id"),
        ToolName::new("noop_probe").expect("valid tool"),
        ToolArguments::try_from(json!({})).expect("valid args"),
    );
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        // Turn 1: calls tool and reports 50 tokens (> limit of 10).
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::tool_call(call)],
                FinishReason::ToolCalls,
                Some(merry_core::ModelUsage::new(30, 20)),
            ),
        })],
        // Turn 2: must NEVER be reached because circuit breaker fires after turn 1 usage!
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("should never run")],
                FinishReason::Stop,
                Some(merry_core::ModelUsage::new(10, 10)),
            ),
        })],
    ]));

    struct NoopExecutor;
    impl crate::ToolExecutor for NoopExecutor {
        fn execute<'a>(
            &'a self,
            _call: merry_core::PendingToolCall,
            _ctx: crate::ToolExecutionContext,
        ) -> crate::ToolExecutorFuture<'a> {
            Box::pin(async { Ok(crate::ToolExecutionOutcome::succeeded_text("ok")) })
        }
    }

    struct TokenLimitFactory {
        provider: Arc<FakeModelProvider>,
    }
    impl ChildAgentFactory for TokenLimitFactory {
        fn build_child(&self, input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            let schema = schemars::Schema::try_from(json!({ "type": "object" })).expect("schema");
            let spec = ToolSpec::new(
                ToolName::new("noop_probe").expect("valid name"),
                "Noop probe tool",
                ToolInputSchema::new(schema).expect("valid input schema"),
            )
            .expect("valid tool spec");
            Runtime::builder(input.session_id)
                .model_provider(
                    Arc::clone(&self.provider) as Arc<dyn merry_llm::ModelProvider>,
                    ModelName::new("test-model").expect("valid model"),
                )
                .register_tool(crate::RegisteredTool::read_only(
                    spec,
                    Arc::new(NoopExecutor),
                ))
                .build()
                .map(wrap_child_agent)
        }
    }

    let config = SubagentConfig::new(1, 1)
        .expect("valid config")
        .with_max_total_tokens(Some(10))
        .expect("valid token cap");
    let manager = SubagentManager::new(
        merry_core::SessionId::new("token-breaker").expect("valid session"),
        config,
        Arc::new(TokenLimitFactory {
            provider: Arc::clone(&provider),
        }),
    );
    let spawned = manager
        .spawn(
            vec![SubagentTaskSpec::new("Loop with tool.", Some(5)).expect("valid task")],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds");
    let id = spawned.spawned[0].agent_id.clone();
    let waited = manager
        .wait(
            std::slice::from_ref(&id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait succeeds");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Blocked);
    assert_eq!(
        waited.agents[0].diagnostics.as_ref().map(|d| d.code()),
        Some("subagent_token_budget_exceeded")
    );
    assert_eq!(
        provider.recorded_requests().len(),
        1,
        "circuit breaker must stop child immediately before executing turn 2"
    );
}

#[test]
fn working_dir_composes_monotonically_and_tightens_writable_by_parent_and_role() {
    struct ReadOnlyRoleFactory;
    impl ChildAgentFactory for ReadOnlyRoleFactory {
        fn build_child(&self, _input: ChildAgentInput) -> Result<Agent, RuntimeError> {
            unreachable!("not invoked in capability resolution test")
        }

        fn is_read_only_role(&self, role: Option<&str>) -> bool {
            role == Some("explore")
        }
    }

    let (_rw_parent, rw_manager) = attach_test_parent_capabilities(
        "working-dir-rw",
        Arc::new(ReadOnlyRoleFactory),
        vec![ToolName::new("apply_patch").expect("valid tool")],
        ChildWorkspaceScope::new(true, Some(PathBuf::from("crates"))),
    );
    let composed_rw = rw_manager
        .apply_parent_capabilities(
            SubagentTaskSpec::new("Work in crate A.", Some(4))
                .expect("valid task")
                .with_working_dir(Some(PathBuf::from("a")))
                .expect("valid working_dir"),
        )
        .expect("inherits writable and composes working_dir");
    assert_eq!(
        composed_rw.working_dir(),
        Some(std::path::Path::new("crates/a"))
    );
    assert!(composed_rw.writable());

    // Read-only role always forces writable = false even under a writable parent.
    let ro_role = rw_manager
        .apply_parent_capabilities(
            SubagentTaskSpec::new("Explore crate A.", Some(4))
                .expect("valid task")
                .with_role(Some("explore".to_owned()))
                .expect("valid role")
                .with_working_dir(Some(PathBuf::from("a")))
                .expect("valid working_dir"),
        )
        .expect("read-only role resolves cleanly");
    assert!(!ro_role.writable());
    assert_eq!(
        ro_role.working_dir(),
        Some(std::path::Path::new("crates/a"))
    );

    // Read-only parent always forces writable = false even for writable roles.
    let (_ro_parent, ro_manager) = attach_test_parent_capabilities(
        "working-dir-ro-parent",
        Arc::new(ReadOnlyRoleFactory),
        vec![ToolName::new("apply_patch").expect("valid tool")],
        ChildWorkspaceScope::read_only_workspace_root(),
    );
    let ro_child = ro_manager
        .apply_parent_capabilities(
            SubagentTaskSpec::new("Coder under read-only parent.", Some(4))
                .expect("valid task")
                .with_role(Some("coder".to_owned()))
                .expect("valid role"),
        )
        .expect("read-only parent clamps child");
    assert!(!ro_child.writable());
}
