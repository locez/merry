use crate::herdr::{HerdrHandle, HerdrState, format_permission_blocked_message};
use crate::permission_prompt::PermissionReviewView;
use crate::program_status::{ProgramStatusHandle, ProgramStatusKind, ProgramStatusReport};
use merry::permissions::{
    ChannelPermissionAdmissionSource, PermissionReviewChannel, PermissionReviewRequest,
};
use std::{io, path::PathBuf, sync::Arc};
use terminal::open_review_terminal;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    sync::mpsc,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

mod terminal;

/// Where a headless run reads permission-review answers from.
///
/// `merry run -` reads the task from stdin to end-of-file, so stdin can no
/// longer carry answers: reusing it would read that end-of-file and silently
/// deny every request. Those runs answer on the controlling terminal instead,
/// and deny with an explicit reason when the process has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewInputChannel {
    Stdin,
    ControllingTerminal,
}

/// Terminal paths tried, in order, for a run whose task came from stdin.
///
/// `/dev/tty` is the controlling terminal.
fn review_terminal_paths() -> Vec<PathBuf> {
    vec![PathBuf::from("/dev/tty")]
}

/// Reason recorded when a run has no channel to answer permission review on.
const NO_REVIEW_INPUT_REASON: &str =
    "headless permission review had no input channel; defaulting to deny";

/// Operator-facing note explaining why a request was denied unanswered.
const NO_REVIEW_INPUT_NOTICE: &str = concat!(
    "\nNo input channel for permission review: the task was read from stdin and ",
    "no terminal is available to answer on. Denying. Pass the task on the command ",
    "line, or use --auto-fallback deny, --permission-mode deny, or --always-approve, for runs without a terminal.\n"
);

pub(crate) struct HeadlessPermissionReviewer {
    source: Arc<ChannelPermissionAdmissionSource>,
    requests: mpsc::Receiver<PermissionReviewRequest>,
    cancellation: CancellationToken,
    herdr: HerdrHandle,
    program_status: ProgramStatusHandle,
}

pub(crate) struct HeadlessPermissionReviewTask {
    cancellation: CancellationToken,
    handle: JoinHandle<io::Result<()>>,
}

impl HeadlessPermissionReviewer {
    pub(crate) fn new() -> Self {
        let (source, requests) = PermissionReviewChannel::new(8).into_parts();
        Self {
            source,
            requests,
            cancellation: CancellationToken::new(),
            herdr: HerdrHandle::disabled(),
            program_status: ProgramStatusHandle::disabled(),
        }
    }

    pub(crate) fn with_herdr(mut self, herdr: HerdrHandle) -> Self {
        self.herdr = herdr;
        self
    }

    pub(crate) fn with_program_status(mut self, program_status: ProgramStatusHandle) -> Self {
        self.program_status = program_status;
        self
    }

    pub(crate) fn source(&self) -> Arc<ChannelPermissionAdmissionSource> {
        Arc::clone(&self.source)
    }

    pub(crate) fn start(self, channel: ReviewInputChannel) -> HeadlessPermissionReviewTask {
        self.start_with_terminal_paths(channel, review_terminal_paths())
    }

    /// [`Self::start`] with the terminal paths a stdin task may answer on.
    pub(crate) fn start_with_terminal_paths(
        self,
        channel: ReviewInputChannel,
        terminal_paths: Vec<PathBuf>,
    ) -> HeadlessPermissionReviewTask {
        let Self {
            requests,
            cancellation,
            herdr,
            program_status,
            ..
        } = self;
        let task_cancellation = cancellation.clone();
        let handle = tokio::spawn(async move {
            let input = open_review_input(channel, &terminal_paths);
            run_headless_permission_review(
                requests,
                input,
                tokio::io::stderr(),
                task_cancellation,
                herdr,
                program_status,
            )
            .await
        });
        HeadlessPermissionReviewTask {
            cancellation,
            handle,
        }
    }
}

impl HeadlessPermissionReviewTask {
    pub(crate) async fn finish(self) -> io::Result<()> {
        self.cancellation.cancel();
        match self.handle.await {
            Ok(result) => result,
            Err(error) => Err(io::Error::other(format!(
                "headless permission review task failed: {error}"
            ))),
        }
    }
}

