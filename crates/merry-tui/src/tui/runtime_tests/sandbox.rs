use super::*;
use crate::testing::{ScriptedProvider, process_tool_call};
use merry::events::{AgentRunState, RuntimeEvent, UserMessageInput};
use merry::process::{ProcessBackend, ProcessBackendMode, ProcessBackendOptions};
use merry::runtime::{AgentControl, AgentEventStream, AgentInput, AgentRunMessage};
use merry::{AgentProcessExecutionUpdate, AgentSettingsUpdate};

async fn run_turn_to_completion(input: &AgentInput, stream: &mut AgentEventStream, prompt: &str) {
    input
        .submit_message(
            UserMessageInput::text_only(prompt).expect("prompt"),
            None,
            merry::InputDelivery::AfterTurn,
        )
        .await
        .expect("submit");
    let mut saw_tool_finished = false;
    while let Some(message) = stream.next_message().await.expect("stream yield") {
        match message {
            AgentRunMessage::Event(RuntimeEvent::ToolCallFinished { .. }) => {
                saw_tool_finished = true;
            }
            AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
            }) if saw_tool_finished => {
                break;
            }
            _ => {}
        }
    }
    assert!(
        saw_tool_finished,
        "turn `{prompt}` must execute its tool call"
    );
}

async fn switch_process_mode(
    live_backend: &LiveProcessBackend,
    workspace: &std::path::Path,
    control: &AgentControl,
    mode: ProcessBackendMode,
) {
    let next_session = live_backend
        .replace(workspace, mode, ProcessBackendOptions::new())
        .expect("replace process backend mode");
    control
        .update_settings(AgentSettingsUpdate::default().with_process_execution(
            AgentProcessExecutionUpdate::new(
                next_session.admission(),
                next_session.runner(),
                next_session.permissioned_factory(),
            ),
        ))
        .await
        .expect("live process mode switch should apply");
}

#[tokio::test]
async fn live_sandbox_update_switches_between_workspace_and_host_without_restart() {
    let home_parent = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_dir() && !path.starts_with("/tmp") && !path.starts_with("/var/tmp"))
        .or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .filter(|path| {
                    path.is_dir() && !path.starts_with("/tmp") && !path.starts_with("/var/tmp")
                })
        })
        .expect("writable fixture parent outside /tmp");
    let fixture = tempfile::tempdir_in(home_parent).expect("fixture dir outside /tmp");
    let workspace = fixture.path().join("workspace");
    let sessions = fixture.path().join("sessions");
    let outside_file = fixture.path().join("outside-sandbox.txt");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&sessions).expect("sessions dir");

    let write_confined = format!("printf 'confined' > '{}'", outside_file.display());
    let write_host = format!("printf 'from-host' > '{}'", outside_file.display());
    let write_reconfined = format!("printf 'reconfined' > '{}'", outside_file.display());

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![Ok(process_tool_call(
            "call-1",
            &[&write_confined],
            Some("."),
        )
        .expect("turn 1 tool call"))],
        text_completed_step("turn 1 done"),
        vec![Ok(
            process_tool_call("call-2", &[&write_host], Some(".")).expect("turn 2 tool call")
        )],
        text_completed_step("turn 2 done"),
        vec![Ok(process_tool_call(
            "call-3",
            &[&write_reconfined],
            Some("."),
        )
        .expect("turn 3 tool call"))],
        text_completed_step("turn 3 done"),
    ]));

    let live_backend = Arc::new(
        LiveProcessBackend::new(
            &workspace,
            ProcessBackendMode::Isolated,
            ProcessBackendOptions::new(),
        )
        .expect("live isolated backend"),
    );
    let (permission_source, _permission_requests) = ChannelPermissionAdmissionSource::channel(8);
    let (
        _,
        _,
        _session,
        CodingSessionRun {
            mut stream,
            input,
            control,
            ..
        },
    ) = open_test_coding_session(
        &workspace,
        &sessions,
        "live-sandbox-toggle-session",
        provider,
        Arc::clone(&live_backend) as Arc<dyn ProcessBackend>,
        Arc::new(permission_source),
    )
    .await;

    // Turn 1: sandboxed — write outside workspace must be blocked.
    run_turn_to_completion(&input, &mut stream, "turn 1").await;
    assert!(
        !outside_file.exists(),
        "sandboxed workspace mode must block writes outside workspace"
    );

    // Hot-swap to Host mode without exiting or resuming the session.
    switch_process_mode(
        &live_backend,
        &workspace,
        &control,
        ProcessBackendMode::Host,
    )
    .await;

    // Turn 2: host mode — write outside workspace now succeeds in the same session.
    run_turn_to_completion(&input, &mut stream, "turn 2").await;
    assert_eq!(
        std::fs::read_to_string(&outside_file).expect("host mode should write outside file"),
        "from-host"
    );

    // Hot-swap back to Workspace sandbox without exiting.
    switch_process_mode(
        &live_backend,
        &workspace,
        &control,
        ProcessBackendMode::Isolated,
    )
    .await;

    // Turn 3: sandboxed again — overwrite outside workspace must be blocked again.
    run_turn_to_completion(&input, &mut stream, "turn 3").await;
    assert_eq!(
        std::fs::read_to_string(&outside_file).expect("outside file should remain unchanged"),
        "from-host"
    );

    control.close().await.expect("close session");
}
