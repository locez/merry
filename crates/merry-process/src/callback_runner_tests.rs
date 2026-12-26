use super::*;
use merry_core::ToolCallId;
use merry_runtime::{
    BackgroundReadQuery, BackgroundReadRange, BackgroundReadStream, ProcessEnvPolicy,
    ProcessOutputChunk,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn test_intent(argv: &[&str]) -> ProcessActionIntent {
    ProcessActionIntent::new(
        argv.iter().map(|item| (*item).to_owned()).collect(),
        None,
        ProcessEnvPolicy::empty(),
        None,
        64,
        64,
    )
    .expect("valid test process intent")
}

fn read_query(
    stream: BackgroundReadStream,
    range: BackgroundReadRange,
    max_bytes: usize,
    wait_timeout: Duration,
    wait_for_exit: bool,
) -> BackgroundReadQuery {
    BackgroundReadQuery {
        stream,
        range,
        max_bytes,
        wait_timeout,
        wait_for_exit,
        coalesce_window: Duration::ZERO,
    }
}

async fn spawn_retained_callback_process(
    intent: ProcessActionIntent,
    ctx: ProcessRunnerContext,
) -> (
    CallbackProcessRunner,
    Arc<dyn BackgroundProcessControl>,
    BackgroundProcessId,
    Arc<Mutex<Vec<CallbackProcessResponder>>>,
    Arc<Mutex<Vec<String>>>,
) {
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let responders: Arc<Mutex<Vec<CallbackProcessResponder>>> = Arc::new(Mutex::new(Vec::new()));
    let responders_clone = Arc::clone(&responders);
    let executor = Arc::new(ScriptedExecutor::new(
        Arc::clone(&cancelled),
        move |_req, responder| {
            responder.emit_output(ToolOutputStream::Stdout, b"booting\n");
            responders_clone.lock().expect("responders").push(responder);
        },
    ));
    let runner = CallbackProcessRunner::new(executor);
    let output = runner
        .run(intent, ctx)
        .await
        .expect("process should hand off to background");
    let bg_id = output
        .background_process_id()
        .expect("background id assigned")
        .clone();
    let control = runner
        .background_control()
        .expect("runner provides background control");
    (runner, control, bg_id, responders, cancelled)
}

struct ScriptedExecutor {
    cancelled: Arc<Mutex<Vec<String>>>,
    on_start: Box<dyn Fn(CallbackProcessRequest, CallbackProcessResponder) + Send + Sync>,
}

impl ScriptedExecutor {
    fn new(
        cancelled: Arc<Mutex<Vec<String>>>,
        on_start: impl Fn(CallbackProcessRequest, CallbackProcessResponder) + Send + Sync + 'static,
    ) -> Self {
        Self {
            cancelled,
            on_start: Box::new(on_start),
        }
    }
}

impl CallbackProcessExecutor for ScriptedExecutor {
    fn start(&self, request: CallbackProcessRequest, responder: CallbackProcessResponder) {
        (self.on_start)(request, responder);
    }

    fn cancel(&self, request_id: String) {
        self.cancelled
            .lock()
            .expect("cancelled lock")
            .push(request_id);
    }
}

#[tokio::test]
async fn live_output_streaming_and_bounded_capture_enforce_intent_limits() {
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(ScriptedExecutor::new(
        Arc::clone(&cancelled),
        |_req, responder| {
            responder.emit_output(ToolOutputStream::Stdout, b"hello ");
            responder.emit_output(ToolOutputStream::Stdout, &[b'x'; 80]);
            responder.emit_output(ToolOutputStream::Stderr, b"warn");
            responder.complete(CallbackProcessOutput {
                status: CallbackProcessTerminalStatus::Exited { code: 0 },
                stdout: Vec::new(),
                stdout_truncated: false,
                stderr: Vec::new(),
                stderr_truncated: false,
            });
            // Late output emitted after completion must be ignored.
            responder.emit_output(ToolOutputStream::Stderr, b"-late");
        },
    ));
    let runner = CallbackProcessRunner::new(executor);
    let (tx, mut rx) = mpsc::channel::<ProcessOutputChunk>(8);
    let sink = ProcessOutputSink::new(ToolCallId::new("call-1").expect("call id"), tx);
    let ctx = ProcessRunnerContext::new(CancellationToken::new()).with_output_sink(sink);

    let output = runner
        .run(test_intent(&["echo", "hi"]), ctx)
        .await
        .expect("host command should succeed");

    assert_eq!(output.status(), ProcessExitStatus::Exited(0));
    assert_eq!(output.stdout_bytes(), 64);
    assert!(output.stdout_truncated());
    assert_eq!(output.stderr_text(), "warn");
    assert!(!output.stderr_truncated());
    let first_chunk = rx.try_recv().expect("live chunk emitted");
    assert_eq!(first_chunk.delta, "hello ");
    assert!(cancelled.lock().expect("cancelled").is_empty());
}

#[tokio::test]
async fn dropped_responder_fails_closed_without_hanging() {
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(ScriptedExecutor::new(cancelled, |_req, responder| {
        drop(responder);
    }));
    let runner = CallbackProcessRunner::new(executor);
    let result = runner
        .run(
            test_intent(&["broken"]),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await;

    assert!(
        matches!(result, Err(ProcessRunnerError::Infrastructure { ref message }) if message.contains("dropped responder")),
        "expected fail-closed infrastructure error, got {result:?}"
    );
}

#[tokio::test]
async fn foreground_cancellation_notifies_executor_and_returns_cancelled() {
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let held_responder: Arc<Mutex<Option<CallbackProcessResponder>>> = Arc::new(Mutex::new(None));
    let held_clone = Arc::clone(&held_responder);
    let executor = Arc::new(ScriptedExecutor::new(
        Arc::clone(&cancelled),
        move |_req, responder| {
            *held_clone.lock().expect("held") = Some(responder);
        },
    ));
    let runner = Arc::new(CallbackProcessRunner::new(executor));
    let token = CancellationToken::new();
    let run_token = token.clone();
    let runner_for_task = Arc::clone(&runner);
    let task = tokio::spawn(async move {
        runner_for_task
            .run(
                test_intent(&["sleep", "60"]),
                ProcessRunnerContext::new(run_token),
            )
            .await
    });

    tokio::task::yield_now().await;
    token.cancel();
    let result = task.await.expect("task join");
    assert_eq!(result, Err(ProcessRunnerError::Cancelled));
    assert_eq!(cancelled.lock().expect("cancelled").len(), 1);
}

#[tokio::test]
async fn dropping_in_flight_foreground_future_cancels_executor() {
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let held_responder: Arc<Mutex<Option<CallbackProcessResponder>>> = Arc::new(Mutex::new(None));
    let held_clone = Arc::clone(&held_responder);
    let executor = Arc::new(ScriptedExecutor::new(
        Arc::clone(&cancelled),
        move |_req, responder| {
            *held_clone.lock().expect("held") = Some(responder);
        },
    ));
    let runner = Arc::new(CallbackProcessRunner::new(executor));
    let runner_for_task = Arc::clone(&runner);
    let task = tokio::spawn(async move {
        let _ = runner_for_task
            .run(
                test_intent(&["sleep", "60"]),
                ProcessRunnerContext::new(CancellationToken::new()),
            )
            .await;
    });

    tokio::task::yield_now().await;
    task.abort();
    let _ = task.await;
    assert_eq!(
        cancelled.lock().expect("cancelled").len(),
        1,
        "dropping an in-flight foreground future must cancel the host process"
    );
}

#[tokio::test(start_paused = true)]
async fn foreground_timeout_retains_in_background_supervisor_with_list_read_stop_and_drop() {
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let responders: Arc<Mutex<Vec<CallbackProcessResponder>>> = Arc::new(Mutex::new(Vec::new()));
    let responders_clone = Arc::clone(&responders);
    let executor = Arc::new(ScriptedExecutor::new(
        Arc::clone(&cancelled),
        move |_req, responder| {
            responder.emit_output(ToolOutputStream::Stdout, b"booting\n");
            responders_clone.lock().expect("responders").push(responder);
        },
    ));
    let runner = CallbackProcessRunner::new(executor);
    let intent = test_intent(&["dev-server"])
        .with_timeout_secs(Some(2))
        .expect("valid timeout")
        .with_display_name(Some("dev server".to_owned()));

    let output = runner
        .run(intent, ProcessRunnerContext::new(CancellationToken::new()))
        .await
        .expect("timed-out command should hand off to background");

    assert_eq!(output.status(), ProcessExitStatus::Running);
    assert_eq!(output.wait_timed_out_secs(), Some(2));
    assert_eq!(output.stdout_text(), "booting\n");
    let bg_id = output
        .background_process_id()
        .expect("background id assigned")
        .clone();

    let control = runner
        .background_control()
        .expect("runner provides background control");
    let list = control.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].display_label(), "dev server");
    assert_eq!(list[0].state(), &BackgroundProcessState::Running { pid: 0 });

    // Additional output streamed after handoff is visible via `read_window`.
    responders.lock().expect("responders")[0].emit_output(ToolOutputStream::Stdout, b"ready\n");
    let read = control
        .read_window(
            &bg_id,
            read_query(
                BackgroundReadStream::Both,
                BackgroundReadRange::Tail,
                4096,
                Duration::ZERO,
                false,
            ),
            CancellationToken::new(),
        )
        .await
        .expect("read background process");
    assert_eq!(read.stdout.text, "booting\nready\n");
    assert_eq!(read.summary.stdout_bytes(), 14);

    // `stop` cancels via executor and marks Killed; late output after stop is ignored.
    let stop_first = control.stop(&bg_id).expect("stop background process");
    assert!(stop_first.changed());
    assert_eq!(
        stop_first.summary().state(),
        &BackgroundProcessState::Killed
    );
    assert_eq!(cancelled.lock().expect("cancelled").len(), 1);

    responders.lock().expect("responders")[0]
        .emit_output(ToolOutputStream::Stdout, b"after-stop\n");
    let read_after_stop = control
        .read_window(
            &bg_id,
            read_query(
                BackgroundReadStream::Both,
                BackgroundReadRange::Tail,
                4096,
                Duration::ZERO,
                false,
            ),
            CancellationToken::new(),
        )
        .await
        .expect("read after stop");
    assert_eq!(read_after_stop.stdout.text, "booting\nready\n");

    let stop_second = control.stop(&bg_id).expect("second stop is idempotent");
    assert!(!stop_second.changed());
    assert_eq!(cancelled.lock().expect("cancelled").len(), 1);

    // Start a second explicit background task and verify dropping supervisor cancels it.
    let bg_intent = test_intent(&["watcher"]).with_background(true);
    let bg_output = runner
        .run(
            bg_intent,
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("explicit background retains");
    assert_eq!(bg_output.status(), ProcessExitStatus::Running);
    assert_eq!(bg_output.wait_timed_out_secs(), None);

    drop(control);
    drop(runner);
    assert_eq!(
        cancelled.lock().expect("cancelled").len(),
        2,
        "dropping supervisor must cancel remaining running host processes"
    );
}

#[test]
fn callback_runner_forwards_executor_extra_commands() {
    struct ExtraCommandsExecutor(Vec<String>);

    impl CallbackProcessExecutor for ExtraCommandsExecutor {
        fn start(&self, _request: CallbackProcessRequest, responder: CallbackProcessResponder) {
            responder.cancel();
        }

        fn cancel(&self, _request_id: String) {}

        fn extra_commands(&self) -> Vec<String> {
            self.0.clone()
        }
    }

    let default_executor = Arc::new(ScriptedExecutor::new(
        Arc::new(Mutex::new(Vec::new())),
        |_req, responder| responder.cancel(),
    ));
    let default_runner = CallbackProcessRunner::new(default_executor);
    assert!(default_runner.extra_commands().is_empty());

    let custom_runner = CallbackProcessRunner::new(Arc::new(ExtraCommandsExecutor(vec![
        "rg".to_owned(),
        "fd".to_owned(),
        "jq".to_owned(),
    ])));
    assert_eq!(
        custom_runner.extra_commands(),
        vec!["rg".to_owned(), "fd".to_owned(), "jq".to_owned()]
    );
}

#[tokio::test]
async fn non_tokio_thread_responder_drives_waiting_read_window_and_monotonic_apply_final() {
    let (runner, control, bg_id, responders, _cancelled) = spawn_retained_callback_process(
        test_intent(&["ffi-worker"]).with_background(true),
        ProcessRunnerContext::new(CancellationToken::new()),
    )
    .await;
    let responder = responders
        .lock()
        .expect("responders")
        .pop()
        .expect("responder");

    let reader = tokio::spawn({
        let control = Arc::clone(&control);
        let bg_id = bg_id.clone();
        async move {
            control
                .read_window(
                    &bg_id,
                    read_query(
                        BackgroundReadStream::Both,
                        BackgroundReadRange::FromOffsets {
                            stdout_offset: 8,
                            stderr_offset: 0,
                            prefer_tail_on_overflow: true,
                        },
                        4096,
                        Duration::from_secs(5),
                        true,
                    ),
                    CancellationToken::new(),
                )
                .await
        }
    });

    // Emit and complete from a plain OS thread with no Tokio runtime context.
    let worker = std::thread::spawn(move || {
        responder.emit_output(ToolOutputStream::Stdout, b"from-ffi\n");
        responder.complete(CallbackProcessOutput {
            status: CallbackProcessTerminalStatus::Exited { code: 0 },
            // Non-empty replacement must be ignored once streamed bytes exist;
            // stderr (0 streamed bytes) still adopts final bytes.
            stdout: b"SHOULD-NOT-REPLACE".to_vec(),
            stdout_truncated: true,
            stderr: b"final-stderr".to_vec(),
            stderr_truncated: false,
        });
    });
    worker.join().expect("ffi thread join");

    let res = reader.await.expect("reader join").expect("read ok");
    assert_eq!(
        res.summary.state(),
        &BackgroundProcessState::Exited { code: 0 }
    );
    assert_eq!(res.stdout.text, "from-ffi\n");
    assert_eq!(res.stdout.total_bytes, 17);
    assert_eq!(res.stderr.text, "final-stderr");
    assert!(res.stdout.eof && res.stderr.eof);
    drop(runner);

    // Foreground monotonicity: streamed bytes are kept while host_truncated still merges.
    let fg_exec = Arc::new(ScriptedExecutor::new(
        Arc::new(Mutex::new(Vec::new())),
        |_req, responder| {
            responder.emit_output(ToolOutputStream::Stdout, b"streamed");
            responder.complete(CallbackProcessOutput {
                status: CallbackProcessTerminalStatus::Exited { code: 0 },
                stdout: b"replaced".to_vec(),
                stdout_truncated: true,
                stderr: b"err-only-final".to_vec(),
                stderr_truncated: false,
            });
        },
    ));
    let fg_out = CallbackProcessRunner::new(fg_exec)
        .run(
            test_intent(&["mono"]),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("fg run");
    assert_eq!(fg_out.stdout_text(), "streamed");
    assert!(fg_out.stdout_truncated());
    assert_eq!(fg_out.stderr_text(), "err-only-final");
}

#[tokio::test(start_paused = true)]
async fn live_sink_is_omitted_for_explicit_background_and_detached_on_handoff() {
    // 1. Explicit background never forwards chunks to live_sink.
    let (tx_bg, mut rx_bg) = mpsc::channel::<ProcessOutputChunk>(8);
    let sink_bg = ProcessOutputSink::new(ToolCallId::new("call-bg").expect("call id"), tx_bg);
    let (_runner_bg, _ctl_bg, _id_bg, responders_bg, _) = spawn_retained_callback_process(
        test_intent(&["bg-srv"]).with_background(true),
        ProcessRunnerContext::new(CancellationToken::new()).with_output_sink(sink_bg),
    )
    .await;
    responders_bg.lock().expect("responders")[0].emit_output(ToolOutputStream::Stdout, b"silent\n");
    assert!(
        rx_bg.try_recv().is_err(),
        "explicit background must not emit live_sink"
    );

    // 2. Foreground timeout emits before handoff, then detaches live_sink after handoff.
    let (tx_fg, mut rx_fg) = mpsc::channel::<ProcessOutputChunk>(8);
    let sink_fg = ProcessOutputSink::new(ToolCallId::new("call-fg").expect("call id"), tx_fg);
    let (_runner_fg, _ctl_fg, _id_fg, responders_fg, _) = spawn_retained_callback_process(
        test_intent(&["fg-srv"])
            .with_timeout_secs(Some(1))
            .expect("timeout"),
        ProcessRunnerContext::new(CancellationToken::new()).with_output_sink(sink_fg),
    )
    .await;
    assert_eq!(
        rx_fg.try_recv().expect("pre-handoff chunk").delta,
        "booting\n"
    );
    responders_fg.lock().expect("responders")[0]
        .emit_output(ToolOutputStream::Stdout, b"post-handoff\n");
    assert!(
        rx_fg.try_recv().is_err(),
        "live_sink must detach on background handoff"
    );
}

#[tokio::test(start_paused = true)]
async fn callback_stop_is_lock_free_reentrant_safe_and_wakes_waiter() {
    struct ReentrantCancelExecutor {
        control: Mutex<Option<Arc<dyn BackgroundProcessControl>>>,
        responders: Mutex<Vec<CallbackProcessResponder>>,
        reentrant_list_len: Mutex<Option<usize>>,
    }

    impl CallbackProcessExecutor for ReentrantCancelExecutor {
        fn start(&self, _request: CallbackProcessRequest, responder: CallbackProcessResponder) {
            self.responders.lock().expect("responders").push(responder);
        }

        fn cancel(&self, _request_id: String) {
            // Re-entering `list()` from `cancel()` would deadlock if `stop()` held `processes` lock.
            if let Some(control) = self.control.lock().expect("control").as_ref() {
                *self.reentrant_list_len.lock().expect("len") = Some(control.list().len());
            }
        }
    }

    let executor = Arc::new(ReentrantCancelExecutor {
        control: Mutex::new(None),
        responders: Mutex::new(Vec::new()),
        reentrant_list_len: Mutex::new(None),
    });
    let runner =
        CallbackProcessRunner::new(Arc::clone(&executor) as Arc<dyn CallbackProcessExecutor>);
    let control = runner.background_control().expect("control");
    *executor.control.lock().expect("control") = Some(Arc::clone(&control));

    let out = runner
        .run(
            test_intent(&["hang"]).with_background(true),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("retained");
    let bg_id = out.background_process_id().expect("id").clone();

    let waiter = tokio::spawn({
        let control = Arc::clone(&control);
        let bg_id = bg_id.clone();
        async move {
            control
                .read_window(
                    &bg_id,
                    read_query(
                        BackgroundReadStream::Both,
                        BackgroundReadRange::Tail,
                        4096,
                        Duration::from_secs(10),
                        true,
                    ),
                    CancellationToken::new(),
                )
                .await
        }
    });
    tokio::task::yield_now().await;
    let stopped = control.stop(&bg_id).expect("stop");
    assert!(stopped.changed());
    assert_eq!(*executor.reentrant_list_len.lock().expect("len"), Some(1));
    let waited = waiter.await.expect("join").expect("read ok");
    assert_eq!(waited.summary.state(), &BackgroundProcessState::Killed);
    assert!(waited.stdout.eof && waited.stderr.eof);
    // Break Arc cycle cleanly before drop.
    *executor.control.lock().expect("control") = None;
}
