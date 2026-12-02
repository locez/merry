use super::{
    HeadlessDecision, HeadlessReviewContext, NO_REVIEW_INPUT_REASON, parse_decision,
    read_headless_decision, review_request,
};
use crate::permission_prompt::{
    PermissionOptionAction, PermissionReviewPresentation, PermissionReviewView,
    PermissionSandboxSummary, build_permission_options,
};
use merry::events::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
use merry::permissions::{
    ApprovalScope, ChannelPermissionAdmissionSource, PermissionAdmissionContext,
    PermissionAdmissionDecision, PermissionAdmissionSource, PermissionRequest,
    parse_permission_request,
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

fn low_risk_session_view() -> PermissionReviewView {
    let mut view = PermissionReviewView::from_plain_text("id-low".to_owned(), String::new());
    view.allows_session_scope = true;
    view.options = build_permission_options(&[], true, false);
    view
}

fn high_risk_once_only_view() -> PermissionReviewView {
    let mut view = PermissionReviewView::from_plain_text("id-high".to_owned(), String::new());
    view.allows_session_scope = false;
    view.is_high_risk = true;
    view.options = build_permission_options(&[], false, true);
    view
}

#[test]
fn command_line_decision_honors_safe_defaults_scopes_and_notes() {
    let low = low_risk_session_view();
    assert_eq!(
        parse_decision("", &low),
        Ok(HeadlessDecision::Approve {
            scope: ApprovalScope::Once,
            persist_workspace: false,
            note: None,
        })
    );
    assert_eq!(
        parse_decision("2 allow docs lookup", &low),
        Ok(HeadlessDecision::Approve {
            scope: ApprovalScope::Session,
            persist_workspace: false,
            note: Some("allow docs lookup".to_owned()),
        })
    );
    assert_eq!(
        parse_decision("s: allow github", &low),
        Ok(HeadlessDecision::Approve {
            scope: ApprovalScope::Session,
            persist_workspace: false,
            note: Some("allow github".to_owned()),
        })
    );
    assert_eq!(
        parse_decision("n use offline fixtures", &low),
        Ok(HeadlessDecision::Deny {
            note: Some("use offline fixtures".to_owned()),
        })
    );
    assert_eq!(
        parse_decision("3: don't call external API", &low),
        Ok(HeadlessDecision::Deny {
            note: Some("don't call external API".to_owned()),
        })
    );
    assert!(parse_decision("w", &low).is_err());
    assert!(parse_decision("maybe", &low).is_err());
    let oversized = format!("1 {}", "a".repeat(2049));
    assert!(parse_decision(&oversized, &low).is_err());
    assert!(parse_decision("1 bad\u{0007}bell", &low).is_err());

    let high = high_risk_once_only_view();
    assert_eq!(
        parse_decision("", &high),
        Ok(HeadlessDecision::Deny { note: None })
    );
    assert_eq!(
        parse_decision("1 verified clean tree", &high),
        Ok(HeadlessDecision::Approve {
            scope: ApprovalScope::Once,
            persist_workspace: false,
            note: Some("verified clean tree".to_owned()),
        })
    );
    assert_eq!(
        parse_decision("2", &high),
        Ok(HeadlessDecision::Deny { note: None })
    );
    assert!(parse_decision("s", &high).is_err());
    assert!(parse_decision("3", &high).is_err());
    assert_eq!(
        high.options[high.default_option_index()].action,
        PermissionOptionAction::Deny
    );
}

#[tokio::test]
async fn command_line_review_reprompts_invalid_input_then_accepts() {
    let cancellation = CancellationToken::new();
    let view = low_risk_session_view();
    let mut input = BufReader::new(Cursor::new(b"maybe\nyes allow cargo\n".to_vec()));
    let mut output = Vec::new();

    let decision = read_headless_decision(&mut input, &mut output, &view, &cancellation)
        .await
        .expect("headless input should be readable");

    assert_eq!(
        decision,
        HeadlessDecision::Approve {
            scope: ApprovalScope::Once,
            persist_workspace: false,
            note: Some("allow cargo".to_owned()),
        }
    );
    let prompt = String::from_utf8(output).expect("prompt output should be UTF-8");
    assert!(prompt.contains("Invalid choice."), "{prompt}");
}

#[tokio::test]
async fn command_line_review_defaults_to_deny_at_eof_and_honors_cancellation() {
    let cancellation = CancellationToken::new();
    let view = low_risk_session_view();
    let mut input = BufReader::new(Cursor::new(Vec::<u8>::new()));
    let mut output = Vec::new();
    assert_eq!(
        read_headless_decision(&mut input, &mut output, &view, &cancellation)
            .await
            .expect("EOF should be handled"),
        HeadlessDecision::InputEnded
    );

    cancellation.cancel();
    let mut input = BufReader::new(Cursor::new(b"yes\n".to_vec()));
    assert_eq!(
        read_headless_decision(&mut input, &mut output, &view, &cancellation)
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
    let herdr = crate::herdr::HerdrHandle::disabled();
    let program_status = crate::program_status::ProgramStatusHandle::disabled();
    let context = HeadlessReviewContext {
        cancellation: &cancellation,
        herdr: &herdr,
        program_status: &program_status,
        presentation: PermissionReviewPresentation::new(
            Some(PermissionSandboxSummary::WorkspaceReadWrite),
            true,
        ),
        workspace_persistence: None,
    };
    review_request(request, None::<&mut UnusedReader>, &mut output, &context)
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
        prompt.contains("Sandbox: workspace (rw)"),
        "headless prompt should display active sandbox badge: {prompt}"
    );
    assert!(
        prompt.contains("No input channel for permission review"),
        "the operator should be told why the request was denied unanswered: {prompt}"
    );
}

#[tokio::test]
async fn review_over_an_available_channel_forwards_scope_and_note() {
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
    let allows_session = request.request().allows_session_scope();
    let raw_input = if allows_session {
        b"2 allow docs for session\n".to_vec()
    } else {
        // Without shell AST parsing (`--no-default-features`), shell commands
        // fail closed as UnparseableShell (once-only): verify `s` is rejected
        // and `1` still forwards Once + user_note.
        b"s\n1 allow docs once\n".to_vec()
    };
    let mut input = BufReader::new(Cursor::new(raw_input));
    let mut output = Vec::new();
    let herdr = crate::herdr::HerdrHandle::disabled();
    let program_status = crate::program_status::ProgramStatusHandle::disabled();
    let context = HeadlessReviewContext {
        cancellation: &cancellation,
        herdr: &herdr,
        program_status: &program_status,
        presentation: PermissionReviewPresentation::new(
            Some(PermissionSandboxSummary::WorkspaceReadWrite),
            true,
        ),
        workspace_persistence: None,
    };
    review_request(request, Some(&mut input), &mut output, &context)
        .await
        .expect("an answered review should settle the request");

    let decision = review
        .await
        .expect("review task should join")
        .expect("review should resolve");
    match decision {
        PermissionAdmissionDecision::Approved(review) if allows_session => {
            assert_eq!(review.approval_scope(), ApprovalScope::Session);
            assert_eq!(review.user_note(), Some("allow docs for session"));
        }
        PermissionAdmissionDecision::Approved(review) => {
            assert_eq!(review.approval_scope(), ApprovalScope::Once);
            assert_eq!(review.user_note(), Some("allow docs once"));
            let prompt = String::from_utf8(output).expect("prompt output should be UTF-8");
            assert!(
                prompt.contains("Session scope is disabled"),
                "once-only prompt should reject session scope: {prompt}"
            );
        }
        other => panic!("expected approval with note, got {other:?}"),
    }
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

    async fn wait_for_log(log_path: &std::path::Path, predicate: impl Fn(&str) -> bool) -> String {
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
    let reporter =
        crate::herdr::HerdrReporter::with_env(env, Duration::from_secs(2), Duration::from_secs(2));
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
    let context = HeadlessReviewContext {
        cancellation: &cancellation,
        herdr: &handle,
        program_status: &program_status,
        presentation: PermissionReviewPresentation::default(),
        workspace_persistence: None,
    };
    review_request(request, None::<&mut UnusedReader>, &mut output, &context)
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
            let context = HeadlessReviewContext {
                cancellation: &cancellation,
                herdr: &handle,
                program_status: &program_status,
                presentation: PermissionReviewPresentation::default(),
                workspace_persistence: None,
            };
            review_request(request, Some(&mut input), &mut output, &context).await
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

#[tokio::test]
async fn headless_workspace_choice_persists_to_state_dir_and_honors_redlines() {
    use super::HeadlessWorkspacePersistence;
    use crate::permission_prompt::build_permission_options_with_workspace;
    use crate::workspace_permissions::WorkspacePermissionsStore;
    use merry::paths::HostPathPolicy;
    use merry::permissions::CapabilityPolicy;

    let mut ws_view = PermissionReviewView::from_plain_text("id-ws".to_owned(), String::new());
    ws_view.allows_session_scope = true;
    ws_view.allows_workspace_persistence = true;
    ws_view.options = build_permission_options_with_workspace(&[], true, true, false);
    assert_eq!(
        parse_decision("3 allow docs for repo", &ws_view),
        Ok(HeadlessDecision::Approve {
            scope: ApprovalScope::Session,
            persist_workspace: true,
            note: Some("allow docs for repo".to_owned()),
        })
    );
    assert_eq!(
        parse_decision("w: persist net", &ws_view),
        Ok(HeadlessDecision::Approve {
            scope: ApprovalScope::Session,
            persist_workspace: true,
            note: Some("persist net".to_owned()),
        })
    );
    assert_eq!(
        parse_decision("4", &ws_view),
        Ok(HeadlessDecision::Deny { note: None })
    );

    // End-to-end headless persistence into workspace-permissions.json without touching repo.
    let fixture = tempfile::tempdir().expect("tempdir");
    let workspace = fixture.path().join("workspace");
    let state_dir = fixture.path().join("state");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let store = WorkspacePermissionsStore::in_state_dir(&state_dir);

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

    let request = requests.recv().await.expect("request arrives");
    let allows_ws = request.request().allows_workspace_persistence();
    let raw_input = if allows_ws {
        b"w allow docs lookup\n".to_vec()
    } else {
        b"w\n1 allow once\n".to_vec()
    };
    let mut input = BufReader::new(Cursor::new(raw_input));
    let mut output = Vec::new();
    let herdr = crate::herdr::HerdrHandle::disabled();
    let program_status = crate::program_status::ProgramStatusHandle::disabled();
    let persistence = HeadlessWorkspacePersistence {
        store: store.clone(),
        workspace_root: workspace.clone(),
        host_path_policy: HostPathPolicy::new(),
    };
    let context = HeadlessReviewContext {
        cancellation: &cancellation,
        herdr: &herdr,
        program_status: &program_status,
        presentation: PermissionReviewPresentation::new(
            Some(PermissionSandboxSummary::WorkspaceReadWrite),
            true,
        )
        .with_workspace_persistence(true),
        workspace_persistence: Some(&persistence),
    };
    review_request(request, Some(&mut input), &mut output, &context)
        .await
        .expect("review settles");
    let decision = review.await.expect("join").expect("resolved");
    assert!(matches!(decision, PermissionAdmissionDecision::Approved(_)));
    assert_eq!(
        std::fs::read_dir(&workspace).expect("read repo").count(),
        0,
        "headless persistence must never write into project repository"
    );
    if allows_ws {
        let loaded = store.load_for_workspace(&workspace).expect("load saved");
        assert_eq!(loaded.network, Some(CapabilityPolicy::Allow));
        assert_eq!(loaded.review_notes, vec!["allow docs lookup".to_owned()]);
    } else {
        let prompt = String::from_utf8(output).expect("utf8");
        assert!(
            prompt.contains("Workspace persistence is disabled"),
            "{prompt}"
        );
    }
}
