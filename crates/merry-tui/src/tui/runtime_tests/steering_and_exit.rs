use super::*;
use crate::testing::{ScriptedProvider, model_name, process_tool_call};
use crate::tui::{
    config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
    preferences::TuiPreferences,
    session_list::TuiSessionStore,
    session_picker::SessionPickerSelection,
};
use merry::events::{InteractiveRunState, RuntimeEvent, UserMessageInput};
use merry::process::{
    ProcessActionIntent, ProcessExitStatus, ProcessRunner, ProcessRunnerContext,
    ProcessRunnerFuture, ProcessRunnerOutput,
};
use merry::providers::{FinishReason, ModelEvent, ModelOutput, ModelResponse};
use merry::runtime::AgentRunMessage;
use tokio::sync::Notify;

struct GatedRunner {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl ProcessRunner for GatedRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        _context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Ok(ProcessRunnerOutput::new(
                &intent,
                ProcessExitStatus::Exited(0),
                "gated-ok\n".to_owned(),
                false,
                String::new(),
                false,
            )
            .expect("valid output"))
        })
    }
}

#[tokio::test]
async fn tui_submit_message_steers_at_next_boundary_and_save_on_exit_closes_trajectory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![Ok(process_tool_call(
            "tui-steer-call",
            &["echo", "hi"],
            Some("."),
        )
        .expect("tool call"))],
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(
                vec![ModelOutput::text("steered answer")],
                FinishReason::Stop,
                None,
            ),
        })],
    ]));
    let provider_cfg = TuiProviderConfig::from_provider(provider.clone(), model_name());
    let config = TuiConfig::new(&workspace_root, &state_dir, provider_cfg)
        .with_process(TuiProcessConfig::from_runner(Arc::new(GatedRunner {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        })))
        .with_permission_mode(PermissionMode::AlwaysApprove)
        .without_durable_memory();
    let session_store = TuiSessionStore::new(state_dir.join("sessions"));
    let mut session = start_tui_runtime_session_with_config(
        &config,
        session_store,
        SessionPickerSelection::New,
        &TuiPreferences::default(),
    )
    .await
    .map_err(|_| "start failed")
    .expect("TUI session starts");

    let trajectory = session.session.trajectory_handle();
    assert!(
        !trajectory
            .trajectory_snapshot()
            .await
            .expect("snapshot")
            .is_closed(),
        "trajectory must be open while session is active"
    );

    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    entered_wait.as_mut().enable();

    session
        .submit_message(
            UserMessageInput::text_only("initial request").expect("msg"),
            "initial request",
        )
        .await
        .expect("initial submit");

    tokio::time::timeout(std::time::Duration::from_secs(2), entered_wait)
        .await
        .expect("process tool entered");

    // Submit while the tool wave is running — must steer at `NextBoundary` into step 2.
    session
        .submit_message(
            UserMessageInput::text_only("MID_WAVE_STEER").expect("steer"),
            "MID_WAVE_STEER",
        )
        .await
        .expect("steer submit");
    release.notify_one();

    // Drain until turn settles back to WaitingForInput.
    let mut saw_steered_reply = false;
    while let Some(msg) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        session.stream.next_message(),
    )
    .await
    .expect("stream must not hang")
    .expect("healthy stream")
    {
        match msg {
            AgentRunMessage::Event(RuntimeEvent::AssistantMessage { text, .. })
                if text.contains("steered answer") =>
            {
                saw_steered_reply = true;
            }
            AgentRunMessage::Event(RuntimeEvent::InteractiveRunStateChanged {
                state: InteractiveRunState::WaitingForInput,
            }) if saw_steered_reply => {
                break;
            }
            _ => {}
        }
    }
    assert!(saw_steered_reply, "must complete with steered answer");

    let recorded = provider.recorded_requests();
    assert_eq!(
        recorded.len(),
        2,
        "mid-wave submit must inject at NextBoundary into step 2 instead of starting a 3rd turn"
    );
    assert!(
        recorded[1]
            .messages()
            .iter()
            .any(|m| m.content().as_text().contains("MID_WAVE_STEER")),
        "step 2 request must contain MID_WAVE_STEER"
    );

    // Close run and call `save_on_exit` -> trajectory must close immediately.
    session.control.close().await.expect("close control");
    session
        .stream
        .wait_until_closed()
        .await
        .expect("wait closed");
    session.save_on_exit().await.expect("save_on_exit succeeds");
    assert!(
        trajectory
            .trajectory_snapshot()
            .await
            .expect("snapshot after exit")
            .is_closed(),
        "save_on_exit must close the underlying agent and trajectory"
    );
}
