use crate::{
    coding::{
        CodingSubagentsConfig, HeadlessCodingRuntimeInput, SandboxMode, build_headless_coding,
        coding_agent_process_admission, fixed_process_backend,
    },
    testing::collect_runtime_step_events,
    testing::{FakeProcessRunner, ScriptedProvider, model_name},
};
use merry::events::{ToolInputSchema, ToolName, ToolSpec};
use merry::process::ProcessSession;
use merry::process::{AcceptedLocalWorkspaceProcessAdmission, ProcessRunner};
use merry::profiles::CODING_LOOP_PROCESS_TOOL;
use merry::providers::{FinishReason, ModelEvent, ModelOutput, ModelResponse};
use merry::runtime::{
    RegisteredTool, StepContext, StepInput, ToolExecutionContext, ToolExecutionOutcome,
    ToolExecutor, ToolExecutorFuture,
};
use std::sync::Arc;

#[test]
fn off_mode_admits_the_host_process_profile() {
    let admission = coding_agent_process_admission(SandboxMode::Off);

    assert_eq!(
        admission.sandbox_profile(),
        merry::process::LocalWorkspaceProcessSandboxProfile::Host
    );
}

#[test]
fn workspace_mode_admits_the_local_workspace_process_profile() {
    let admission = coding_agent_process_admission(SandboxMode::Workspace);

    assert_eq!(
        admission.sandbox_profile(),
        merry::process::LocalWorkspaceProcessSandboxProfile::LocalWorkspace
    );
}

struct StaticOkExecutor;

impl ToolExecutor for StaticOkExecutor {
    fn execute<'a>(
        &'a self,
        _call: merry::events::PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async { Ok(ToolExecutionOutcome::succeeded_text("ok")) })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn headless_runtime_uses_coding_agent_profile() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("mkdir workspace");
    let provider = ScriptedProvider::new(vec![vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text("done")], FinishReason::Stop, None),
    })]]);
    let runner: Arc<dyn ProcessRunner> = Arc::new(FakeProcessRunner::succeeding(""));
    let permissioned_factory = Arc::new(
        merry::process::StaticPermissionedProcessRunnerFactory::new(Arc::clone(&runner)),
    );

    let runtime = build_headless_coding(HeadlessCodingRuntimeInput {
        session_id: "headless-coding-runtime-profile",
        root: &workspace,
        provider: Arc::new(provider.clone()),
        model: model_name(),
        process_backend: fixed_process_backend(ProcessSession::from_parts(
            AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
            runner,
            permissioned_factory,
        )),
        extra_tools: Vec::new(),
        automatic_compaction: merry::CompactionConfig::disabled(),
        history_retention: merry::HistoryRetention::default(),
        retry_policy: None,
        context_compaction: None,
        approval_review: None,
        context_window_tokens: None,
        catalog_context_window: None,
        skill_roots: Vec::new(),
        skill_catalog: None,
        global_instructions: None,
        host_path_policy: merry::paths::HostPathPolicy::new(),
        subagents: CodingSubagentsConfig::default(),
        workspace_tool_limits: None,
        workspace_writable: true,
    })
    .expect("headless coding runtime should build");

    collect_runtime_step_events(
        &runtime,
        StepInput::user_text("Inspect workspace.").expect("valid input"),
        StepContext::default(),
    )
    .await
    .expect("runtime step should complete");

    let request = provider.recorded_requests()[0].clone();
    let stable_text = request
        .stable_prefix_messages()
        .iter()
        .map(|message| message.content().as_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(stable_text.contains("<merry_project_capabilities>"));
    assert!(stable_text.contains("starts with no network access"));
    assert!(stable_text.contains("Action PATH search tools:"));
    assert!(stable_text.contains("user's current input language"));
    assert!(request.turn_volatile_input().is_empty());
    assert!(
        request
            .dynamic_messages()
            .iter()
            .all(|msg| !msg.content().as_text().contains("project-capabilities"))
    );
    assert!(
        request
            .tools()
            .iter()
            .any(|tool| tool.name().as_str() == CODING_LOOP_PROCESS_TOOL)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn headless_runtime_registers_extra_tools() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("mkdir workspace");
    let provider = ScriptedProvider::new(vec![vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text("done")], FinishReason::Stop, None),
    })]]);
    let runner: Arc<dyn ProcessRunner> = Arc::new(FakeProcessRunner::succeeding(""));
    let permissioned_factory = Arc::new(
        merry::process::StaticPermissionedProcessRunnerFactory::new(Arc::clone(&runner)),
    );
    let schema = schemars::Schema::try_from(serde_json::json!({
        "type": "object",
        "properties": {}
    }))
    .expect("test schema should be valid");
    let spec = ToolSpec::new(
        ToolName::new("mcp_docs_read").expect("valid tool name"),
        "Read docs through MCP",
        ToolInputSchema::new(schema).expect("schema should be valid"),
    )
    .expect("tool spec should be valid");

    let runtime = build_headless_coding(HeadlessCodingRuntimeInput {
        session_id: "headless-coding-runtime-extra-tools",
        root: &workspace,
        provider: Arc::new(provider.clone()),
        model: model_name(),
        process_backend: fixed_process_backend(ProcessSession::from_parts(
            AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
            runner,
            permissioned_factory,
        )),
        automatic_compaction: merry::CompactionConfig::disabled(),
        history_retention: merry::HistoryRetention::default(),
        retry_policy: None,
        context_compaction: None,
        approval_review: None,
        context_window_tokens: None,
        catalog_context_window: None,
        skill_roots: Vec::new(),
        skill_catalog: None,
        global_instructions: None,
        host_path_policy: merry::paths::HostPathPolicy::new(),
        subagents: CodingSubagentsConfig::default(),
        workspace_tool_limits: None,
        workspace_writable: true,
        extra_tools: vec![RegisteredTool::read_only(spec, Arc::new(StaticOkExecutor))],
    })
    .expect("headless coding runtime should build");

    collect_runtime_step_events(
        &runtime,
        StepInput::user_text("Inspect tools.").expect("valid input"),
        StepContext::default(),
    )
    .await
    .expect("runtime step should complete");

    let request = provider.recorded_requests()[0].clone();
    assert!(
        request
            .tools()
            .iter()
            .any(|tool| tool.name().as_str() == "mcp_docs_read")
    );
}
