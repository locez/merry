//! End-to-end integration tests for the UniFFI interactive virtual-terminal TUI surface.

use crate::{
    HostProcessOutput, HostProcessOutputStream, HostProcessRequest, HostProcessRunner,
    HostProcessTerminalStatus, MerryFfiError, MerryTuiSession, OpenAiProtocolKind,
    ProcessExecutionResponder, ProviderConfig, TerminalColorSupport, TuiAutoFallback,
    TuiLaunchMode, TuiOutputSink, TuiPermissionMode, TuiProcessMode, TuiSessionConfig,
    TuiThemePreset, VirtualTerminalOptions,
};
use axum::{Router, body::Body, extract::State, http::header, response::Response, routing::post};
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::Notify};

#[derive(Default)]
struct OutputCapture {
    bytes: Mutex<Vec<u8>>,
    flushed: Notify,
}

impl OutputCapture {
    fn snapshot(&self) -> String {
        let guard = self.bytes.lock().expect("capture lock");
        String::from_utf8_lossy(&guard).into_owned()
    }

    async fn wait_until_contains(&self, needle: &str) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let notified = self.flushed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.snapshot().contains(needle) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for virtual terminal output to contain {needle:?}; got: {:?}",
                self.snapshot()
            )
        });
    }
}

impl TuiOutputSink for OutputCapture {
    fn on_output(&self, bytes: Vec<u8>) {
        self.bytes
            .lock()
            .expect("capture lock")
            .extend_from_slice(&bytes);
        self.flushed.notify_one();
    }
}

