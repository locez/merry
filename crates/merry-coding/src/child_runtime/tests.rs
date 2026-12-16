use super::*;
use crate::{CodingAgentProfileBuilder, CodingModelRoleConfig, CodingPermissionPolicy};
use futures_util::StreamExt;
use merry_core::{
    RuntimeJournalEvent, RuntimeJournalPayload, SessionId, ToolCallResultStatus, ToolName,
};
use merry_llm::{
    FinishReason, GenerationConfig, ModelEvent, ModelName, ModelOutput, ModelProvider,
    ModelResponse, ModelRetryPolicy, ModelToolCall, ModelToolCallId, ToolArguments,
    testing::FakeModelProvider,
};
use merry_process::{LocalProcessBackend, ProcessBackend, ProcessSession, TokioProcessRunner};
use merry_runtime::{
    AcceptedLocalWorkspaceProcessAdmission, ChildWorkspaceScope, CitationCompactionPolicy,
    CompactionConfig, HistoryRetention, LiveAgentEnv, LivePermissionGovernance,
    PermissionAdmissionContext, PermissionAdmissionDecision, PermissionAdmissionFuture,
    PermissionAdmissionSource, PermissionReviewMode, PermissionReviewRules,
    ProcessRunner as RuntimeProcessRunner, RoleProviderSnapshot, Runtime, RuntimeModelRole,
    SessionReviewGuidance, StaticPermissionedProcessRunnerFactory, StepContext, StepInput,
    SubagentConfig, SubagentTaskSpec, TaskAnchor, WorkspaceReviewNotes,
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

mod pillar_a;
mod review_regressions;

pub(super) fn process_backend_at(root: &Path) -> Arc<dyn ProcessBackend> {
    let runner: Arc<dyn RuntimeProcessRunner> =
        Arc::new(TokioProcessRunner::new_at_workspace_root(root));
    let permissioned_factory = Arc::new(StaticPermissionedProcessRunnerFactory::new(Arc::clone(
        &runner,
    )));
    let session = ProcessSession::from_parts(
        AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
        runner,
        permissioned_factory,
    );
    Arc::new(LocalProcessBackend::from_session(session))
}

pub(super) fn host_for_test(
    root: &Path,
    role_catalog: SubagentRoleCatalog,
    max_depth: u8,
) -> Arc<CodingAssemblyHost> {
    Arc::new(CodingAssemblyHost {
        process_backend: Some(process_backend_at(root)),
        parent_process_permissions: None,
        skill_roots: Vec::new(),
        skill_catalog: None,
        project_rules: None,
        host_path_policy: HostPathPolicy::new(),
        workspace_tool_limits: WorkspaceToolLimits::default(),
        extra_tools: Vec::new(),
        durable_memory: None,
        browser_process_launcher: None,
        subagent_config: SubagentConfig::new(2, max_depth)
            .expect("subagent config valid")
            .with_model_turn_bounds(1, Some(80))
            .expect("turn bounds valid"),
        role_catalog,
        max_parallel_tool_calls: None,
    })
}

pub(crate) fn live_env_for(
    root: &Path,
    provider: Arc<dyn ModelProvider>,
    model: &str,
    delegatable_tools: Vec<ToolName>,
    governance: LivePermissionGovernance,
) -> LiveAgentEnv {
    LiveAgentEnv {
        owner_session_id: SessionId::new("parent-session").expect("parent valid"),
        depth: 0,
        workspace_root: root.to_path_buf(),
        effective_working_dir: PathBuf::from("."),
        primary_provider: provider,
        primary_model: ModelName::new(model).expect("model valid"),
        primary_context_window: None,
        primary_catalog_context_window: None,
        primary_retry_policy: ModelRetryPolicy::disabled(),
        primary_generation_config: GenerationConfig::default(),
        compaction_role: None,
        approval_review_role: None,
        automatic_compaction: Some(CompactionConfig::disabled()),
        history_retention: HistoryRetention::default(),
        permission_governance: governance,
        workspace_scope: ChildWorkspaceScope::workspace_root(),
        delegatable_tools,
        native_hooks: None,
        child_session_store: None,
        settings_epoch: 0,
    }
}

pub(crate) fn default_governance() -> LivePermissionGovernance {
    LivePermissionGovernance::new(
        PermissionReviewMode::DefaultForTrust,
        None,
        PermissionReviewRules::default(),
        SessionReviewGuidance::new(),
        WorkspaceReviewNotes::new(),
    )
}

pub(super) fn child_input_with_env(
    session: &str,
    task: SubagentTaskSpec,
    allowed_tools: Vec<ToolName>,
    env: LiveAgentEnv,
) -> ChildAgentInput {
    let workspace_scope = ChildWorkspaceScope::from_task(&task);
    ChildAgentInput {
        parent_session_id: env.owner_session_id.clone(),
        agent_id: None,
        session_id: SessionId::new(session).expect("child session valid"),
        session_store: None,
        loaded_session: None,
        task_anchor: TaskAnchor::new(task.task()).expect("anchor valid"),
        task,
        allowed_tools,
        workspace_scope,
        depth: env.depth.saturating_add(1),
        generation_config: env.primary_generation_config.clone(),
        live_env: Some(env),
        activity_hub: None,
    }
}

pub(super) async fn run_text_step(runtime: &Runtime, text: &str) -> Vec<RuntimeJournalEvent> {
    runtime
        .step(
            StepInput::user_text(text).expect("step input valid"),
            StepContext::default(),
        )
        .expect("step starts")
        .collect()
        .await
}

pub(super) fn completed_text(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    }
}

