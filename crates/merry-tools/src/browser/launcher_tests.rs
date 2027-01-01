use super::*;
use merry_runtime::{
    BackgroundProcessFuture, BackgroundProcessLookupError, BackgroundProcessStop,
    BackgroundProcessSummary, BackgroundReadResult, BackgroundStreamWindow, CapturedProcessStream,
    ProcessRunnerError, ProcessRunnerFuture, ProcessRunnerOutput,
};
use std::{collections::VecDeque, sync::Mutex};

enum FakeReadStep {
    Chunk {
        text: String,
        state: BackgroundProcessState,
        eof: bool,
        total_bytes: Option<u64>,
        skipped_bytes: u64,
    },
    WaitTimeout,
    LookupError,
}

struct FakeBackgroundControl {
    steps: Mutex<VecDeque<FakeReadStep>>,
    queries: Mutex<Vec<BackgroundReadQuery>>,
    stopped_ids: Mutex<Vec<BackgroundProcessId>>,
}

impl FakeBackgroundControl {
    fn new(steps: Vec<FakeReadStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            queries: Mutex::new(Vec::new()),
            stopped_ids: Mutex::new(Vec::new()),
        }
    }

    fn recorded_queries(&self) -> Vec<BackgroundReadQuery> {
        self.queries.lock().expect("queries lock").clone()
    }
}

impl BackgroundProcessControl for FakeBackgroundControl {
    fn list(&self) -> Vec<BackgroundProcessSummary> {
        Vec::new()
    }

    fn read_window<'a>(
        &'a self,
        id: &'a BackgroundProcessId,
        query: BackgroundReadQuery,
        _cancel: CancellationToken,
    ) -> BackgroundProcessFuture<'a, Result<BackgroundReadResult, BackgroundProcessLookupError>>
    {
        Box::pin(async move {
            self.queries.lock().expect("queries lock").push(query);
            let step = self
                .steps
                .lock()
                .expect("steps lock")
                .pop_front()
                .unwrap_or(FakeReadStep::WaitTimeout);

            let start_offset = match query.range {
                BackgroundReadRange::FromOffsets { stderr_offset, .. } => stderr_offset,
                BackgroundReadRange::Tail => 0,
            };

            match step {
                FakeReadStep::Chunk {
                    text,
                    state,
                    eof,
                    total_bytes,
                    skipped_bytes,
                } => {
                    let start = start_offset.saturating_add(skipped_bytes);
                    let next = start.saturating_add(u64::try_from(text.len()).unwrap_or(0));
                    let total = total_bytes.unwrap_or(next).max(next);
                    let summary =
                        BackgroundProcessSummary::new(id.clone(), "chromium", None, state)
                            .with_output_bytes(0, total);
                    Ok(BackgroundReadResult {
                        summary,
                        stdout: BackgroundStreamWindow::default(),
                        stderr: BackgroundStreamWindow {
                            start_offset: start,
                            next_offset: next,
                            total_bytes: total,
                            skipped_bytes,
                            log_path: None,
                            log_rotated: false,
                            text,
                            eof,
                            non_utf8: false,
                        },
                        waited_ms: 0,
                    })
                }
                FakeReadStep::WaitTimeout => {
                    let summary = BackgroundProcessSummary::new(
                        id.clone(),
                        "chromium",
                        None,
                        BackgroundProcessState::Running { pid: 4242 },
                    )
                    .with_output_bytes(0, start_offset);
                    Ok(BackgroundReadResult {
                        summary,
                        stdout: BackgroundStreamWindow::default(),
                        stderr: BackgroundStreamWindow {
                            start_offset,
                            next_offset: start_offset,
                            total_bytes: start_offset,
                            ..BackgroundStreamWindow::default()
                        },
                        waited_ms: u64::try_from(query.wait_timeout.as_millis())
                            .unwrap_or(u64::MAX),
                    })
                }
                FakeReadStep::LookupError => {
                    Err(BackgroundProcessLookupError::new(id.clone(), Vec::new()))
                }
            }
        })
    }

    fn stop(
        &self,
        id: &BackgroundProcessId,
    ) -> Result<BackgroundProcessStop, BackgroundProcessLookupError> {
        self.stopped_ids.lock().expect("stop lock").push(id.clone());
        let summary = BackgroundProcessSummary::new(
            id.clone(),
            "chromium",
            None,
            BackgroundProcessState::Killed,
        );
        Ok(BackgroundProcessStop::new(summary, true))
    }
}

