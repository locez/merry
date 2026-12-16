use super::*;
use crate::{
    FINAL_OUTPUT_TOOL_NAME, FinalOutputContract, SendSubagentMessageOutcome,
    StructuredOutputConfig, StructuredOutputMode, SubagentMessageDelivery, SubagentToolStatusView,
    subagent::completion_notification_text,
};
use schemars::Schema;
use serde_json::json;
use tokio::sync::Notify;

pub(super) fn verdict_schema() -> ToolInputSchema {
    let schema = Schema::try_from(json!({
        "type": "object",
        "properties": {
            "verdict": { "type": "string", "description": "Final verdict string." },
            "count": { "type": "integer", "description": "Verified item count." }
        },
        "required": ["verdict", "count"],
        "additionalProperties": false
    }))
    .expect("valid JSON schema");
    ToolInputSchema::new(schema).expect("valid tool input schema")
}

pub(super) fn verdict_contract() -> FinalOutputContract {
    FinalOutputContract::new(verdict_schema()).expect("valid final output contract")
}

pub(super) fn fo_factory(
    provider: Arc<dyn ModelProvider>,
    with_tool: bool,
) -> Arc<dyn ChildAgentFactory> {
    let f = ProviderChildFactory::new(provider);
    Arc::new(if with_tool {
        f.with_noop_tool("inspect_item")
    } else {
        f
    })
}

#[tokio::test(flavor = "current_thread")]
async fn final_output_contract_succeeds_with_pure_json_and_truncates_oversized_notification() {
    let expected = json!({"verdict": "approved", "count": 3});
    let provider = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(
        tool_call_event("fo-1", FINAL_OUTPUT_TOOL_NAME, expected.clone()),
    )]]));
    let manager = SubagentManager::new(
        SessionId::new("fo-pure-json-parent").expect("session"),
        SubagentConfig::default(),
        fo_factory(provider, true),
    );

    let task = SubagentTaskSpec::new("Produce structured verdict.", None)
        .expect("task")
        .with_final_output_contract(Some(verdict_contract()));
    let (agent_id, status) = spawn_and_wait_one(&manager, task).await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    let result = status.result.as_ref().expect("result must be present");
    assert!(result.conclusion.is_empty());
    assert_eq!(result.structured_output.as_ref(), Some(&expected));
    assert!(status.raw_output_bytes > 0);

    let tool_view = SubagentToolStatusView::from(status.clone());
    assert_eq!(tool_view.conclusion, None);
    assert_eq!(tool_view.structured_output.as_ref(), Some(&expected));

    let notification = completion_notification_text(std::slice::from_ref(&status));
    assert!(!notification.contains("conclusion:\n"));
    assert!(notification.contains("structured_output:\n{\"count\":3,\"verdict\":\"approved\"}\n"));

    let mut oversized = status.clone();
    oversized.result = Some(crate::SubagentResultView {
        conclusion: String::new(),
        structured_output: Some(json!({"verdict": "中".repeat(4000), "count": 9})),
    });
    let truncated_note = completion_notification_text(&[oversized]);
    assert!(truncated_note.contains("structured_output:\n"));
    assert!(truncated_note.contains(&format!(
        "...[truncated; call wait_subagents(agent_ids=[\"{}\"]) to read full output]",
        agent_id.as_str()
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn final_output_contract_retries_invalid_arguments_and_succeeds() {
    let valid = json!({"verdict": "fixed", "count": 2});
    let provider = Arc::new(FakeModelProvider::new_turns(vec![
        vec![Ok(tool_call_event(
            "fo-bad-missing",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"verdict": "missing-count"}),
        ))],
        vec![Ok(tool_call_event(
            "fo-bad-type",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"verdict": "wrong-type", "count": "two"}),
        ))],
        vec![Ok(tool_call_event(
            "fo-good",
            FINAL_OUTPUT_TOOL_NAME,
            valid.clone(),
        ))],
    ]));
    let manager = SubagentManager::new(
        SessionId::new("fo-retry-parent").expect("session"),
        SubagentConfig::default(),
        fo_factory(provider.clone(), true),
    );

    let task = SubagentTaskSpec::new("Validate and return verdict.", None)
        .expect("task")
        .with_final_output_contract(Some(verdict_contract()));
    let (_, status) = spawn_and_wait_one(&manager, task).await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    assert_eq!(provider.recorded_requests().len(), 3);
    assert_eq!(status.result.and_then(|r| r.structured_output), Some(valid));
}