/// Opens the reader that answers permission reviews for this run.
///
/// A run whose task came from stdin has already consumed that stream, so it
/// falls back to the first terminal in `terminal_paths` that opens. `None`
/// means review has no way to ask, which is reported per request rather than
/// silently defaulting to deny.
fn open_review_input(
    channel: ReviewInputChannel,
    terminal_paths: &[PathBuf],
) -> Option<Box<dyn AsyncBufRead + Unpin + Send>> {
    match channel {
        ReviewInputChannel::Stdin => Some(Box::new(BufReader::new(tokio::io::stdin()))),
        ReviewInputChannel::ControllingTerminal => open_review_terminal(terminal_paths),
    }
}

async fn run_headless_permission_review<R, W>(
    mut requests: mpsc::Receiver<PermissionReviewRequest>,
    mut input: Option<R>,
    output: W,
    cancellation: CancellationToken,
    herdr: HerdrHandle,
    program_status: ProgramStatusHandle,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut output = BufWriter::new(output);

    loop {
        let Some(request) = (tokio::select! {
            biased;
            () = cancellation.cancelled() => None,
            request = requests.recv() => request,
        }) else {
            return Ok(());
        };

        if request.is_cancelled() {
            continue;
        }
        review_request(
            request,
            input.as_mut(),
            &mut output,
            &cancellation,
            &herdr,
            &program_status,
        )
        .await?;
    }
}

async fn review_request<R, W>(
    request: PermissionReviewRequest,
    input: Option<&mut R>,
    output: &mut W,
    cancellation: &CancellationToken,
    herdr: &HerdrHandle,
    program_status: &ProgramStatusHandle,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    output
        .write_all(format_permission_prompt(&request).as_bytes())
        .await?;
    output.flush().await?;

    let decision = match input {
        Some(input) => {
            let view = PermissionReviewView::from_request(&request, 1);
            let message = format_permission_blocked_message(&view.command);
            program_status.report(ProgramStatusReport::blocked(
                ProgramStatusKind::Permission,
                &message,
            ));
            herdr.report_state(HerdrState::Blocked, Some(message));
            let decision = read_headless_decision(input, output, cancellation).await?;
            if decision != HeadlessDecision::Cancelled {
                herdr.report_state(HerdrState::Working, None);
                program_status.report(ProgramStatusReport::working());
            }
            decision
        }
        None => HeadlessDecision::NoInputChannel,
    };
    match decision {
        HeadlessDecision::Approve => request
            .approve("approved by headless command-line review")
            .map_err(|error| {
                io::Error::other(format!(
                    "failed to approve headless permission review: {error}"
                ))
            }),
        HeadlessDecision::Deny => request
            .deny("denied by headless command-line review")
            .map_err(|error| {
                io::Error::other(format!(
                    "failed to deny headless permission review: {error}"
                ))
            }),
        HeadlessDecision::InputEnded => request
            .deny("headless permission review input ended; defaulting to deny")
            .map_err(|error| {
                io::Error::other(format!(
                    "failed to deny headless permission review at input EOF: {error}"
                ))
            }),
        HeadlessDecision::NoInputChannel => {
            output.write_all(NO_REVIEW_INPUT_NOTICE.as_bytes()).await?;
            output.flush().await?;
            request.deny(NO_REVIEW_INPUT_REASON).map_err(|error| {
                io::Error::other(format!(
                    "failed to deny headless permission review without an input channel: {error}"
                ))
            })
        }
        HeadlessDecision::Cancelled => {
            let _ = request.deny("headless permission review was cancelled");
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadlessDecision {
    Approve,
    Deny,
    InputEnded,
    NoInputChannel,
    Cancelled,
}

async fn read_headless_decision<R, W>(
    input: &mut R,
    output: &mut W,
    cancellation: &CancellationToken,
) -> io::Result<HeadlessDecision>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Ok(HeadlessDecision::Cancelled),
            result = input.read_line(&mut line) => result?,
        };

        if bytes_read == 0 {
            return Ok(HeadlessDecision::InputEnded);
        }

        match parse_decision(&line) {
            Some(true) => return Ok(HeadlessDecision::Approve),
            Some(false) => return Ok(HeadlessDecision::Deny),
            None => {
                output.write_all(b"Please answer yes or no [y/N]: ").await?;
                output.flush().await?;
            }
        }
    }
}

fn parse_decision(value: &str) -> Option<bool> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("n") || value.eq_ignore_ascii_case("no") {
        Some(false)
    } else if value.eq_ignore_ascii_case("y") || value.eq_ignore_ascii_case("yes") {
        Some(true)
    } else {
        None
    }
}

