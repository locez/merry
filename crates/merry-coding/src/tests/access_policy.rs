use crate::{
    CodingModelRoleConfig, CodingPermissionPolicy, CodingRuntimeBuilder, CodingRuntimeInput,
    tests::process_backend,
};
use merry_core::{ApprovalScope, HostPathPolicy, SessionId, ToolName};
use merry_llm::{
    FinishReason, ModelEvent, ModelName, ModelOutput, ModelResponse, ModelToolCall,
    ModelToolCallId, ToolArguments, testing::FakeModelProvider,
};
use merry_runtime::{
    AcceptedLocalWorkspaceProcessAdmission, ActionReviewTrigger, AgentLoopConfig, AgentLoopStatus,
    PathAccess, PathAccessRule, PathAccessRuleSource, PermissionAdmissionContext,
    PermissionAdmissionDecision, PermissionAdmissionFuture, PermissionAdmissionSource,
    PermissionedAction, ProcessRunner, RuntimeModelRole, StaticPermissionedProcessRunnerFactory,
    StepContext, StepInput,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn completed_text(text: &str) -> ModelEvent {
    ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    }
}

#[derive(Clone)]
struct ScriptedAdmission {
    responses: Arc<Mutex<std::collections::VecDeque<PermissionAdmissionDecision>>>,
    seen: Arc<Mutex<Vec<merry_runtime::PermissionRequest>>>,
}

impl ScriptedAdmission {
    fn new(responses: impl IntoIterator<Item = PermissionAdmissionDecision>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses.into_iter().collect())),
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn seen_requests(&self) -> Vec<merry_runtime::PermissionRequest> {
        self.seen.lock().expect("seen lock").clone()
    }
}

