use crate::{
    CodingModelRoleConfig, CodingModelRoleConfigError, CodingRuntimeBuildError,
    CodingRuntimeBuilder, CodingRuntimeInput, CodingSubagentsConfig,
    DEFAULT_CODING_AGENT_MAX_MODEL_TURNS,
    tests::{completing_provider, process_backend},
};
use merry_core::{SessionId, ToolName};
use merry_llm::{ModelName, ModelProvider, ModelRetryPolicy};
use merry_runtime::{RuntimeModelRole, StepContext, StepInput, SubagentConfig};
use std::sync::Arc;

#[tokio::test(flavor = "current_thread")]
async fn parent_builder_composes_full_coding_runtime_and_loop_policy() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let provider = completing_provider();
    let provider_input: Arc<dyn ModelProvider> = provider.clone();
    let model = ModelName::new("debug-model").expect("model name should be valid");
    let subagents = CodingSubagentsConfig::enabled(
        SubagentConfig::new(2, 1)
            .expect("subagent limits should be valid")
            .with_model_turn_bounds(2048, Some(2048))
            .expect("coding subagent bounds should be valid"),
    );
    let input = CodingRuntimeInput::new(
        SessionId::new("coding-parent-builder").expect("session id should be valid"),
        temp.path(),
        provider_input.clone(),
        model.clone(),
        process_backend(),
    )
    .with_automatic_compaction(merry_runtime::CompactionConfig::disabled())
    .with_retry_policy(ModelRetryPolicy::disabled())
    .with_model_role(
        CodingModelRoleConfig::new(RuntimeModelRole::ContextCompaction, provider_input, model)
            .expect("secondary model role should be valid"),
    )
    .with_subagents(subagents);

    let coding_runtime = CodingRuntimeBuilder::new(input)
        .build()
        .expect("full coding runtime should build");
    assert_eq!(
        coding_runtime.loop_config().max_model_turns(),
        DEFAULT_CODING_AGENT_MAX_MODEL_TURNS
    );
    let tool_names = coding_runtime
        .profile()
        .tool_names()
        .into_iter()
        .map(ToolName::as_str)
        .collect::<Vec<_>>();
    for tool in [
        "run_process",
        "request_permissions",
        "read_background_process",
        "stop_background_process",
        "read_file",
        "apply_patch",
        "web_fetch",
        "browser_tab",
        "browser_network",
        "spawn_subagents",
        "send_subagent_message",
        "wait_subagents",
        "cancel_subagents",
    ] {
        assert!(tool_names.contains(&tool), "missing composed tool {tool}");
    }

    let loop_config = coding_runtime.loop_config();
    let result = super::run_turn(
        coding_runtime.runtime(),
        StepInput::user_text("Inspect the workspace.").expect("input should be valid"),
        StepContext::default(),
        loop_config,
    )
    .await
    .expect("coding loop should complete");
    assert!(matches!(
        result.status(),
        merry_runtime::AgentLoopStatus::Completed
    ));
    assert_eq!(provider.recorded_requests().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn command_generation_builder_is_read_only_even_with_full_policy_inputs() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let provider = completing_provider();
    let model = ModelName::new("debug-model").expect("model name should be valid");
    let input = CodingRuntimeInput::new(
        SessionId::new("coding-command-builder").expect("session id should be valid"),
        temp.path(),
        provider.clone(),
        model,
        process_backend(),
    )
    .with_subagents(CodingSubagentsConfig::enabled(
        SubagentConfig::new(2, 1)
            .expect("subagent limits should be valid")
            .with_model_turn_bounds(2048, Some(2048))
            .expect("coding subagent bounds should be valid"),
    ));

    let coding_runtime = CodingRuntimeBuilder::for_command_generation(input)
        .build()
        .expect("command generation runtime should build");
    let tool_names = coding_runtime
        .profile()
        .tool_names()
        .into_iter()
        .map(ToolName::as_str)
        .collect::<Vec<_>>();
    assert!(tool_names.contains(&"read_file"));
    for tool in [
        "run_process",
        "request_permissions",
        "read_background_process",
        "stop_background_process",
        "apply_patch",
        "web_fetch",
        "browser_tab",
        "browser_network",
        "spawn_subagents",
        "send_subagent_message",
        "wait_subagents",
        "cancel_subagents",
    ] {
        assert!(
            !tool_names.contains(&tool),
            "read-only runtime exposed {tool}"
        );
    }

    let result = super::run_turn(
        coding_runtime.runtime(),
        StepInput::user_text("Describe the workspace.").expect("input should be valid"),
        StepContext::default(),
        coding_runtime.loop_config(),
    )
    .await
    .expect("read-only loop should complete");
    assert!(matches!(
        result.status(),
        merry_runtime::AgentLoopStatus::Completed
    ));
}