fn format_permission_prompt(request: &PermissionReviewRequest) -> String {
    crate::permission_prompt::format_permission_prompt(request)
}

#[cfg(test)]
mod tests {
    use super::{
        HeadlessDecision, NO_REVIEW_INPUT_REASON, parse_decision, read_headless_decision,
        review_request,
    };
    use merry::events::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
    use merry::permissions::{
        ChannelPermissionAdmissionSource, PermissionAdmissionContext, PermissionAdmissionDecision,
        PermissionAdmissionSource, PermissionRequest, parse_permission_request,
    };
    use std::io::Cursor;
    use std::sync::Arc;
    use tokio::io::BufReader;
    use tokio_util::sync::CancellationToken;

    /// Reader type the no-input-channel case never constructs.
    type UnusedReader = BufReader<Cursor<Vec<u8>>>;

    fn network_permission_request() -> PermissionRequest {
        let call = PendingToolCall::new(
            ToolCallId::new("call-headless-review").expect("valid call id"),
            ToolName::new("request_permissions").expect("valid tool name"),
            ToolCallArguments::try_from(serde_json::json!({
                "requested": { "network": true },
                "for_action": { "command": "curl https://example.invalid", "cwd": null }
            }))
            .expect("valid tool call arguments"),
        );
        parse_permission_request(&call).expect("the request should parse")
    }

    #[test]
    fn command_line_decision_defaults_to_deny() {
        assert_eq!(parse_decision(""), Some(false));
        assert_eq!(parse_decision("n"), Some(false));
        assert_eq!(parse_decision("NO"), Some(false));
        assert_eq!(parse_decision("y"), Some(true));
        assert_eq!(parse_decision("Yes"), Some(true));
        assert_eq!(parse_decision("maybe"), None);
    }

    #[tokio::test]
    async fn command_line_review_reprompts_invalid_input_then_accepts() {
        let cancellation = CancellationToken::new();
        let mut input = BufReader::new(Cursor::new(b"maybe\nyes\n".to_vec()));
        let mut output = Vec::new();

        let decision = read_headless_decision(&mut input, &mut output, &cancellation)
            .await
            .expect("headless input should be readable");

        assert_eq!(decision, HeadlessDecision::Approve);
        assert_eq!(
            String::from_utf8(output).expect("prompt output should be UTF-8"),
            "Please answer yes or no [y/N]: "
        );
    }

    #[tokio::test]
    async fn command_line_review_defaults_to_deny_at_eof_and_honors_cancellation() {
        let cancellation = CancellationToken::new();
        let mut input = BufReader::new(Cursor::new(Vec::<u8>::new()));
        let mut output = Vec::new();
        assert_eq!(
            read_headless_decision(&mut input, &mut output, &cancellation)
                .await
                .expect("EOF should be handled"),
            HeadlessDecision::InputEnded
        );

        cancellation.cancel();
        let mut input = BufReader::new(Cursor::new(b"yes\n".to_vec()));
        assert_eq!(
            read_headless_decision(&mut input, &mut output, &cancellation)
                .await
                .expect("cancellation should be handled"),
            HeadlessDecision::Cancelled
        );
    }

