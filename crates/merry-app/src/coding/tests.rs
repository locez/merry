use crate::{
    coding::{
        ActionProcessBackend, CodingSubagentsConfig, HeadlessCodingRuntimeInput,
        fixed_process_backend,
    },
    testing::{FakeProcessRunner, model_name},
};
use merry::events::ToolCallResult;
use merry::process::ProcessSession;
use merry::process::{
    AcceptedLocalWorkspaceProcessAdmission, PermissionedProcessRunnerFactory, ProcessRunner,
};
use merry::providers::ModelProvider;
use merry::runtime::RuntimeJournalEvent;
use std::{path::Path, sync::Arc};

fn headless_input<'a>(
    session_id: &'a str,
    root: &'a Path,
    provider: Arc<dyn ModelProvider>,
    runner: Arc<dyn ProcessRunner>,
    permissioned_process_runner_factory: Arc<dyn PermissionedProcessRunnerFactory>,
) -> HeadlessCodingRuntimeInput<'a> {
    HeadlessCodingRuntimeInput {
        session_id,
        root,
        provider,
        model: model_name(),
        process_backend: fixed_process_backend(ProcessSession::from_parts(
            AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
            runner,
            permissioned_process_runner_factory,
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
    }
}

fn test_process_backend() -> ActionProcessBackend {
    let runner: Arc<dyn ProcessRunner> = Arc::new(FakeProcessRunner::succeeding(""));
    let factory: Arc<dyn PermissionedProcessRunnerFactory> = Arc::new(
        merry::process::StaticPermissionedProcessRunnerFactory::new(Arc::clone(&runner)),
    );
    fixed_process_backend(ProcessSession::from_parts(
        AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
        runner,
        factory,
    ))
}

mod composition;

mod project_rules;

mod skills;

mod subagents;

mod subagents_permissions;

fn resolved_tool_result(events: &[RuntimeJournalEvent]) -> &ToolCallResult {
    events
        .iter()
        .find_map(|event| match &event.payload {
            merry::runtime::RuntimeJournalPayload::ToolCallResolved { result } => Some(result),
            _ => None,
        })
        .expect("events should include a resolved tool result")
}