struct FakeBrowserRunner {
    control: Arc<FakeBackgroundControl>,
    captured_intents: Mutex<Vec<ProcessActionIntent>>,
    initial_stderr: CapturedProcessStream,
    fail_launch: bool,
}

impl FakeBrowserRunner {
    fn new(control: Arc<FakeBackgroundControl>, initial_stderr: CapturedProcessStream) -> Self {
        Self {
            control,
            captured_intents: Mutex::new(Vec::new()),
            initial_stderr,
            fail_launch: false,
        }
    }
}

impl ProcessRunner for FakeBrowserRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        _context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        Box::pin(async move {
            self.captured_intents
                .lock()
                .expect("intents lock")
                .push(intent);
            if self.fail_launch {
                return Err(ProcessRunnerError::infrastructure(
                    "process execution disabled",
                ));
            }
            let bg_id = BackgroundProcessId::new("bg-chrome-1").expect("valid id");
            let intent_ref = self.captured_intents.lock().expect("intents lock");
            let output = ProcessRunnerOutput::from_captured_streams(
                &intent_ref[intent_ref.len() - 1],
                ProcessExitStatus::Running,
                CapturedProcessStream::default(),
                self.initial_stderr.clone(),
            )
            .expect("valid process output")
            .with_background_process_id(bg_id);
            Ok(output)
        })
    }

    fn background_control(&self) -> Option<Arc<dyn BackgroundProcessControl>> {
        Some(Arc::clone(&self.control) as Arc<dyn BackgroundProcessControl>)
    }
}

fn test_spec() -> BrowserLaunchSpec {
    BrowserLaunchSpec {
        executable: PathBuf::from("/usr/bin/chromium"),
        args: vec!["--headless=new".to_owned(), "about:blank".to_owned()],
        profile_dir: None,
    }
}

fn running_chunk(text: impl Into<String>) -> FakeReadStep {
    FakeReadStep::Chunk {
        text: text.into(),
        state: BackgroundProcessState::Running { pid: 4242 },
        eof: false,
        total_bytes: None,
        skipped_bytes: 0,
    }
}

async fn launch_with(
    initial_stderr: CapturedProcessStream,
    steps: Vec<FakeReadStep>,
) -> (
    Box<dyn BrowserProcessHandle>,
    Arc<FakeBrowserRunner>,
    Arc<FakeBackgroundControl>,
) {
    let control = Arc::new(FakeBackgroundControl::new(steps));
    let runner = Arc::new(FakeBrowserRunner::new(Arc::clone(&control), initial_stderr));
    let launcher = ProcessRunnerBrowserLauncher::new(Arc::clone(&runner) as Arc<dyn ProcessRunner>);
    let handle = launcher
        .launch(test_spec())
        .await
        .expect("launch through process runner should succeed");
    (handle, runner, control)
}

