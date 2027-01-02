use super::*;
use crate::testing::{ScriptedProvider, process_tool_call};
use merry::events::{AgentRunState, RuntimeEvent, UserMessageInput};
use merry::process::{
    ProcessActionIntent, ProcessExitStatus, ProcessRunner, ProcessRunnerContext,
    ProcessRunnerFuture, ProcessRunnerOutput,
};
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
        text_completed_step("steered answer"),
    ]));
    let mut session = start_configured_tui_session(
        &workspace_root,
        &state_dir,
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        TuiProcessConfig::from_runner(Arc::new(GatedRunner {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        })),
        |cfg| {
            cfg.with_permission_mode(PermissionMode::AlwaysApprove)
                .without_durable_memory()
        },
        &TuiPreferences::default(),
    )
    .await;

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
            AgentRunMessage::Event(RuntimeEvent::AgentRunStateChanged {
                state: AgentRunState::WaitingForInput,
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

#[tokio::test]
async fn virtual_terminal_streaming_shows_esc_stop_and_single_ctrl_c_cancels_without_exiting() {
    use super::subagent_fractal::{VirtualScreen, wait_vt_predicate};
    use crate::{
        coding::{AutoFallback, PermissionMode},
        config::TuiUiConfig,
        testing::model_name,
        tui::{
            LaunchMode, run_with_config,
            terminal::TerminalSession,
            virtual_terminal::{VirtualOutputSink, VirtualTerminalConfig},
        },
    };
    use futures_util::stream::{self, StreamExt};
    use merry::{
        events::ProviderName,
        providers::{
            ModelCapabilities, ModelEventStream, ModelProviderFuture, ModelRequest,
            ModelRetryPolicy, ModelStreamContext,
        },
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    struct StreamingThenNextTurnProvider {
        name: ProviderName,
        capabilities: ModelCapabilities,
        streaming_turns: AtomicUsize,
        next_turns: AtomicUsize,
    }

    impl ModelProvider for StreamingThenNextTurnProvider {
        fn name(&self) -> &ProviderName {
            &self.name
        }

        fn capabilities(&self) -> &ModelCapabilities {
            &self.capabilities
        }

        fn stream_model<'a>(
            &'a self,
            request: ModelRequest,
            _context: ModelStreamContext,
        ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
            let has_msg = |needle: &str| {
                request
                    .messages()
                    .iter()
                    .any(|msg| msg.content().as_text().contains(needle))
            };
            let is_coding_turn = has_msg("<merry_coding_policy>");
            let is_next_turn = is_coding_turn && has_msg("next turn after stop");
            let is_streaming_turn =
                is_coding_turn && !is_next_turn && has_msg("start streaming turn");
            if is_streaming_turn {
                self.streaming_turns.fetch_add(1, Ordering::SeqCst);
            } else if is_next_turn {
                self.next_turns.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async move {
                if is_streaming_turn {
                    let head = stream::iter(vec![
                        Ok(ModelEvent::Started),
                        Ok(ModelEvent::OutputTextDelta {
                            delta: "streaming partial response ".to_owned(),
                        }),
                    ]);
                    Ok(Box::pin(head.chain(stream::pending())) as ModelEventStream)
                } else if is_next_turn {
                    Ok(Box::pin(stream::iter(text_completed_step(
                        "recovered next turn reply",
                    ))) as ModelEventStream)
                } else {
                    Ok(Box::pin(stream::iter(text_completed_step("session-topic")))
                        as ModelEventStream)
                }
            })
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    let memory_dir = temp.path().join("memory");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let provider = Arc::new(StreamingThenNextTurnProvider {
        name: ProviderName::new("streaming-stop-provider").expect("provider name"),
        capabilities: ModelCapabilities::new(true, true, false, true, None, None)
            .expect("capabilities"),
        streaming_turns: AtomicUsize::new(0),
        next_turns: AtomicUsize::new(0),
    });
    let provider_cfg = TuiProviderConfig::from_provider(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        model_name(),
    )
    .with_alias("streamstop")
    .expect("alias")
    .with_retry_policy(ModelRetryPolicy::default());
    let config = TuiConfig::new(&workspace_root, &state_dir, provider_cfg)
        .with_memory_dir(&memory_dir)
        .with_workspace_writable(true)
        .with_mcp_servers(Vec::new())
        .with_ui(TuiUiConfig::default())
        .with_launch_mode(LaunchMode::New)
        .with_permission_mode(PermissionMode::AlwaysApprove)
        .with_auto_fallback(AutoFallback::Deny)
        .with_skip_workspace_trust(true);

    let screen = Arc::new(Mutex::new(VirtualScreen::new(80, 24)));
    let raw_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
    let flushed = Arc::new(Notify::new());
    let screen_cb = Arc::clone(&screen);
    let raw_cb = Arc::clone(&raw_bytes);
    let flushed_cb = Arc::clone(&flushed);
    let sink = VirtualOutputSink::from_callback(move |chunk| {
        raw_cb.lock().expect("raw lock").extend_from_slice(&chunk);
        screen_cb.lock().expect("screen lock").feed(&chunk);
        flushed_cb.notify_waiters();
    });

    let (mut terminal, handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), sink)
            .expect("enter virtual terminal");
    let run_task = tokio::spawn(async move {
        let result = run_with_config(&mut terminal, config).await;
        drop(terminal);
        result
    });

    // Wait for initial idle render, then submit Turn 1 which streams indefinitely.
    wait_vt_predicate(&screen, &flushed, "initial idle screen", |s| {
        s.text().contains("Ready") && s.text().contains("[commands]")
    })
    .await;
    handle
        .send_input(b"start streaming turn\r".to_vec())
        .expect("submit turn 1");

    // Verify active streaming renders the partial reply, Responding…, and [Esc stop] on 80x24.
    wait_vt_predicate(
        &screen,
        &flushed,
        "active streaming screen with Responding… and [Esc stop]",
        |s| {
            let text = s.text();
            text.contains("streaming partial response")
                && text.contains("Responding…")
                && text.contains("[Esc stop]")
        },
    )
    .await;

    // Send a single raw Ctrl+C plus a Kitty Ctrl+C Repeat sequence; Turn 1 must cancel
    // cooperatively and return to Ready without exiting the TUI.
    handle
        .send_input(b"\x03\x1b[99;5:2u".to_vec())
        .expect("send ctrl+c and repeat");

    wait_vt_predicate(
        &screen,
        &flushed,
        "cooperative stop feedback and return to Ready",
        |s| {
            let text = s.text();
            text.contains("⊘ Stopped") && text.contains("Ready") && !text.contains("[Esc stop]")
        },
    )
    .await;

    // Trailing Ctrl+C Repeat events arriving after returning to idle must not arm or confirm quit.
    handle
        .send_input(b"\x1b[99;5:2u\x1b[99;5:2u".to_vec())
        .expect("send post-idle repeats");
    assert!(
        !run_task.is_finished(),
        "single Ctrl+C during streaming must not exit the TUI"
    );

    // Send Turn 2 to prove the TUI stayed alive and ready for the next turn.
    handle
        .send_input(b"next turn after stop\r".to_vec())
        .expect("submit turn 2");
    wait_vt_predicate(
        &screen,
        &flushed,
        "next turn completed after cooperative stop",
        |s| {
            let text = s.text();
            text.contains("recovered next turn reply") && text.contains("Ready")
        },
    )
    .await;
    assert_eq!(provider.streaming_turns.load(Ordering::SeqCst), 1);
    assert_eq!(provider.next_turns.load(Ordering::SeqCst), 1);

    handle.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(5), run_task)
        .await
        .expect("TUI shutdown must not hang")
        .expect("TUI task join")
        .expect("TUI clean exit");

    let raw = String::from_utf8_lossy(&raw_bytes.lock().expect("raw lock")).into_owned();
    assert!(raw.contains("\x1b]7501;state=working:app=merry\x1b\\"));
    assert!(raw.contains("\x1b]7501;state=done:app=merry\x1b\\"));
}