impl PermissionAdmissionSource for ScriptedAdmission {
    fn review<'a>(
        &'a self,
        request: merry_runtime::PermissionRequest,
        _context: PermissionAdmissionContext,
    ) -> PermissionAdmissionFuture<'a> {
        Box::pin(async move {
            self.seen.lock().expect("seen lock").push(request);
            let decision = self
                .responses
                .lock()
                .expect("responses lock")
                .pop_front()
                .expect("scripted admission ran out of responses");
            Ok(decision)
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn external_read_file_and_apply_patch_enforce_unified_access_policy_and_scopes() {
    let root = tempfile::tempdir().expect("temp root");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let external_file = outside.join("secret.txt");
    std::fs::write(&external_file, "top-secret\n").expect("seed external file");
    let external_path = external_file.display().to_string();

    let patch_one = format!(
        "*** Begin Patch\n*** Update File: {external_path}\n@@\n-top-secret\n+updated\n*** End Patch\n"
    );
    let patch_two = format!(
        "*** Begin Patch\n*** Update File: {external_path}\n@@\n-updated\n+twice\n*** End Patch\n"
    );

    let read_call = |id: &str| ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new(id).expect("call id"),
                ToolName::new("read_file").expect("tool name"),
                ToolArguments::try_from(json!({ "path": external_path })).expect("args"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
    };
    let patch_call = |id: &str, patch: &str| ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new(id).expect("call id"),
                ToolName::new("apply_patch").expect("tool name"),
                ToolArguments::try_from(json!({ "patch": patch })).expect("args"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
    };

    let primary = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(read_call("read-1-denied"))],
        vec![Ok(read_call("read-2-once"))],
        vec![Ok(read_call("read-3-session"))],
        vec![Ok(read_call("read-4-reused"))],
        vec![Ok(patch_call("patch-1-denied", &patch_one))],
        vec![Ok(patch_call("patch-2-session", &patch_one))],
        vec![Ok(patch_call("patch-3-reused", &patch_two))],
        vec![Ok(completed_text("all done"))],
    ]));
    let admission = ScriptedAdmission::new([
        PermissionAdmissionDecision::denied("user denied external read"),
        PermissionAdmissionDecision::approved_with_scope(ApprovalScope::Once, "allow once"),
        PermissionAdmissionDecision::approved_with_scope(
            ApprovalScope::Session,
            "allow ro session",
        ),
        PermissionAdmissionDecision::denied("user denied external write"),
        PermissionAdmissionDecision::approved_with_scope(
            ApprovalScope::Session,
            "allow rw session",
        ),
    ]);

    let coding_runtime = CodingRuntimeBuilder::new(CodingRuntimeInput::new(
        SessionId::new("m1-external-file-policy").expect("session id"),
        &workspace,
        primary.clone(),
        ModelName::new("m1-test-model").expect("model"),
        process_backend(),
    ))
    .permission_policy(CodingPermissionPolicy::host_decision_only(Arc::new(
        admission.clone(),
    )))
    .build()
    .expect("coding runtime should build");

    let result = coding_runtime
        .runtime()
        .run_agent_loop(
            StepInput::user_text("exercise external file permissions").expect("valid input"),
            StepContext::default(),
            AgentLoopConfig::new(12).expect("valid config"),
        )
        .await
        .expect("loop should complete");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);

    let seen = admission.seen_requests();
    assert_eq!(seen.len(), 5, "unexpected admission requests: {seen:?}");
    assert!(matches!(
        seen[0].action(),
        PermissionedAction::FileRead { .. }
    ));
    assert!(matches!(
        seen[1].action(),
        PermissionedAction::FileRead { .. }
    ));
    assert!(matches!(
        seen[2].action(),
        PermissionedAction::FileRead { .. }
    ));
    assert!(matches!(
        seen[3].action(),
        PermissionedAction::FileWrite { .. }
    ));
    assert!(matches!(
        seen[4].action(),
        PermissionedAction::FileWrite { .. }
    ));

    let requests = primary.recorded_requests();
    let after_denied_read = format!("{:?}", requests[1].continuations());
    assert!(
        !after_denied_read.contains("top-secret"),
        "denied read_file must never leak secret bytes: {after_denied_read}"
    );
    let after_once_read = format!("{:?}", requests[2].continuations());
    assert!(
        after_once_read.contains("top-secret"),
        "approved read_file should return file content: {after_once_read}"
    );
    assert_eq!(
        std::fs::read_to_string(&external_file).expect("final file"),
        "twice\n"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn ask_mode_passes_reversible_local_git_directly_and_clamps_destructive_redlines_to_once() {
    use merry_runtime::{
        ProcessActionIntent, ProcessExitStatus, ProcessRunnerContext, ProcessRunnerFuture,
        ProcessRunnerOutput,
    };

    #[derive(Clone, Default)]
    struct StubRunner;

    impl ProcessRunner for StubRunner {
        fn run<'a>(
            &'a self,
            intent: ProcessActionIntent,
            _context: ProcessRunnerContext,
        ) -> ProcessRunnerFuture<'a> {
            Box::pin(async move {
                ProcessRunnerOutput::new(
                    &intent,
                    ProcessExitStatus::Exited(0),
                    String::new(),
                    false,
                    String::new(),
                    false,
                )
                .map_err(|error| {
                    merry_runtime::ProcessRunnerError::infrastructure(error.to_string())
                })
            })
        }
    }

    let workspace = tempfile::tempdir().expect("workspace");
    let stub_runner: Arc<dyn ProcessRunner> = Arc::new(StubRunner);
    let stub_session = merry_process::ProcessSession::from_parts(
        AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
        Arc::clone(&stub_runner),
        Arc::new(StaticPermissionedProcessRunnerFactory::new(stub_runner)),
    );
    let stub_backend: Arc<dyn merry_process::ProcessBackend> = Arc::new(
        merry_process::LocalProcessBackend::from_session(stub_session),
    );
    let run_cmd = |id: &str, cmd: &str| ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new(id).expect("call id"),
                ToolName::new("run_process").expect("tool name"),
                ToolArguments::try_from(json!({ "command": cmd, "cwd": "." })).expect("args"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
    };

    let primary = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(run_cmd("git-1", "git commit -m first"))],
        vec![Ok(run_cmd("git-2", "git switch -c feat/test"))],
        vec![Ok(run_cmd("rm-1", "rm -rf build"))],
        vec![Ok(run_cmd("rm-2", "rm -rf build"))],
        vec![Ok(completed_text("done"))],
    ]));
    let admission = ScriptedAdmission::new([
        PermissionAdmissionDecision::approved_with_scope(
            ApprovalScope::Session,
            "attempt session on recursive delete",
        ),
        PermissionAdmissionDecision::approved_with_scope(ApprovalScope::Once, "allow once"),
    ]);

    let coding_runtime = CodingRuntimeBuilder::new(CodingRuntimeInput::new(
        SessionId::new("m1-ask-session-and-redlines").expect("session id"),
        workspace.path(),
        primary,
        ModelName::new("m1-test-model").expect("model"),
        stub_backend,
    ))
    .permission_policy(CodingPermissionPolicy::host_decision_only(Arc::new(
        admission.clone(),
    )))
    .build()
    .expect("coding runtime should build");

    let result = coding_runtime
        .runtime()
        .run_agent_loop(
            StepInput::user_text("exercise git and rm review scopes").expect("valid input"),
            StepContext::default(),
            AgentLoopConfig::new(8).expect("valid config"),
        )
        .await
        .expect("loop should complete");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);

    let seen = admission.seen_requests();
    assert_eq!(
        seen.len(),
        2,
        "reversible local git must pass directly while rm-1 and rm-2 must both prompt: {seen:?}"
    );
    assert!(
        seen[0]
            .triggers()
            .iter()
            .any(|t| matches!(t, ActionReviewTrigger::RecursiveDelete { .. }))
    );
    assert!(!seen[0].allows_session_scope());
    assert!(
        seen[1]
            .triggers()
            .iter()
            .any(|t| matches!(t, ActionReviewTrigger::RecursiveDelete { .. }))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn unrestricted_sandbox_off_allows_external_and_config_edits_and_reviews_providers() {
    use merry_process::{LocalProcessBackend, TokioProcessRunner};

    let root = tempfile::tempdir().expect("temp root");
    let workspace = root.path().join("workspace");
    let config_dir = root.path().join("config/merry");
    let state_dir = root.path().join("state/merry");
    let providers_dir = root.path().join("data/merry/providers");
    let outside_dir = root.path().join("outside");
    for dir in [
        &workspace,
        &config_dir,
        &state_dir,
        &providers_dir,
        &outside_dir,
    ] {
        std::fs::create_dir_all(dir).expect("create test dir");
    }
    let config_file = config_dir.join("config.toml");
    let provider_secret = providers_dir.join("providers.toml");
    let external_file = outside_dir.join("notes.txt");
    std::fs::write(&config_file, "profile = \"old\"\n").expect("seed config");
    std::fs::write(&provider_secret, "api_key = \"sk-super-secret\"\n").expect("seed secret");
    std::fs::write(&external_file, "hello external\n").expect("seed external");

    let host_policy = HostPathPolicy::from_merry_dirs(state_dir, providers_dir)
        .extend_product_readonly([config_dir]);
    let runner: Arc<dyn ProcessRunner> = Arc::new(TokioProcessRunner::new());
    let host_session = merry_process::ProcessSession::from_parts(
        AcceptedLocalWorkspaceProcessAdmission::accept_host(),
        Arc::clone(&runner),
        Arc::new(StaticPermissionedProcessRunnerFactory::new(runner)),
    );
    let host_backend = Arc::new(LocalProcessBackend::from_session(host_session));

    let config_patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-profile = \"old\"\n+profile = \"new\"\n*** End Patch\n",
        config_file.display()
    );
    let tool_call = |id: &str, name: &str, args: serde_json::Value| ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new(id).expect("call id"),
                ToolName::new(name).expect("tool name"),
                ToolArguments::try_from(args).expect("args"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
    };

    let primary = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call(
            "read-external",
            "read_file",
            json!({ "path": external_file.display().to_string() }),
        ))],
        vec![Ok(tool_call(
            "edit-config",
            "apply_patch",
            json!({ "patch": config_patch }),
        ))],
        vec![Ok(tool_call(
            "read-provider-denied",
            "read_file",
            json!({ "path": provider_secret.display().to_string() }),
        ))],
        vec![Ok(tool_call(
            "read-provider-approved",
            "read_file",
            json!({ "path": provider_secret.display().to_string() }),
        ))],
        vec![Ok(completed_text("done"))],
    ]));
    let admission = ScriptedAdmission::new([
        PermissionAdmissionDecision::denied("user declined provider read"),
        PermissionAdmissionDecision::approved_with_scope(
            ApprovalScope::Once,
            "user explicitly allowed once",
        ),
    ]);

    let coding_runtime = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("m1-unrestricted-off-mode").expect("session id"),
            &workspace,
            primary.clone(),
            ModelName::new("m1-test-model").expect("model"),
            host_backend,
        )
        .with_host_path_policy(host_policy),
    )
    .permission_policy(CodingPermissionPolicy::host_decision_only(Arc::new(
        admission.clone(),
    )))
    .build()
    .expect("coding runtime should build");

    let result = coding_runtime
        .runtime()
        .run_agent_loop(
            StepInput::user_text("edit config and read external in unrestricted mode")
                .expect("valid input"),
            StepContext::default(),
            AgentLoopConfig::new(8).expect("valid config"),
        )
        .await
        .expect("loop should complete");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    let seen = admission.seen_requests();
    assert_eq!(
        seen.len(),
        2,
        "external files and config.toml pass without prompting, while providers/ goes through review: {seen:?}"
    );
    assert!(seen[0].is_high_risk());
    assert!(!seen[0].allows_session_scope());
    assert_eq!(
        std::fs::read_to_string(&config_file).expect("updated config"),
        "profile = \"new\"\n"
    );
    let requests = primary.recorded_requests();
    assert!(format!("{:?}", requests[1].continuations()).contains("hello external"));
    assert!(
        !format!("{:?}", requests[3].continuations()).contains("sk-super-secret"),
        "denied providers/ read must not leak secret"
    );
    assert!(
        format!("{:?}", requests[4].continuations()).contains("sk-super-secret"),
        "user-approved once providers/ read must succeed when the user explicitly allows it"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn auto_mode_ai_approval_retains_low_risk_external_read_for_session() {
    let root = tempfile::tempdir().expect("temp root");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&outside).expect("outside");
    let external_file = outside.join("doc.txt");
    std::fs::write(&external_file, "shared-doc\n").expect("seed doc");
    let external_path = external_file.display().to_string();

    let read_call = |id: &str| ModelEvent::Completed {
        response: ModelResponse::new(
            vec![ModelOutput::tool_call(ModelToolCall::new(
                ModelToolCallId::new(id).expect("call id"),
                ToolName::new("read_file").expect("tool name"),
                ToolArguments::try_from(json!({ "path": external_path })).expect("args"),
            ))],
            FinishReason::ToolCalls,
            None,
        ),
    };

    let primary = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(read_call("auto-read-1"))],
        vec![Ok(read_call("auto-read-2"))],
        vec![Ok(completed_text("done"))],
    ]));
    let approval_model = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(
        completed_text(
            r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"low","user_authorization":"high","rationale":"safe read"}"#,
        ),
    )]]));
    let approval_role = CodingModelRoleConfig::new(
        RuntimeModelRole::ApprovalReview,
        approval_model.clone(),
        ModelName::new("m1-reviewer").expect("reviewer model"),
    )
    .expect("approval role");
    let host_fallback = ScriptedAdmission::new([]);

    let coding_runtime = CodingRuntimeBuilder::new(
        CodingRuntimeInput::new(
            SessionId::new("m1-auto-session-reuse").expect("session id"),
            &workspace,
            primary.clone(),
            ModelName::new("m1-test-model").expect("model"),
            process_backend(),
        )
        .with_model_roles(vec![approval_role]),
    )
    .permission_policy(CodingPermissionPolicy::model_then_host_fallback(Arc::new(
        host_fallback.clone(),
    )))
    .build()
    .expect("coding runtime should build");

    let result = coding_runtime
        .runtime()
        .run_agent_loop(
            StepInput::user_text("read external doc twice").expect("valid input"),
            StepContext::default(),
            AgentLoopConfig::new(6).expect("valid config"),
        )
        .await
        .expect("loop should complete");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert_eq!(
        approval_model.recorded_requests().len(),
        1,
        "AI approval of low-risk external read must retain for session so second read skips AI review"
    );
    assert!(host_fallback.seen_requests().is_empty());
    let requests = primary.recorded_requests();
    assert!(format!("{:?}", requests[1].continuations()).contains("shared-doc"));
    assert!(format!("{:?}", requests[2].continuations()).contains("shared-doc"));
}