#[tokio::test]
async fn routes_chromium_through_runner_seeds_stderr_total_bytes_and_stops_on_shutdown() {
    let initial = CapturedProcessStream {
        head_data: b"starting headless chrome\n".to_vec(),
        tail_data: None,
        total_bytes: 5_000,
        truncated: false,
        omitted_range: None,
        omitted_lines: None,
        log_path: None,
        log_rotated: false,
    };
    let (mut handle, runner, control) = launch_with(
        initial,
        vec![
            running_chunk("warming up\n"),
            running_chunk("DevTools listening on ws://127.0.0.1:9222/devtools/browser/test-id\n"),
        ],
    )
    .await;

    let ws_url = handle
        .wait_for_devtools_ws_url(Duration::from_secs(2))
        .await
        .expect("should parse DevTools URL from incremental stderr window");
    assert_eq!(ws_url, "ws://127.0.0.1:9222/devtools/browser/test-id");

    let queries = control.recorded_queries();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].stream, BackgroundReadStream::Stderr);
    assert_eq!(
        queries[0].range,
        BackgroundReadRange::FromOffsets {
            stdout_offset: 0,
            stderr_offset: 5_000,
            prefer_tail_on_overflow: false,
        }
    );
    assert_eq!(queries[0].max_bytes, 64 * 1024);
    assert!(queries[0].wait_timeout > Duration::ZERO);
    assert!(queries[0].wait_timeout <= Duration::from_secs(2));
    assert!(!queries[0].wait_for_exit);
    assert_eq!(queries[0].coalesce_window, Duration::ZERO);
    assert_eq!(
        queries[1].range,
        BackgroundReadRange::FromOffsets {
            stdout_offset: 0,
            stderr_offset: 5_011,
            prefer_tail_on_overflow: false,
        }
    );

    {
        let intents = runner.captured_intents.lock().expect("intents lock");
        assert_eq!(intents.len(), 1);
        assert!(intents[0].background());
        assert_eq!(
            intents[0].argv(),
            ["/usr/bin/chromium", "--headless=new", "about:blank"]
        );
    }

    handle.shutdown().await;
    let stopped = control.stopped_ids.lock().expect("stopped lock");
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].as_str(), "bg-chrome-1");
}

#[tokio::test]
async fn folded_head_cut_never_fabricates_partial_ws_url_and_seeds_buffer_from_tail_only() {
    // Head ends right in the middle of a `ws://` URL at the 8 KiB cut (no trailing `\n`).
    // Tail ends with the first half of the real `ws://` URL split across chunks.
    let initial = CapturedProcessStream {
        head_data: b"booting\nDevTools listening on ws://127.0.0.1".to_vec(),
        tail_data: Some(b"later stderr\nDevTools listening on ws://127.0.0.1:9222/dev".to_vec()),
        total_bytes: 90_000,
        truncated: true,
        omitted_range: Some((44, 89_942)),
        omitted_lines: None,
        log_path: None,
        log_rotated: false,
    };
    let (mut handle, _, control) =
        launch_with(initial, vec![running_chunk("tools/browser/real-id\n")]).await;

    let ws_url = handle
        .wait_for_devtools_ws_url(Duration::from_secs(2))
        .await
        .expect("should ignore truncated head cut and complete split URL from tail");
    assert_eq!(ws_url, "ws://127.0.0.1:9222/devtools/browser/real-id");

    let queries = control.recorded_queries();
    assert_eq!(queries.len(), 1);
    assert_eq!(
        queries[0].range,
        BackgroundReadRange::FromOffsets {
            stdout_offset: 0,
            stderr_offset: 90_000,
            prefer_tail_on_overflow: false,
        }
    );

    // Complete URL in folded tail resolves immediately without polling read_window.
    let tail_complete = CapturedProcessStream {
        head_data: b"DevTools listening on ws://127.0.0.1".to_vec(),
        tail_data: Some(
            b"DevTools listening on ws://127.0.0.1:9333/devtools/browser/tail\n".to_vec(),
        ),
        total_bytes: 70_000,
        truncated: true,
        omitted_range: Some((36, 69_936)),
        omitted_lines: None,
        log_path: None,
        log_rotated: false,
    };
    let (mut handle2, _, control2) = launch_with(tail_complete, Vec::new()).await;
    let ws_url2 = handle2
        .wait_for_devtools_ws_url(Duration::from_secs(2))
        .await
        .expect("complete line in folded tail should succeed immediately");
    assert_eq!(ws_url2, "ws://127.0.0.1:9333/devtools/browser/tail");
    assert!(control2.recorded_queries().is_empty());
}