#[test]
fn full_builder_rejects_missing_process_backend() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let provider = completing_provider();
    let input = CodingRuntimeInput::read_only(
        SessionId::new("coding-missing-process").expect("session id should be valid"),
        temp.path(),
        provider,
        ModelName::new("debug-model").expect("model name should be valid"),
    );

    let error = match CodingRuntimeBuilder::new(input).build() {
        Ok(_) => panic!("full coding runtime must require a process backend"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        CodingRuntimeBuildError::MissingProcessBackend
    ));
}

#[test]
fn parent_builder_rejects_ambiguous_model_roles() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let provider = completing_provider();
    let provider_input: Arc<dyn ModelProvider> = provider.clone();
    let model = ModelName::new("debug-model").expect("model name should be valid");
    let role = CodingModelRoleConfig::new(
        RuntimeModelRole::ContextCompaction,
        provider_input.clone(),
        model.clone(),
    )
    .expect("secondary model role should be valid");
    let duplicate_input = CodingRuntimeInput::read_only(
        SessionId::new("coding-duplicate-role").expect("session id should be valid"),
        temp.path(),
        provider_input.clone(),
        model.clone(),
    )
    .with_model_roles([role.clone(), role]);
    let duplicate_error =
        match CodingRuntimeBuilder::for_command_generation(duplicate_input).build() {
            Ok(_) => panic!("duplicate model roles must be rejected"),
            Err(error) => error,
        };
    assert!(matches!(
        duplicate_error,
        CodingRuntimeBuildError::DuplicateModelRole {
            role: RuntimeModelRole::ContextCompaction
        }
    ));

    let primary_error = match CodingModelRoleConfig::new(RuntimeModelRole::Primary, provider, model)
    {
        Ok(_) => panic!("primary role must be rejected at construction"),
        Err(error) => error,
    };
    assert!(matches!(
        primary_error,
        CodingModelRoleConfigError::PrimaryRole
    ));
}

#[cfg(feature = "pdf")]
#[tokio::test(flavor = "current_thread")]
async fn coding_runtime_wires_pdf_rasterizing_media_processor() {
    use merry_llm::{testing::FakeModelProvider, *};
    use merry_runtime::{UserMediaInput, UserMessageInput};
    let tmp = tempfile::tempdir().unwrap();
    let pdf = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 20 20]>>endobj\nxref\n0 4\n0000000000 65535 f \n0000000009 00000 n \n0000000052 00000 n \n0000000101 00000 n \ntrailer<</Size 4/Root 1 0 R>>\nstartxref\n162\n%%EOF\n";
    let base = ModelCapabilities::new(true, true, true, true, None, None).unwrap();
    let (sid, mdl) = (SessionId::new("pdf").unwrap(), ModelName::new("m").unwrap());
    let mime = merry_core::MimeType::new("application/pdf").unwrap();
    for (mods, expect) in [
        (&["text", "image"][..], "image/png"),
        (&["text", "image", "pdf"], "application/pdf"),
    ] {
        let mc = MediaCapabilities {
            input_modalities: ModelModalities::from_labels(mods.iter().copied()).unwrap(),
            ..Default::default()
        };
        let resp = ModelResponse::new(vec![ModelOutput::text("ok")], FinishReason::Stop, None);
        let caps = base.clone().with_media(mc);
        let p = Arc::new(FakeModelProvider::with_capabilities(
            vec![Ok(ModelEvent::Completed { response: resp })],
            caps,
        ));
        let inp = CodingRuntimeInput::read_only(sid.clone(), tmp.path(), p.clone(), mdl.clone());
        let rt = CodingRuntimeBuilder::for_command_generation(inp)
            .build()
            .unwrap();
        let m = UserMediaInput::from_bytes("a.pdf", mime.clone(), pdf.to_vec()).unwrap();
        let msg = UserMessageInput::new("hi", vec![m]).unwrap();
        let step = StepInput::from_user_messages([msg]).unwrap();
        super::run_turn(rt.runtime(), step, StepContext::default(), rt.loop_config())
            .await
            .unwrap();
        let reqs = p.recorded_requests();
        let mut media = reqs[0].messages().iter().flat_map(|x| x.content().media());
        assert_eq!(media.next().unwrap().mime_type.as_str(), expect);
    }
}
