use crate::{
    coding::{
        CodingPermissionPolicy, CodingSubagentsConfig, HeadlessCodingRuntimeInput,
        RuntimeRoleProviderConfig, build_headless_coding_with_policy_composition,
        tests::test_process_backend,
    },
    permission_prompt::{PermissionReviewView, permission_review_lines},
    testing::{ScriptedProvider, model_name},
};
use merry::events::ToolName;
use merry::permissions::{
    ApprovalScope, ChannelPermissionAdmissionSource, PermissionActor, PermissionReviewRules,
};
use merry::providers::{
    FinishReason, ModelEvent, ModelOutput, ModelResponse, ModelToolCall, ModelToolCallId,
    ToolArguments,
};
use merry::runtime::{StepContext, StepInput, SubagentConfig};
use merry::{AgentLoopConfig, AgentLoopStatus};
use serde_json::{Map, Value};
use std::sync::Arc;

#[tokio::test(flavor = "current_thread")]
async fn child_permission_request_carries_subagent_actor_attribution() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("mkdir workspace");

    let provider = ScriptedProvider::new(vec![
        // Parent spawns a named coder subagent.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::tool_call(ModelToolCall::new(
                    ModelToolCallId::new("call-spawn-perm").expect("valid call id"),
                    ToolName::new("spawn_subagents").expect("valid tool name"),
                    ToolArguments::try_from(Value::Object(Map::from_iter([
                        (
                            "tasks".to_owned(),
                            Value::Array(vec![Value::Object(Map::from_iter([
                                (
                                    "task".to_owned(),
                                    Value::String("Run network fetch.".to_owned()),
                                ),
                                ("name".to_owned(), Value::String("fetcher".to_owned())),
                                ("role".to_owned(), Value::String("coder".to_owned())),
                            ]))]),
                        ),
                        ("wait".to_owned(), Value::String("all".to_owned())),
                    ])))
                    .expect("valid spawn args"),
                ))],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        // Child requests network permission via request_permissions.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::tool_call(ModelToolCall::new(
                    ModelToolCallId::new("call-child-perm").expect("valid call id"),
                    ToolName::new("request_permissions").expect("valid tool name"),
                    ToolArguments::try_from(serde_json::json!({
                        "reason": "fetch package metadata",
                        "requested": {"network": true},
                        "for_action": {
                            "command": "echo hello",
                            "cwd": "."
                        }
                    }))
                    .expect("valid perm args"),
                ))],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        // Child finishes after approval.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("child done")],
                FinishReason::Stop,
                None,
            ),
        })],
        // Parent finishes.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("parent done")],
                FinishReason::Stop,
                None,
            ),
        })],
    ]);

    let (source, mut rx) = ChannelPermissionAdmissionSource::channel(4);
    let runtime = build_headless_coding_with_policy_composition(
        HeadlessCodingRuntimeInput {
            session_id: "coding-child-permission-actor",
            root: &workspace,
            provider: Arc::new(provider),
            model: model_name(),
            process_backend: test_process_backend(),
            extra_tools: Vec::new(),
            automatic_compaction: merry::CompactionConfig::disabled(),
            history_retention: merry::HistoryRetention::default(),
            retry_policy: Some(merry::providers::ModelRetryPolicy::disabled()),
            context_compaction: None,
            approval_review: None,
            context_window_tokens: None,
            catalog_context_window: None,
            skill_roots: Vec::new(),
            skill_catalog: None,
            global_instructions: Some(
                merry::coding::GlobalInstructions::single(
                    "AGENTS.md",
                    "Approval reviewer must never see global sentinel.",
                )
                .expect("valid global instructions"),
            ),
            subagents: CodingSubagentsConfig::enabled(
                SubagentConfig::new(2, 1)
                    .expect("valid subagent config")
                    .with_model_turn_bounds(1, Some(80))
                    .expect("valid bounds"),
            ),
            workspace_tool_limits: None,
            workspace_writable: true,
            host_path_policy: merry::paths::HostPathPolicy::new(),
        },
        CodingPermissionPolicy::host_decision_only(Arc::new(source)),
        PermissionReviewRules::default(),
        None,
        None,
    )
    .expect("runtime builds")
    .into_runtime();

    let reviewer_task = tokio::spawn(async move {
        let req = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for child permission request")
            .expect("child permission request must reach host channel");
        let actor = req.actor().clone();
        let view = PermissionReviewView::from_request(&req, 1);
        let lines = permission_review_lines(&req);
        req.approve("allowed in test").expect("approve succeeds");
        (actor, view.actor_label, lines)
    });

    let result = merry::runtime::RuntimeAgent::new(
        runtime,
        merry::runtime::AgentConfig::from_loop_config(
            AgentLoopConfig::new(4).expect("valid loop config"),
        ),
    )
    .run_turn(merry::runtime::TurnRequest::new(
        StepInput::user_text("Delegate network check.").expect("valid input"),
        StepContext::default(),
    ))
    .await
    .expect("agent loop completes");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);

    let (actor, actor_label, lines) = reviewer_task.await.expect("reviewer task completes");
    match actor {
        PermissionActor::Subagent {
            display_name, role, ..
        } => {
            assert_eq!(display_name.as_deref(), Some("fetcher"));
            assert_eq!(role.as_deref(), Some("coder"));
        }
        PermissionActor::MainAgent => panic!("expected Subagent permission actor, got MainAgent"),
    }
    let label = actor_label.expect("subagent actor_label must be present");
    assert!(label.contains("fetcher"), "{label}");
    assert!(label.contains("[coder]"), "{label}");
    assert!(
        lines.iter().any(|line| line.starts_with("Actor:")),
        "headless prompt should display Actor line: {lines:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn subagent_inherits_parent_session_review_guidance_for_ai_reviewer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("mkdir workspace");

    let primary_provider = ScriptedProvider::new(vec![
        // 1. Parent makes a permissioned network request.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::tool_call(ModelToolCall::new(
                    ModelToolCallId::new("call-parent-perm").expect("valid call id"),
                    ToolName::new("request_permissions").expect("valid tool name"),
                    ToolArguments::try_from(serde_json::json!({
                        "reason": "fetch docs",
                        "requested": {"network": true},
                        "for_action": {"command": "echo parent-fetch", "cwd": "."}
                    }))
                    .expect("valid perm args"),
                ))],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        // 2. Parent spawns a child subagent.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::tool_call(ModelToolCall::new(
                    ModelToolCallId::new("call-parent-spawn").expect("valid call id"),
                    ToolName::new("spawn_subagents").expect("valid tool name"),
                    ToolArguments::try_from(Value::Object(Map::from_iter([
                        (
                            "tasks".to_owned(),
                            Value::Array(vec![Value::Object(Map::from_iter([
                                (
                                    "task".to_owned(),
                                    Value::String("Run child network fetch.".to_owned()),
                                ),
                                ("name".to_owned(), Value::String("child-fetcher".to_owned())),
                                ("role".to_owned(), Value::String("coder".to_owned())),
                            ]))]),
                        ),
                        ("wait".to_owned(), Value::String("all".to_owned())),
                    ])))
                    .expect("valid spawn args"),
                ))],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        // 3. Child requests network permission (different command, reviewed by AI reviewer).
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::tool_call(ModelToolCall::new(
                    ModelToolCallId::new("call-child-perm-2").expect("valid call id"),
                    ToolName::new("request_permissions").expect("valid tool name"),
                    ToolArguments::try_from(serde_json::json!({
                        "reason": "fetch child docs",
                        "requested": {"network": true},
                        "for_action": {"command": "echo child-fetch", "cwd": "."}
                    }))
                    .expect("valid perm args"),
                ))],
                FinishReason::ToolCalls,
                None,
            ),
        })],
        // 4. Child finishes.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("child done")],
                FinishReason::Stop,
                None,
            ),
        })],
        // 5. Parent finishes.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("parent done")],
                FinishReason::Stop,
                None,
            ),
        })],
    ]);

    let review_provider = ScriptedProvider::new(vec![
        // First AI review (parent): denies so human approves with a session guidance note.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text(
                    r#"{"schema_version":"permission_review.v1","decision":"deny","risk":"high","user_authorization":"unknown","rationale":"Escalate to human once."}"#,
                )],
                FinishReason::Stop,
                None,
            ),
        })],
        // Second AI review (child subagent): approves after receiving parent's user guidance note.
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text(
                    r#"{"schema_version":"permission_review.v1","decision":"approve","risk":"low","user_authorization":"high","rationale":"Parent user guidance authorizes docs fetches."}"#,
                )],
                FinishReason::Stop,
                None,
            ),
        })],
    ]);

    let (source, mut rx) = ChannelPermissionAdmissionSource::channel(4);
    let runtime = build_headless_coding_with_policy_composition(
        HeadlessCodingRuntimeInput {
            session_id: "coding-child-guidance-inherit",
            root: &workspace,
            provider: Arc::new(primary_provider),
            model: model_name(),
            process_backend: test_process_backend(),
            extra_tools: Vec::new(),
            automatic_compaction: merry::CompactionConfig::disabled(),
            history_retention: merry::HistoryRetention::default(),
            retry_policy: Some(merry::providers::ModelRetryPolicy::disabled()),
            context_compaction: None,
            approval_review: Some(
                RuntimeRoleProviderConfig::new(
                    merry::coding::RuntimeModelRole::ApprovalReview,
                    Arc::new(review_provider.clone()),
                    model_name(),
                )
                .expect("valid role config"),
            ),
            context_window_tokens: None,
            catalog_context_window: None,
            skill_roots: Vec::new(),
            skill_catalog: None,
            global_instructions: Some(
                merry::coding::GlobalInstructions::single(
                    "AGENTS.md",
                    "Approval reviewer must never see global sentinel.",
                )
                .expect("valid global instructions"),
            ),
            subagents: CodingSubagentsConfig::enabled(
                SubagentConfig::new(2, 1)
                    .expect("valid subagent config")
                    .with_model_turn_bounds(1, Some(80))
                    .expect("valid bounds"),
            ),
            workspace_tool_limits: None,
            workspace_writable: true,
            host_path_policy: merry::paths::HostPathPolicy::new(),
        },
        CodingPermissionPolicy::model_then_host_fallback(Arc::new(source)),
        PermissionReviewRules::default(),
        None,
        None,
    )
    .expect("runtime builds")
    .into_runtime();

    let reviewer_task = tokio::spawn(async move {
        let req = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for parent permission request")
            .expect("parent request arrived");
        req.approve_with_scope_and_note(
            ApprovalScope::Once,
            "approved by human with note",
            Some("Parent note: allow docs fetches for subagents too".to_owned()),
        )
        .expect("approve with note");
    });

    let result = merry::runtime::RuntimeAgent::new(
        runtime,
        merry::runtime::AgentConfig::from_loop_config(
            AgentLoopConfig::new(6).expect("valid loop config"),
        ),
    )
    .run_turn(merry::runtime::TurnRequest::new(
        StepInput::user_text("Fetch docs and delegate.").expect("valid input"),
        StepContext::default(),
    ))
    .await
    .expect("agent loop completes");
    assert_eq!(result.status(), &AgentLoopStatus::Completed);
    reviewer_task.await.expect("reviewer task completes");

    let recorded = review_provider.recorded_requests();
    assert_eq!(recorded.len(), 2, "expected parent + child AI reviews");
    let child_harness_msg = recorded[1]
        .messages()
        .get(1)
        .expect("child review must include dynamic harness system message")
        .content()
        .as_text();
    assert!(
        child_harness_msg.contains(">>> HARNESS USER REVIEW GUIDANCE START"),
        "child AI reviewer must inherit HARNESS USER REVIEW GUIDANCE: {child_harness_msg}"
    );
    assert!(
        child_harness_msg.contains("Parent note: allow docs fetches for subagents too"),
        "child AI reviewer must see parent's user guidance note: {child_harness_msg}"
    );
    for review_request in &recorded {
        let all_text = review_request
            .messages()
            .iter()
            .map(|msg| msg.content().as_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !all_text.contains("Approval reviewer must never see global sentinel.")
                && !all_text.contains("merry_global_instructions"),
            "approval_review requests must never include global instructions: {all_text}"
        );
    }
}