pub(super) fn permission_call_event() -> ModelEvent {
    let call = ModelToolCall::new(
        ModelToolCallId::new("child-permission-call").expect("call id valid"),
        ToolName::new("request_permissions").expect("tool name valid"),
        ToolArguments::try_from(json!({
            "reason": "Run the exact child command.",
            "requested": {"network": true},
            "for_action": { "command": "printf child-permission", "cwd": "." }
        }))
        .expect("permission arguments valid"),
    );
    ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(call)],
            FinishReason::ToolCalls,
            None,
        ),
    }
}

pub(super) fn resolved_success(events: &[RuntimeJournalEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            &event.payload,
            RuntimeJournalPayload::ToolCallResolved { result }
                if result.status() == ToolCallResultStatus::Succeeded
        )
    })
}

#[derive(Clone)]
pub(super) struct CountingAdmission {
    calls: Arc<AtomicUsize>,
    decision: PermissionAdmissionDecision,
}

impl CountingAdmission {
    pub(super) fn approving() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            decision: PermissionAdmissionDecision::approved("host approved"),
        }
    }

    pub(super) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PermissionAdmissionSource for CountingAdmission {
    fn review<'a>(
        &'a self,
        _request: merry_runtime::PermissionRequest,
        _context: PermissionAdmissionContext,
    ) -> PermissionAdmissionFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.decision.clone())
        })
    }
}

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
        .expect("valid task")
        .with_write_scope(Vec::<&str>::new())
        .expect("empty write scope valid");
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
        .expect("valid task")
        .with_write_scope(["src"])
        .expect("write scope valid");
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
        primary.clone(),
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

    let approval_primary = Arc::new(FakeModelProvider::new(vec![Ok(permission_call_event())]));
    env.primary_provider = approval_primary;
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
        .execute_tool_call(
            pending[0].id(),
            merry_runtime::ToolExecutionContext::default(),
        )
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
    std::fs::create_dir_all(sub.join("src")).expect("create subdir");
    std::fs::write(temp.path().join("root.txt"), "root-ok\n").expect("write root");
    std::fs::write(sub.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("write lib");

    let provider = Arc::new(FakeModelProvider::new(vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(
            vec![
                ModelOutput::ToolCall {
                    call: ModelToolCall::new(
                        ModelToolCallId::new("call-read").expect("id"),
                        ToolName::new("read_file").expect("tool"),
                        ToolArguments::try_from(json!({ "path": "src/lib.rs" })).expect("args"),
                    ),
                },
                ModelOutput::ToolCall {
                    call: ModelToolCall::new(
                        ModelToolCallId::new("call-patch").expect("id"),
                        ToolName::new("apply_patch").expect("tool"),
                        ToolArguments::try_from(json!({
                            "patch": "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-pub fn v() -> u32 { 1 }\n+pub fn v() -> u32 { 2 }\n*** End Patch\n"
                        }))
                        .expect("args"),
                    ),
                },
                ModelOutput::ToolCall {
                    call: ModelToolCall::new(
                        ModelToolCallId::new("call-proc").expect("id"),
                        ToolName::new("run_process").expect("tool"),
                        ToolArguments::try_from(json!({
                            "command": "printf child-write > written.txt && pwd && cat ../../root.txt"
                        }))
                        .expect("args"),
                    ),
                },
            ],
            FinishReason::ToolCalls,
            None,
        ),
    })]));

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
        .expect("working_dir")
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
                &merry_core::ToolCallId::new(call_id).expect("call id"),
                merry_runtime::ToolExecutionContext::default(),
            )
            .await
            .expect("tool executes");
        assert!(
            resolved_success(&events),
            "tool {call_id} failed: {events:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(sub.join("src/lib.rs")).expect("patched file"),
        "pub fn v() -> u32 { 2 }\n"
    );
    assert_eq!(
        std::fs::read_to_string(sub.join("written.txt")).expect("command wrote inside crates/foo"),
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
    let factory = CodingChildAgentFactory {
        host: host_for_test(temp.path(), SubagentRoleCatalog::builtin(), 1),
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
            .expect("read scope")
            .with_write_scope(Vec::<&str>::new())
            .expect("ro")
            .with_context_files(["src/lib.rs:2-3"])
            .expect("context files")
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
            merry_llm::ModelInputItem::Message(msg)
                if msg.role() == merry_llm::ModelMessageRole::System =>
            {
                Some(msg.content().as_text())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(system_text.contains("<merry_subagent_instructions>"));
    assert!(!system_text.contains("<merry_runtime_instructions>"));
    assert!(!system_text.contains("<merry_task_anchor>"));
    assert!(system_text.contains("<merry_subagent_role>"));

    let full_input_text = requests[0]
        .input()
        .iter()
        .filter_map(|item| match item {
            merry_llm::ModelInputItem::Message(msg) => Some(msg.content().as_text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(full_input_text.contains("<merry_subagent_handoff>"));
    assert!(full_input_text.contains("<expected_output>"));
    assert!(full_input_text.contains("<context_file path=\"src/lib.rs:2-3\">"));
    assert!(full_input_text.contains("2: pub fn beta() {}"));

    let prefix_len = requests[0].stable_prefix_item_count();
    assert_eq!(prefix_len, requests[1].stable_prefix_item_count());
    assert_eq!(
        &requests[0].input()[..prefix_len],
        &requests[1].input()[..prefix_len],
        "sibling children of same role must share byte-identical stable prefix"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn read_only_child_retains_connected_session_permissions_and_static_path_rules() {
    use merry_runtime::{
        CapabilityPolicy, ChildWorkspacePolicyOverride, LivePolicyBaseline, LivePolicyHandle,
        NetworkAccessPolicy, ProcessSessionPermissions, WorkspaceAccessPolicy,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let allowed_ext = temp.path().join("allowed-ext");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&allowed_ext).expect("allowed external");
    std::fs::write(allowed_ext.join("doc.txt"), "hello external\n").expect("write");

    let access = WorkspaceAccessPolicy::new(&workspace, true).with_static_rules([
        merry_runtime::PathAccessRule::new(
            &allowed_ext,
            merry_runtime::PathAccess::ReadOnly,
            merry_runtime::PathAccessRuleSource::TrustedGlobalConfig,
        ),
    ]);
    let live_handle = LivePolicyHandle::new(LivePolicyBaseline::new(
        true,
        Some(access),
        Vec::new(),
        NetworkAccessPolicy::new(CapabilityPolicy::Ask, true),
    ));
    let child_perms = ProcessSessionPermissions::new();
    let child_handle = live_handle.for_child(
        Some(child_perms.view()),
        Some(ChildWorkspacePolicyOverride::new(false)),
    );
    let runner: Arc<dyn RuntimeProcessRunner> = Arc::new(TokioProcessRunner::new());
    let permissioned_factory = Arc::new(StaticPermissionedProcessRunnerFactory::new(Arc::clone(
        &runner,
    )));
    let child_session = ProcessSession::from_parts(
        AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
        runner,
        permissioned_factory,
    )
    .with_session_permissions(child_perms.clone())
    .with_live_policy(child_handle.clone());

    let profile = CodingAgentProfileBuilder::new(&workspace)
        .read_only_process_session(child_session)
        .build()
        .expect("profile builds");
    let read_call_event = ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::ToolCall {
                call: ModelToolCall::new(
                    ModelToolCallId::new("call-ro-ext").expect("id"),
                    ToolName::new("read_file").expect("tool"),
                    ToolArguments::try_from(json!({
                        "path": allowed_ext.join("doc.txt").display().to_string()
                    }))
                    .expect("args"),
                ),
            }],
            FinishReason::ToolCalls,
            None,
        ),
    };
    let builder = Runtime::builder(SessionId::new("child-ro-connected").expect("id"))
        .model_provider(
            Arc::new(FakeModelProvider::new(vec![Ok(read_call_event)])),
            ModelName::new("test-model").expect("model"),
        );
    let runtime = profile
        .apply_to(builder)
        .expect("apply")
        .build()
        .expect("build");

    let _ = run_text_step(&runtime, "read external doc").await;
    let call_id = merry_core::ToolCallId::new("call-ro-ext").expect("id");
    let read_events = runtime
        .execute_tool_call(&call_id, merry_runtime::ToolExecutionContext::default())
        .await
        .expect("execute read_file");
    assert!(resolved_success(&read_events));

    child_perms
        .retain_domain_grants(["docs.rs".to_owned()])
        .expect("retain grant");
    assert_eq!(
        child_handle.evaluate_network_host("docs.rs", &[]),
        merry_runtime::NetworkAccessDecision::Allow
    );
}