    #[tokio::test]
    async fn review_without_an_input_channel_denies_and_reports_why() {
        let (source, mut requests) = ChannelPermissionAdmissionSource::channel(1);
        let source = Arc::new(source);
        let cancellation = CancellationToken::new();
        let review = {
            let source = Arc::clone(&source);
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                source
                    .review(
                        network_permission_request(),
                        PermissionAdmissionContext::new(cancellation),
                    )
                    .await
            })
        };

        let request = requests.recv().await.expect("the request should arrive");
        let mut output = Vec::new();
        review_request(
            request,
            None::<&mut UnusedReader>,
            &mut output,
            &cancellation,
            &crate::herdr::HerdrHandle::disabled(),
            &crate::program_status::ProgramStatusHandle::disabled(),
        )
        .await
        .expect("review without an input channel should settle the request");

        let decision = review
            .await
            .expect("review task should join")
            .expect("review should resolve");
        match decision {
            PermissionAdmissionDecision::Denied(review) => {
                assert_eq!(review.rationale(), NO_REVIEW_INPUT_REASON);
            }
            PermissionAdmissionDecision::Approved(review) => panic!(
                "an unanswerable request must not be approved: {}",
                review.rationale()
            ),
        }
        let prompt = String::from_utf8(output).expect("prompt output should be UTF-8");
        assert!(
            prompt.contains("No input channel for permission review"),
            "the operator should be told why the request was denied unanswered: {prompt}"
        );
    }

    #[tokio::test]
    async fn review_over_an_available_channel_still_approves() {
        let (source, mut requests) = ChannelPermissionAdmissionSource::channel(1);
        let source = Arc::new(source);
        let cancellation = CancellationToken::new();
        let review = {
            let source = Arc::clone(&source);
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                source
                    .review(
                        network_permission_request(),
                        PermissionAdmissionContext::new(cancellation),
                    )
                    .await
            })
        };

        let request = requests.recv().await.expect("the request should arrive");
        let mut input = BufReader::new(Cursor::new(b"yes\n".to_vec()));
        let mut output = Vec::new();
        review_request(
            request,
            Some(&mut input),
            &mut output,
            &cancellation,
            &crate::herdr::HerdrHandle::disabled(),
            &crate::program_status::ProgramStatusHandle::disabled(),
        )
        .await
        .expect("an answered review should settle the request");

        let decision = review
            .await
            .expect("review task should join")
            .expect("review should resolve");
        assert!(
            matches!(decision, PermissionAdmissionDecision::Approved(_)),
            "an answered request should be approved: {decision:?}"
        );
    }

    /// A stdin task answers on the first terminal path that opens (the bound
    /// device when `/dev/tty` is unavailable in the outer sandbox), and an
    /// unanswered request must not outlive the run: cancelling the reviewer
    /// denies it, and the runtime then shuts down without waiting for a
    /// keystroke that never comes.
    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_an_unanswered_terminal_review_denies_it_and_lets_the_runtime_stop() {
        use super::{HeadlessPermissionReviewer, ReviewInputChannel};
        use crate::headless_review::terminal::tests::open_pseudo_terminal;
        use std::time::Duration;

        let terminal = open_pseudo_terminal();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let reviewer = HeadlessPermissionReviewer::new();
            let source = reviewer.source();
            let review_task = reviewer.start_with_terminal_paths(
                ReviewInputChannel::ControllingTerminal,
                vec![
                    std::path::PathBuf::from("/nonexistent/merry-review-tty"),
                    terminal.slave_path.clone(),
                ],
            );
            let cancellation = CancellationToken::new();
            let review = tokio::spawn(async move {
                source
                    .review(
                        network_permission_request(),
                        PermissionAdmissionContext::new(cancellation),
                    )
                    .await
            });
            // Let the reviewer print the prompt and start waiting on the
            // terminal; nobody answers.
            tokio::time::sleep(Duration::from_millis(250)).await;

            review_task
                .finish()
                .await
                .expect("cancelling the reviewer should settle cleanly");
            match review.await.expect("review task should join") {
                Ok(PermissionAdmissionDecision::Denied(review)) => {
                    assert_eq!(
                        review.rationale(),
                        "headless permission review was cancelled"
                    );
                }
                other => panic!("an unanswered request must be denied on cancel: {other:?}"),
            }
        });

        // With a blocking terminal read this would wait for a newline that
        // never arrives; the terminal stays open and silent throughout.
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(runtime);
            let _ = done.send(());
        });
        assert!(
            finished.recv_timeout(Duration::from_secs(10)).is_ok(),
            "runtime shutdown must not wait on the unanswered terminal read"
        );
        drop(terminal);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review_reports_herdr_blocked_then_working_only_when_input_available() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;

        async fn wait_for_log(
            log_path: &std::path::Path,
            predicate: impl Fn(&str) -> bool,
        ) -> String {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                if let Ok(content) = std::fs::read_to_string(log_path)
                    && predicate(&content)
                {
                    return content;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for expected Herdr log in {}",
                    log_path.display()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let log_path = temp.path().join("herdr-review.log");
        let bin_path = temp.path().join("fake-herdr.sh");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
            log_path.display()
        );
        std::fs::write(&bin_path, script).expect("write script");
        let mut perms = std::fs::metadata(&bin_path)
            .expect("metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin_path, perms).expect("chmod");

        let env = crate::herdr::HerdrEnv::from_vars(
            Some(std::ffi::OsStr::new("1")),
            Some(std::ffi::OsStr::new("pane-run")),
            Some(bin_path.as_os_str()),
        );
        let reporter = crate::herdr::HerdrReporter::with_env(
            env,
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        let handle = reporter.handle();

        // First: no input channel -> must NOT report blocked.
        let (source, mut requests) = ChannelPermissionAdmissionSource::channel(2);
        let source = Arc::new(source);
        let cancellation = CancellationToken::new();
        let review_no_input = tokio::spawn({
            let source = Arc::clone(&source);
            let cancellation = cancellation.clone();
            async move {
                source
                    .review(
                        network_permission_request(),
                        PermissionAdmissionContext::new(cancellation),
                    )
                    .await
            }
        });
        #[derive(Clone, Default)]
        struct TestOscBuffer(Arc<std::sync::Mutex<Vec<u8>>>);
        impl TestOscBuffer {
            fn snapshot(&self) -> String {
                let guard = self.0.lock().expect("osc capture lock");
                String::from_utf8_lossy(&guard).into_owned()
            }
        }
        impl std::io::Write for TestOscBuffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .expect("osc capture lock")
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let osc_output = TestOscBuffer::default();
        let program_status =
            crate::program_status::ProgramStatusHandle::from_writer(osc_output.clone());

        let request = requests.recv().await.expect("request arrives");
        let mut output = Vec::new();
        review_request(
            request,
            None::<&mut UnusedReader>,
            &mut output,
            &cancellation,
            &handle,
            &program_status,
        )
        .await
        .expect("no-input review settles");
        let _ = review_no_input.await.expect("join");
        assert!(
            !log_path.exists(),
            "no-input denial must not emit a blocked Herdr state"
        );
        assert!(
            osc_output.snapshot().is_empty(),
            "no-input denial must not emit an OSC 7501 blocked state"
        );

        // Second: interactive input via duplex -> deterministically observes
        // `blocked` while waiting for the human answer, then `working` after `yes\n`.
        let review_interactive = tokio::spawn({
            let source = Arc::clone(&source);
            let cancellation = cancellation.clone();
            async move {
                source
                    .review(
                        network_permission_request(),
                        PermissionAdmissionContext::new(cancellation),
                    )
                    .await
            }
        });
        let request = requests.recv().await.expect("request arrives");
        let (mut writer, reader) = tokio::io::duplex(64);
        let review_task = tokio::spawn({
            let cancellation = cancellation.clone();
            let handle = handle.clone();
            let program_status = program_status.clone();
            async move {
                let mut input = BufReader::new(reader);
                let mut output = Vec::new();
                review_request(
                    request,
                    Some(&mut input),
                    &mut output,
                    &cancellation,
                    &handle,
                    &program_status,
                )
                .await
            }
        });

        let blocked_log = wait_for_log(&log_path, |log| {
            log.contains("--state blocked") && log.contains("Approval needed: curl")
        })
        .await;
        assert!(
            !blocked_log.contains("--state working"),
            "must remain blocked until user answers:\n{blocked_log}"
        );

        writer.write_all(b"yes\n").await.expect("write yes");
        review_task
            .await
            .expect("review task join")
            .expect("interactive review settles");
        let _ = review_interactive.await.expect("join");

        wait_for_log(&log_path, |log| log.contains("--state working")).await;
        reporter.release().await;

        let osc_text = osc_output.snapshot();
        let osc_blocked_pos = osc_text
            .find("\x1b]7501;state=blocked:kind=permission:app=merry:msg=")
            .expect("OSC 7501 blocked state should be emitted");
        let osc_working_pos = osc_text
            .find("\x1b]7501;state=working:app=merry\x1b\\")
            .expect("OSC 7501 working state should be emitted after approval");
        assert!(
            osc_blocked_pos < osc_working_pos,
            "OSC 7501 blocked must precede working:\n{osc_text:?}"
        );

        let log = std::fs::read_to_string(&log_path).expect("log written");
        let blocked_pos = log
            .find("--state blocked")
            .expect("blocked state should be recorded");
        let working_pos = log
            .find("--state working")
            .expect("working state should be recorded");
        assert!(
            blocked_pos < working_pos,
            "blocked must precede working:\n{log}"
        );
        assert!(
            log.lines()
                .last()
                .is_some_and(|line| line.starts_with("pane release-agent pane-run")),
            "expected release-agent at end:\n{log}"
        );
    }
}
