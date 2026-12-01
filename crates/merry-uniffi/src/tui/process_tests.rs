use super::*;
use merry::{
    events::ToolCallId,
    process::{ProcessEnvPolicy, ProcessOutputChunk},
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

struct ScriptedHostRunner {
    cancelled: Arc<Mutex<Vec<String>>>,
    on_start: Box<dyn Fn(HostProcessRequest, Arc<ProcessExecutionResponder>) + Send + Sync>,
}

impl ScriptedHostRunner {
    fn new(
        cancelled: Arc<Mutex<Vec<String>>>,
        on_start: impl Fn(HostProcessRequest, Arc<ProcessExecutionResponder>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            cancelled,
            on_start: Box::new(on_start),
        }
    }
}

impl HostProcessRunner for ScriptedHostRunner {
    fn start(&self, request: HostProcessRequest, responder: Arc<ProcessExecutionResponder>) {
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
    let runner = Arc::new(ScriptedHostRunner::new(
        Arc::clone(&cancelled),
        |_req, responder| {
            responder.emit_output(HostProcessOutputStream::Stdout, b"hello ".to_vec());
            responder.emit_output(HostProcessOutputStream::Stdout, vec![b'x'; 80]);
            responder.emit_output(HostProcessOutputStream::Stderr, b"warn".to_vec());
            responder.complete(HostProcessOutput {
                status: HostProcessTerminalStatus::Exited { code: 0 },
                stdout: Vec::new(),
                stdout_truncated: false,
                stderr: Vec::new(),
                stderr_truncated: false,
            });
            // Late output emitted after completion must be ignored.
            responder.emit_output(HostProcessOutputStream::Stderr, b"-late".to_vec());
        },
    ));
    let adapter = HostProcessRunnerAdapter::new(runner);
    let (tx, mut rx) = mpsc::channel::<ProcessOutputChunk>(8);
    let sink = ProcessOutputSink::new(ToolCallId::new("call-1").expect("call id"), tx);
    let ctx = ProcessRunnerContext::new(CancellationToken::new()).with_output_sink(sink);

    let output = adapter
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
    let runner = Arc::new(ScriptedHostRunner::new(cancelled, |_req, responder| {
        drop(responder);
    }));
    let adapter = HostProcessRunnerAdapter::new(runner);
    let result = adapter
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
async fn foreground_cancellation_notifies_host_runner_and_returns_cancelled() {
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let held_responder: Arc<Mutex<Option<Arc<ProcessExecutionResponder>>>> =
        Arc::new(Mutex::new(None));
    let held_clone = Arc::clone(&held_responder);
    let runner = Arc::new(ScriptedHostRunner::new(
        Arc::clone(&cancelled),
        move |_req, responder| {
            *held_clone.lock().expect("held") = Some(responder);
        },
    ));
    let adapter = Arc::new(HostProcessRunnerAdapter::new(runner));
    let token = CancellationToken::new();
    let run_token = token.clone();
    let adapter_for_task = Arc::clone(&adapter);
    let task = tokio::spawn(async move {
        adapter_for_task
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
async fn dropping_in_flight_foreground_future_cancels_host_runner() {
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let held_responder: Arc<Mutex<Option<Arc<ProcessExecutionResponder>>>> =
        Arc::new(Mutex::new(None));
    let held_clone = Arc::clone(&held_responder);
    let runner = Arc::new(ScriptedHostRunner::new(
        Arc::clone(&cancelled),
        move |_req, responder| {
            *held_clone.lock().expect("held") = Some(responder);
        },
    ));
    let adapter = Arc::new(HostProcessRunnerAdapter::new(runner));
    let adapter_for_task = Arc::clone(&adapter);
    let task = tokio::spawn(async move {
        let _ = adapter_for_task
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
    let responders: Arc<Mutex<Vec<Arc<ProcessExecutionResponder>>>> =
        Arc::new(Mutex::new(Vec::new()));
    let responders_clone = Arc::clone(&responders);
    let runner = Arc::new(ScriptedHostRunner::new(
        Arc::clone(&cancelled),
        move |_req, responder| {
            responder.emit_output(HostProcessOutputStream::Stdout, b"booting\n".to_vec());
            responders_clone.lock().expect("responders").push(responder);
        },
    ));
    let adapter = HostProcessRunnerAdapter::new(runner);
    let intent = test_intent(&["dev-server"])
        .with_timeout_secs(Some(2))
        .expect("valid timeout")
        .with_display_name(Some("dev server".to_owned()));

    let output = adapter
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

    let control = adapter
        .background_control()
        .expect("adapter provides background control");
    let list = control.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].display_label(), "dev server");
    assert_eq!(list[0].state(), &BackgroundProcessState::Running { pid: 0 });

    // Additional output streamed after handoff is visible via `read`.
    responders.lock().expect("responders")[0]
        .emit_output(HostProcessOutputStream::Stdout, b"ready\n".to_vec());
    let read = control.read(&bg_id).expect("read background process");
    assert_eq!(read.stdout(), "booting\nready\n");

    // `stop` cancels via host runner and marks Killed; late output after stop is ignored.
    let stop_first = control.stop(&bg_id).expect("stop background process");
    assert!(stop_first.changed());
    assert_eq!(
        stop_first.summary().state(),
        &BackgroundProcessState::Killed
    );
    assert_eq!(cancelled.lock().expect("cancelled").len(), 1);

    responders.lock().expect("responders")[0]
        .emit_output(HostProcessOutputStream::Stdout, b"after-stop\n".to_vec());
    let read_after_stop = control.read(&bg_id).expect("read after stop");
    assert_eq!(read_after_stop.stdout(), "booting\nready\n");

    let stop_second = control.stop(&bg_id).expect("second stop is idempotent");
    assert!(!stop_second.changed());
    assert_eq!(cancelled.lock().expect("cancelled").len(), 1);

    // Start a second explicit background task and verify dropping supervisor cancels it.
    let bg_intent = test_intent(&["watcher"]).with_background(true);
    let bg_output = adapter
        .run(
            bg_intent,
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("explicit background retains");
    assert_eq!(bg_output.status(), ProcessExitStatus::Running);
    assert_eq!(bg_output.wait_timed_out_secs(), None);

    drop(control);
    drop(adapter);
    assert_eq!(
        cancelled.lock().expect("cancelled").len(),
        2,
        "dropping supervisor must cancel remaining running host processes"
    );
}