#[tokio::test]
async fn stitches_ws_url_split_across_chunks_and_bounds_line_buffer_to_64kib_utf8_safely() {
    // Emit > 96 KiB of multi-byte UTF-8 with no newline so the 64 KiB cap trims cleanly
    // on a UTF-8 char boundary, then split the ws:// URL across two chunks.
    let huge_no_newline = "界".repeat(35_000); // 105,000 bytes, no '\n'
    let (mut handle, _, _) = launch_with(
        CapturedProcessStream::default(),
        vec![
            running_chunk(huge_no_newline),
            running_chunk(" prefix DevTools listening on ws://127.0.0.1:9222/dev"),
            running_chunk("tools/browser/split-utf8\n"),
        ],
    )
    .await;

    let ws_url = handle
        .wait_for_devtools_ws_url(Duration::from_secs(2))
        .await
        .expect("split URL after huge single line should parse cleanly");
    assert_eq!(ws_url, "ws://127.0.0.1:9222/devtools/browser/split-utf8");
}

#[tokio::test]
async fn reports_exit_draining_remaining_buffered_stderr_and_lookup_error() {
    // Exited process still has unread buffered bytes across two chunks -> drains both before failing.
    let (mut handle, _, control) = launch_with(
        CapturedProcessStream::default(),
        vec![
            FakeReadStep::Chunk {
                text: "fatal line 1\n".to_owned(),
                state: BackgroundProcessState::Exited { code: 1 },
                eof: true,
                total_bytes: Some(26),
                skipped_bytes: 0,
            },
            FakeReadStep::Chunk {
                text: "fatal line 2\n".to_owned(),
                state: BackgroundProcessState::Exited { code: 1 },
                eof: true,
                total_bytes: Some(26),
                skipped_bytes: 0,
            },
        ],
    )
    .await;

    let err = handle
        .wait_for_devtools_ws_url(Duration::from_secs(2))
        .await
        .expect_err("exited chrome without URL should error");
    assert!(
        err.contains("Chrome exited without reporting DevTools WebSocket URL"),
        "{err}"
    );
    assert!(err.contains("fatal line 1 | fatal line 2"), "{err}");
    assert_eq!(control.recorded_queries().len(), 2);

    // LookupError returns actionable disappearance diagnostic.
    let (mut missing_handle, _, _) = launch_with(
        CapturedProcessStream::default(),
        vec![FakeReadStep::LookupError],
    )
    .await;
    let err = missing_handle
        .wait_for_devtools_ws_url(Duration::from_secs(2))
        .await
        .expect_err("lookup error must surface");
    assert!(
        err.contains("Chrome background process disappeared before reporting DevTools URL"),
        "{err}"
    );
}

#[tokio::test]
async fn times_out_using_read_window_wait_timeout_and_stops_browser() {
    let (mut handle, _, control) = launch_with(
        CapturedProcessStream::default(),
        vec![FakeReadStep::WaitTimeout],
    )
    .await;

    let err = handle
        .wait_for_devtools_ws_url(Duration::ZERO)
        .await
        .expect_err("timeout must stop chrome and return error");
    assert_eq!(err, "timed out waiting for Chrome DevTools listening port");

    let queries = control.recorded_queries();
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].wait_timeout, Duration::ZERO);
    let stopped = control.stopped_ids.lock().expect("stopped lock");
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].as_str(), "bg-chrome-1");
}

#[tokio::test]
async fn fails_closed_when_runner_rejects_spawn() {
    let control = Arc::new(FakeBackgroundControl::new(Vec::new()));
    let mut runner = FakeBrowserRunner::new(control, CapturedProcessStream::default());
    runner.fail_launch = true;
    let launcher = ProcessRunnerBrowserLauncher::new(Arc::new(runner));

    let err = launcher
        .launch(test_spec())
        .await
        .err()
        .expect("disabled runner must fail closed");
    assert!(err.contains("process execution disabled"));
}