#[derive(Clone)]
struct MockTuiServer {
    replies: Arc<Mutex<VecDeque<String>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl MockTuiServer {
    async fn start(replies: Vec<String>) -> String {
        Self::start_recording(replies).await.0
    }

    async fn start_recording(replies: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let state = Self {
            replies: Arc::new(Mutex::new(VecDeque::from(replies))),
            requests: Arc::clone(&requests),
        };
        let app = Router::new()
            .route("/chat/completions", post(handle_chat))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock tui server");
        let addr = listener.local_addr().expect("mock addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), requests)
    }
}

async fn handle_chat(State(state): State<MockTuiServer>, body_text: String) -> Response {
    // Auxiliary TUI requests (such as background session-title generation) carry
    // no tool definitions; answer them without consuming scripted agent turns.
    let has_tools = serde_json::from_str::<serde_json::Value>(&body_text)
        .ok()
        .and_then(|v| {
            v.get("tools")
                .and_then(|t| t.as_array())
                .map(|a| !a.is_empty())
        })
        .unwrap_or(false);
    let body = if !has_tools {
        sse_text("Mock TUI Title")
    } else {
        state
            .requests
            .lock()
            .expect("requests lock")
            .push(body_text);
        state
            .replies
            .lock()
            .expect("replies lock")
            .pop_front()
            .unwrap_or_else(|| sse_text("fallback"))
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(body))
        .expect("SSE response")
}

fn sse_text(text: &str) -> String {
    let c1 = json!({
        "id": "chatcmpl-tui",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": "chatcmpl-tui",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn sse_run_process(command: &str) -> String {
    let args = json!({ "command": command, "cwd": null }).to_string();
    let c1 = json!({
        "id": "chatcmpl-proc",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": "call_proc_1",
                    "type": "function",
                    "function": { "name": merry::profiles::CODING_LOOP_PROCESS_TOOL, "arguments": args }
                }]
            },
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": "chatcmpl-proc",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls"
        }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn base_tui_config(
    workspace: &TempDir,
    state: &TempDir,
    base_url: String,
    process_mode: TuiProcessMode,
) -> TuiSessionConfig {
    TuiSessionConfig {
        workspace_root: workspace.path().to_string_lossy().into_owned(),
        state_dir: state.path().to_string_lossy().into_owned(),
        memory_dir: None,
        disable_durable_memory: true,
        workspace_writable: true,
        provider: ProviderConfig::OpenAiCompatible {
            api_key: "test-key".to_owned(),
            model: "mock-tui-model".to_owned(),
            base_url: Some(base_url),
            protocol: Some(OpenAiProtocolKind::ChatCompletions),
            context_window_tokens: Some(32_000),
            service_tier: None,
            proxy_policy: None,
            headers: None,
            extra_body_json: None,
            files_api_enabled: None,
        },
        provider_alias: Some("mock".to_owned()),
        generation: None,
        compaction_provider: None,
        approval_review_provider: None,
        mcp_servers: Vec::new(),
        theme_preset: Some(TuiThemePreset::TokyoNight),
        launch_mode: TuiLaunchMode::New,
        permission_mode: TuiPermissionMode::AlwaysApprove,
        auto_fallback: TuiAutoFallback::Ask,
        skip_workspace_trust: true,
        process_mode,
    }
}

fn terminal_options(cols: u16, rows: u16) -> VirtualTerminalOptions {
    VirtualTerminalOptions {
        cols,
        rows,
        color_support: Some(TerminalColorSupport::TrueColor),
        mouse_capture: Some(true),
        kitty_keyboard: Some(true),
        emit_program_status: Some(true),
        input_channel_capacity: Some(64),
    }
}

#[tokio::test]
async fn two_concurrent_tui_sessions_support_concurrent_wait_input_resize_and_clean_shutdown() {
    let ws_a = TempDir::new().expect("ws_a");
    let state_a = TempDir::new().expect("state_a");
    let ws_b = TempDir::new().expect("ws_b");
    let state_b = TempDir::new().expect("state_b");

    let url_a = MockTuiServer::start(vec![sse_text("ALPHA_REPLY_OK")]).await;
    let url_b = MockTuiServer::start(vec![sse_text("BETA_REPLY_OK")]).await;

    let cap_a = Arc::new(OutputCapture::default());
    let cap_b = Arc::new(OutputCapture::default());

    let session_a = MerryTuiSession::spawn(
        base_tui_config(&ws_a, &state_a, url_a, TuiProcessMode::Disabled),
        terminal_options(90, 28),
        cap_a.clone(),
        None,
        None,
    )
    .expect("spawn session_a");
    let session_b = MerryTuiSession::spawn(
        base_tui_config(&ws_b, &state_b, url_b, TuiProcessMode::Disabled),
        terminal_options(100, 32),
        cap_b.clone(),
        None,
        None,
    )
    .expect("spawn session_b");

    // Start awaiting `wait()` concurrently BEFORE sending input/resize/shutdown,
    // and abort one waiter to prove cancelling a `wait()` future never drops
    // the underlying TUI session or causes later `wait()` calls to return early.
    let aborted_wait = {
        let s = Arc::clone(&session_a);
        tokio::spawn(async move { s.wait().await })
    };
    tokio::task::yield_now().await;
    aborted_wait.abort();
    let _ = aborted_wait.await;
    assert!(
        !session_a.is_shutdown(),
        "cancelling a wait() future must not trigger session shutdown"
    );

    let wait_a_1 = {
        let s = Arc::clone(&session_a);
        tokio::spawn(async move { s.wait().await })
    };
    let wait_a_2 = {
        let s = Arc::clone(&session_a);
        tokio::spawn(async move { s.wait().await })
    };

    cap_a.wait_until_contains("\x1b]7501;state=idle").await;
    cap_b.wait_until_contains("\x1b]7501;state=idle").await;
    // The provider declares a 32_000-token window for a model outside the
    // bundled catalog: the header shows that window, not the catalog fallback,
    // before any usage is reported.
    assert!(
        cap_a.snapshot().contains("ctx 30.4k"),
        "header should show the provider-declared effective window"
    );

    session_a.resize(110, 34);
    session_a
        .send_input(b"hello alpha\r".to_vec())
        .expect("send alpha");
    session_b
        .send_input(b"hello beta\r".to_vec())
        .expect("send beta");

    cap_a.wait_until_contains("ALPHA_REPLY_OK").await;
    cap_b.wait_until_contains("BETA_REPLY_OK").await;
    assert!(!cap_a.snapshot().contains("BETA_REPLY_OK"));
    assert!(!cap_b.snapshot().contains("ALPHA_REPLY_OK"));

    session_a.shutdown();
    session_b.shutdown();
    assert!(session_a.is_shutdown());
    assert_eq!(
        session_a.send_input(b"x".to_vec()),
        Err(MerryFfiError::TerminalClosed)
    );

    wait_a_1.await.expect("join a1").expect("wait a1 ok");
    wait_a_2.await.expect("join a2").expect("wait a2 ok");
    // Repeated wait after exit stays idempotent.
    session_a.wait().await.expect("third wait ok");
    session_b.wait().await.expect("wait b ok");

    assert!(cap_a.snapshot().contains("\x1b]7501;state=clear\x1b\\"));
    assert!(cap_b.snapshot().contains("\x1b]7501;state=clear\x1b\\"));
}

struct RecordingHostRunner {
    commands: Mutex<Vec<Vec<String>>>,
    extra_commands: Vec<String>,
}

impl RecordingHostRunner {
    fn new(extra_commands: Vec<String>) -> Self {
        Self {
            commands: Mutex::new(Vec::new()),
            extra_commands,
        }
    }
}

impl HostProcessRunner for RecordingHostRunner {
    fn start(&self, request: HostProcessRequest, responder: Arc<ProcessExecutionResponder>) {
        self.commands
            .lock()
            .expect("commands lock")
            .push(request.argv);
        responder.emit_output(
            HostProcessOutputStream::Stdout,
            b"HOST_RUNNER_BRIDGED_OUTPUT\n".to_vec(),
        );
        responder.complete(HostProcessOutput {
            status: HostProcessTerminalStatus::Exited { code: 0 },
            stdout: Vec::new(),
            stdout_truncated: false,
            stderr: Vec::new(),
            stderr_truncated: false,
        });
    }

    fn cancel(&self, _request_id: String) {}

    fn extra_commands(&self) -> Vec<String> {
        self.extra_commands.clone()
    }
}

async fn run_host_callback_turn(
    extra_commands: Vec<String>,
    replies: Vec<String>,
    input: &[u8],
    expected_output: &str,
) -> (Vec<Vec<String>>, Vec<String>) {
    let ws = TempDir::new().expect("ws");
    let state = TempDir::new().expect("state");
    let (base_url, requests) = MockTuiServer::start_recording(replies).await;

    let capture = Arc::new(OutputCapture::default());
    let runner = Arc::new(RecordingHostRunner::new(extra_commands));
    let session = MerryTuiSession::spawn(
        base_tui_config(&ws, &state, base_url, TuiProcessMode::HostCallback),
        terminal_options(100, 30),
        capture.clone(),
        Some(runner.clone()),
        None,
    )
    .expect("spawn tui with host process runner");

    capture.wait_until_contains("\x1b]7501;state=idle").await;
    session.send_input(input.to_vec()).expect("send prompt");
    capture.wait_until_contains(expected_output).await;

    let recorded_argv = runner.commands.lock().expect("commands").clone();
    let recorded_requests = requests.lock().expect("requests lock").clone();

    session.shutdown();
    session.wait().await.expect("clean shutdown");

    (recorded_argv, recorded_requests)
}

#[tokio::test]
async fn tui_session_delegates_shell_tool_to_host_process_runner_without_os_spawn() {
    let (recorded, _requests) = run_host_callback_turn(
        Vec::new(),
        vec![sse_run_process("uname -a"), sse_text("HOST_SHELL_DONE")],
        b"run uname\r",
        "HOST_SHELL_DONE",
    )
    .await;

    assert!(
        !recorded.is_empty(),
        "HostProcessRunner must have received the shell tool call"
    );
    assert!(
        recorded
            .iter()
            .any(|argv| argv.iter().any(|arg| arg.contains("uname"))),
        "expected uname command in host runner argv, got {recorded:?}"
    );
}

#[tokio::test]
async fn tui_session_propagates_host_runner_extra_commands_into_model_capabilities() {
    let (_recorded_argv, recorded_requests) = run_host_callback_turn(
        vec![
            "rootshell_custom_cmd".to_owned(),
            "rg".to_owned(),
            "fd".to_owned(),
        ],
        vec![sse_text("EXTRA_COMMANDS_SEEN")],
        b"inspect tools\r",
        "EXTRA_COMMANDS_SEEN",
    )
    .await;

    assert!(
        !recorded_requests.is_empty(),
        "expected at least one agent chat request"
    );
    let request_json: serde_json::Value =
        serde_json::from_str(&recorded_requests[0]).expect("valid chat request JSON");
    let prompt_text = request_json["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter_map(|msg| msg.get("content").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        prompt_text.contains("<merry_project_capabilities>"),
        "expected merry_project_capabilities in model request: {prompt_text}"
    );
    assert!(
        prompt_text.contains(
            "Host shell extra commands (not managed by `PATH`): `fd`, `rg`, `rootshell_custom_cmd`."
        ),
        "expected normalized HostProcessRunner extra_commands in model prompt: {prompt_text}"
    );
    assert!(
        prompt_text.contains("without checking `which` or `PATH`")
            || prompt_text.contains("without checking `Get-Command` or `PATH`"),
        "expected direct-invocation guidance in model prompt: {prompt_text}"
    );
}

#[test]
fn tui_session_rejects_invalid_provider_proxy_policy_before_spawning() {
    let ws = TempDir::new().expect("ws");
    let state = TempDir::new().expect("state");
    let mut config = base_tui_config(
        &ws,
        &state,
        "http://127.0.0.1:9/v1".to_owned(),
        TuiProcessMode::Disabled,
    );
    config.provider = ProviderConfig::OpenAiCompatible {
        api_key: "test-key".to_owned(),
        model: "mock-tui-model".to_owned(),
        base_url: Some("http://127.0.0.1:9/v1".to_owned()),
        protocol: Some(OpenAiProtocolKind::ChatCompletions),
        context_window_tokens: None,
        service_tier: None,
        proxy_policy: Some(crate::ProxyPolicy::Explicit {
            url: "ftp://127.0.0.1:21".to_owned(),
        }),
        headers: None,
        extra_body_json: None,
        files_api_enabled: None,
    };

    let capture = Arc::new(OutputCapture::default());
    let err = MerryTuiSession::spawn(config, terminal_options(80, 24), capture, None, None)
        .err()
        .expect("invalid proxy policy should fail spawn");
    assert!(matches!(
        err,
        crate::MerryFfiError::Diagnostic {
            domain: crate::MerryErrorDomainKind::Config,
            ..
        }
    ));

    let mut invalid_alias_config = base_tui_config(
        &ws,
        &state,
        "http://127.0.0.1:9/v1".to_owned(),
        TuiProcessMode::Disabled,
    );
    invalid_alias_config.provider_alias = Some("Invalid Alias!".to_owned());
    let alias_err = MerryTuiSession::spawn(
        invalid_alias_config,
        terminal_options(80, 24),
        Arc::new(OutputCapture::default()),
        None,
        None,
    )
    .err()
    .expect("invalid provider_alias should fail spawn");
    assert!(matches!(
        alias_err,
        crate::MerryFfiError::Diagnostic {
            domain: crate::MerryErrorDomainKind::Config,
            ..
        }
    ));
}

#[test]
fn tui_session_validates_chatgpt_plan_token_provider_presence() {
    struct StaticHostTokenProvider;
    impl crate::HostBearerTokenProvider for StaticHostTokenProvider {
        fn start(
            &self,
            _request: crate::HostBearerTokenRequest,
            responder: Arc<crate::BearerTokenResponder>,
        ) {
            responder.resolve("tok-valid".to_owned());
        }
        fn cancel(&self, _request_id: String) {}
    }

    let ws = TempDir::new().expect("ws");
    let state = TempDir::new().expect("state");
    let mut chatgpt_config = base_tui_config(
        &ws,
        &state,
        "http://127.0.0.1:9/v1".to_owned(),
        TuiProcessMode::Disabled,
    );
    chatgpt_config.provider = ProviderConfig::ChatGptPlan {
        model: "gpt-5.4".to_owned(),
        base_url: Some("http://127.0.0.1:9/v1".to_owned()),
        context_window_tokens: None,
        service_tier: None,
        proxy_policy: None,
        files_api_enabled: None,
    };

    let missing_err = MerryTuiSession::spawn(
        chatgpt_config,
        terminal_options(80, 24),
        Arc::new(OutputCapture::default()),
        None,
        None,
    )
    .err()
    .expect("ChatGptPlan without token_provider must fail");
    assert!(matches!(
        missing_err,
        crate::MerryFfiError::Diagnostic {
            domain: crate::MerryErrorDomainKind::Config,
            ..
        }
    ));

    let extra_err = MerryTuiSession::spawn(
        base_tui_config(
            &ws,
            &state,
            "http://127.0.0.1:9/v1".to_owned(),
            TuiProcessMode::Disabled,
        ),
        terminal_options(80, 24),
        Arc::new(OutputCapture::default()),
        None,
        Some(Arc::new(StaticHostTokenProvider)),
    )
    .err()
    .expect("token_provider without ChatGptPlan must fail");
    assert!(matches!(
        extra_err,
        crate::MerryFfiError::Diagnostic {
            domain: crate::MerryErrorDomainKind::Config,
            ..
        }
    ));
}

#[test]
fn tui_session_config_to_merry_forwards_valid_and_rejects_invalid_provider_extensions() {
    use std::collections::HashMap;

    let ws = TempDir::new().expect("ws");
    let state = TempDir::new().expect("state");
    let config_with = |headers, extra_body_json| {
        let mut config = base_tui_config(
            &ws,
            &state,
            "http://127.0.0.1:9/v1".to_owned(),
            TuiProcessMode::Disabled,
        );
        config.provider = ProviderConfig::OpenAiCompatible {
            api_key: "test-key".to_owned(),
            model: "mock-tui-model".to_owned(),
            base_url: Some("http://127.0.0.1:9/v1".to_owned()),
            protocol: Some(OpenAiProtocolKind::ChatCompletions),
            context_window_tokens: None,
            service_tier: None,
            proxy_policy: None,
            headers,
            extra_body_json,
            files_api_enabled: None,
        };
        config
    };

    config_with(
        Some(HashMap::from([(
            "X-Session-Id".to_owned(),
            "${session_id}".to_owned(),
        )])),
        Some(r#"{"metadata":{"tenant":"acme"}}"#.to_owned()),
    )
    .to_merry(None, None)
    .expect("valid TUI provider extensions should convert cleanly");

    for (headers, extra_body_json) in [
        (Some(HashMap::from([("Host".into(), "evil".into())])), None),
        (None, Some("not-json".to_owned())),
    ] {
        let err = config_with(headers, extra_body_json)
            .to_merry(None, None)
            .err()
            .expect("invalid TUI provider extension must fail");
        assert!(matches!(
            err,
            crate::MerryFfiError::Diagnostic {
                domain: crate::MerryErrorDomainKind::Config,
                ..
            }
        ));
    }
}

#[test]
fn tui_session_config_wires_files_api_enabled_and_gemini() {
    let (ws, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let u = Some("http://127.0.0.1:9/v1".to_owned());
    let check = |c: &TuiSessionConfig, on: bool| {
        let p = c
            .to_merry(None, None)
            .unwrap()
            .provider()
            .primary_provider()
            .unwrap();
        assert_eq!(p.file_store().is_some(), on);
    };
    for on in [true, false] {
        let mut c = base_tui_config(
            &ws,
            &state,
            "http://127.0.0.1:9/v1".into(),
            TuiProcessMode::Disabled,
        );
        if let ProviderConfig::OpenAiCompatible {
            ref mut files_api_enabled,
            ref mut protocol,
            ..
        } = c.provider
        {
            *protocol = Some(OpenAiProtocolKind::Responses);
            *files_api_enabled = Some(on);
        }
        check(&c, on);
        c.provider = ProviderConfig::Anthropic {
            api_key: "sk".into(),
            model: "claude-sonnet-4-5".into(),
            base_url: u.clone(),
            context_window_tokens: None,
            speed: None,
            proxy_policy: None,
            headers: None,
            extra_body_json: None,
            files_api_enabled: Some(on),
        };
        check(&c, on);
        #[cfg(feature = "gemini")]
        {
            c.provider = ProviderConfig::Gemini {
                api_key: "AIza".into(),
                model: "gemini-2.5-pro".into(),
                base_url: u.clone(),
                thinking_budget: Some(512),
                context_window_tokens: None,
                proxy_policy: None,
                headers: None,
                extra_body_json: None,
                files_api_enabled: Some(on),
            };
            check(&c, on);
        }
    }
}