#[tokio::test(flavor = "current_thread")]
async fn trusted_readonly_write_ceiling_denies_patch_without_prompting_or_crashing() {
    let root = tempfile::tempdir().expect("temp root");
    let workspace = root.path().join("workspace");
    let ro_dir = root.path().join("readonly");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&ro_dir).expect("ro dir");
    let ro_file = ro_dir.join("locked.txt");
    std::fs::write(&ro_file, "before\n").expect("seed ro file");
    let ro_path = ro_file.display().to_string();

    let patch = format!(
        "*** Begin Patch\n*** Update File: {ro_path}\n@@\n-before\n+after\n*** End Patch\n"
    );
    let primary = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::tool_call(ModelToolCall::new(
                    ModelToolCallId::new("patch-ro").expect("call id"),
                    ToolName::new("apply_patch").expect("tool name"),
                    ToolArguments::try_from(json!({ "patch": patch })).expect("args"),
                ))],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        vec![Ok(completed_text("handled denial"))],
    ]));

    let ro_session = merry_process::ProcessSession::from_parts(
        AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
        Arc::new(merry_process::TokioProcessRunner::new()),
        Arc::new(StaticPermissionedProcessRunnerFactory::new(Arc::new(
            merry_process::TokioProcessRunner::new(),
        ))),
    )
    .with_access_policy_inputs(
        vec![PathAccessRule::new(
            &ro_dir,
            PathAccess::ReadOnly,
            PathAccessRuleSource::TrustedGlobalConfig,
        )],
        true,
    );
    let backend: Arc<dyn merry_process::ProcessBackend> =
        Arc::new(merry_process::LocalProcessBackend::from_session(ro_session));
    let admission = ScriptedAdmission::new([]);

    let coding_runtime = CodingRuntimeBuilder::new(CodingRuntimeInput::new(
        SessionId::new("m1-ro-ceiling-deny").expect("session id"),
        &workspace,
        primary.clone(),
        ModelName::new("m1-test-model").expect("model"),
        backend,
    ))
    .permission_policy(CodingPermissionPolicy::host_decision_only(Arc::new(
        admission.clone(),
    )))
    .build()
    .expect("coding runtime should build");

    let result = coding_runtime
        .runtime()
        .run_agent_loop(
            StepInput::user_text("attempt write to trusted readonly path").expect("input"),
            StepContext::default(),
            AgentLoopConfig::new(4).expect("config"),
        )
        .await
        .expect("loop must complete cleanly instead of crashing with RuntimeError");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    assert!(
        admission.seen_requests().is_empty(),
        "trusted readonly write ceiling must reject before permission review"
    );
    assert_eq!(
        std::fs::read_to_string(&ro_file).expect("unchanged"),
        "before\n"
    );
    assert!(
        format!("{:?}", primary.recorded_requests()[1].continuations()).contains("path_denied")
    );
}