#[tokio::test(flavor = "current_thread")]
async fn final_output_contract_rejects_invalid_native_mode_with_tools_fail_closed() {
    let provider = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(text_event(
        "should not execute",
    ))]]));
    let manager = SubagentManager::new(
        SessionId::new("fo-native-invalid-parent").expect("session"),
        SubagentConfig::default(),
        fo_factory(provider.clone(), true),
    );
    let native_contract = FinalOutputContract::with_config(
        verdict_schema(),
        StructuredOutputConfig::new().with_mode(StructuredOutputMode::NativeSchema),
    )
    .expect("native contract builds");

    let task = SubagentTaskSpec::new("Invalid native mode with tools.", None)
        .expect("task")
        .with_final_output_contract(Some(native_contract));
    let (_, status) = spawn_and_wait_one(&manager, task).await;

    assert_eq!(status.status, SubagentStatusLabel::Failed);
    assert_eq!(
        status.diagnostics.as_ref().map(|d| d.code()),
        Some("subagent_stream_start_error")
    );
    assert!(provider.recorded_requests().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn steer_intercepts_premature_final_output_and_recomputes() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Arc::new(GatedStepProvider::new(vec![
        GatedStep::Gated {
            entered: Some(Arc::clone(&entered)),
            release: Arc::clone(&release),
            events: vec![Ok(tool_call_event(
                "fo-premature",
                FINAL_OUTPUT_TOOL_NAME,
                json!({"verdict": "draft", "count": 1}),
            ))],
        },
        GatedStep::Events(vec![Ok(tool_call_event(
            "fo-revised",
            FINAL_OUTPUT_TOOL_NAME,
            json!({"verdict": "revised", "count": 2}),
        ))]),
    ]));
    let manager = SubagentManager::new(
        SessionId::new("fo-steer-parent").expect("session"),
        SubagentConfig::default(),
        fo_factory(provider.clone(), true),
    );

    let agent_id = manager
        .spawn(
            vec![
                SubagentTaskSpec::new("Draft a structured verdict.", None)
                    .expect("task")
                    .with_final_output_contract(Some(verdict_contract())),
            ],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("spawn succeeds")
        .spawned[0]
        .agent_id
        .clone();

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("turn 1 entered");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let is_active = {
                let state = manager.inner.state.lock().await;
                matches!(
                    state.agents.get(&agent_id).map(|a| &a.run_state),
                    Some(crate::subagent::manager::ChildRunState::Active(_))
                )
            };
            if is_active {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("child run mounted");

    let steered = manager
        .send_message_with_options(
            &agent_id,
            "Change verdict to revised with count 2.".to_owned(),
            SendSubagentMessageOptions {
                delivery: SubagentMessageDelivery::Steer,
                extra_model_turns: None,
            },
        )
        .await
        .expect("steer delivered");
    assert_eq!(steered.outcome, SendSubagentMessageOutcome::Accepted);
    release.notify_one();

    let waited = manager
        .wait(
            std::slice::from_ref(&agent_id),
            WaitMode::All,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("wait finishes");
    assert_eq!(waited.agents[0].status, SubagentStatusLabel::Completed);
    assert_eq!(
        waited.agents[0]
            .result
            .as_ref()
            .and_then(|r| r.structured_output.as_ref()),
        Some(&json!({"verdict": "revised", "count": 2}))
    );
    assert_eq!(provider.recorded_requests().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn unbounded_default_subagent_runs_multi_turn_loop_without_turn_cap() {
    let total_turns = crate::DEFAULT_AGENT_LOOP_MAX_MODEL_TURNS + 2;
    let mut turns: Vec<Vec<Result<ModelEvent, ModelError>>> = (1..total_turns)
        .map(|i| {
            vec![Ok(tool_call_event(
                &format!("step-{i}"),
                "inspect_item",
                json!({}),
            ))]
        })
        .collect();
    turns.push(vec![Ok(text_event("completed beyond 128 turns"))]);
    let provider = Arc::new(FakeModelProvider::new_turns(turns));
    let manager = SubagentManager::new(
        SessionId::new("unbounded-turns-parent").expect("session"),
        SubagentConfig::default(),
        fo_factory(provider.clone(), true),
    );

    let (_, status) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Run >128-turn investigation.", None).expect("task"),
    )
    .await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    assert_eq!(status.turns_used as usize, total_turns);
    assert_eq!(provider.recorded_requests().len(), total_turns);
    assert_eq!(
        status.result.as_ref().map(|r| r.conclusion.as_str()),
        Some("completed beyond 128 turns")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn native_schema_final_output_succeeds_for_toolless_child_without_duplicating_conclusion() {
    let expected = json!({"verdict": "native-ok", "count": 7});
    let provider = Arc::new(FakeModelProvider::new_turns(vec![vec![Ok(text_event(
        r#"{"verdict":"native-ok","count":7}"#,
    ))]]));
    let manager = SubagentManager::new(
        SessionId::new("fo-native-ok-parent").expect("session"),
        SubagentConfig::default(),
        fo_factory(provider, false),
    );
    let native_contract = FinalOutputContract::with_config(
        verdict_schema(),
        StructuredOutputConfig::new().with_mode(StructuredOutputMode::NativeSchema),
    )
    .expect("native contract builds");

    let (_, status) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Return native structured JSON.", None)
            .expect("task")
            .with_final_output_contract(Some(native_contract)),
    )
    .await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    let result = status.result.as_ref().expect("result present");
    assert!(result.conclusion.is_empty());
    assert_eq!(result.structured_output.as_ref(), Some(&expected));
    assert!(status.raw_output_bytes > 0);

    let tool_view = SubagentToolStatusView::from(status.clone());
    assert_eq!(tool_view.conclusion, None);
    assert_eq!(tool_view.structured_output.as_ref(), Some(&expected));

    let note = completion_notification_text(std::slice::from_ref(&status));
    assert!(!note.contains("conclusion:\n"));
    assert!(note.contains("structured_output:\n{\"count\":7,\"verdict\":\"native-ok\"}\n"));
}
