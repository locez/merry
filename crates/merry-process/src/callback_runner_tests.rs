use super::*;
use merry_core::ToolCallId;
use merry_runtime::{ProcessEnvPolicy, ProcessOutputChunk};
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

    // Additional output streamed after handoff is visible via `read`.
    responders.lock().expect("responders")[0].emit_output(ToolOutputStream::Stdout, b"ready\n");
    let read = control.read(&bg_id).expect("read background process");
    assert_eq!(read.stdout(), "booting\nready\n");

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
    let read_after_stop = control.read(&bg_id).expect("read after stop");
    assert_eq!(read_after_stop.stdout(), "booting\nready\n");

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
