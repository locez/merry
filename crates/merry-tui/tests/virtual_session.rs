//! End-to-end integration test verifying multiple concurrent [`TuiSession`]
//! instances running inside one process over virtual terminals and real
//! HTTP OpenAI-compatible provider transport.

use merry::{
    process::{
        ProcessActionIntent, ProcessExitStatus, ProcessRunner, ProcessRunnerContext,
        ProcessRunnerError, ProcessRunnerFuture, ProcessRunnerOutput,
    },
    providers::OpenAiProtocol,
};
use merry_tui::{
    PermissionMode, TuiConfig, TuiProcessConfig, TuiProviderConfig, TuiSession, TuiUiConfig,
    VirtualInputError, VirtualOutputSink, VirtualTerminalConfig,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default)]
struct ScreenCapture {
    bytes: Arc<Mutex<Vec<u8>>>,
    flushed: Arc<Notify>,
}

impl ScreenCapture {
    fn sink(&self) -> VirtualOutputSink {
        let bytes = Arc::clone(&self.bytes);
        let flushed = Arc::clone(&self.flushed);
        VirtualOutputSink::from_callback(move |chunk| {
            bytes
                .lock()
                .expect("capture lock")
                .extend_from_slice(&chunk);
            flushed.notify_one();
        })
    }

    fn snapshot(&self) -> String {
        let guard = self.bytes.lock().expect("capture lock");
        String::from_utf8_lossy(&guard).into_owned()
    }

    fn snapshot_from(&self, byte_offset: usize) -> String {
        let guard = self.bytes.lock().expect("capture lock");
        let slice = guard.get(byte_offset..).unwrap_or_default();
        String::from_utf8_lossy(slice).into_owned()
    }

    fn byte_len(&self) -> usize {
        self.bytes.lock().expect("capture lock").len()
    }

    async fn wait_until_contains(&self, needle: &str) {
        self.wait_until_contains_after(0, needle).await;
    }

    async fn wait_until_contains_after(&self, byte_offset: usize, needle: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let notified = self.flushed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.snapshot_from(byte_offset).contains(needle) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for virtual terminal output after offset {byte_offset} to contain {needle:?}; got: {:?}",
                self.snapshot_from(byte_offset)
            )
        });
    }
}

#[derive(Clone)]
struct TaggingShellRunner {
    tag: String,
    commands: Arc<Mutex<Vec<Vec<String>>>>,
}

impl TaggingShellRunner {
    fn new(tag: &str) -> Self {
        Self {
            tag: tag.to_owned(),
            commands: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn recorded_commands(&self) -> Vec<Vec<String>> {
        self.commands.lock().expect("commands lock").clone()
    }
}

impl ProcessRunner for TaggingShellRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        let tag = self.tag.clone();
        let commands = Arc::clone(&self.commands);
        Box::pin(async move {
            if context.cancellation_token().is_cancelled() {
                return Err(ProcessRunnerError::Cancelled);
            }
            commands
                .lock()
                .expect("commands lock")
                .push(intent.argv().to_vec());
            ProcessRunnerOutput::new(
                &intent,
                ProcessExitStatus::Exited(0),
                format!("shell-output-from-{tag}\n"),
                false,
                String::new(),
                false,
            )
            .map_err(|error| ProcessRunnerError::infrastructure(error.to_string()))
        })
    }
}

/// Minimal HTTP/1.1 mock OpenAI Chat Completions SSE server that serves
/// independent sessions concurrently:
/// - Requests without tool results trigger a `run_shell` tool call tagged with
///   the session's prompt marker (`ALPHA` or `BETA`).
/// - Requests carrying the shell output reply with a deterministic final answer.
struct MockOpenAiServer {
    base_url: String,
    recorded_models: Arc<Mutex<Vec<String>>>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl MockOpenAiServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let recorded_models = Arc::new(Mutex::new(Vec::new()));
        let server_models = Arc::clone(&recorded_models);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    _ = server_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            break;
                        };
                        connections.spawn(handle_http_connection(stream, Arc::clone(&server_models)));
                    }
                    Some(_) = connections.join_next(), if !connections.is_empty() => {}
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            recorded_models,
            cancel,
            task,
        }
    }

    fn recorded_models(&self) -> Vec<String> {
        self.recorded_models.lock().expect("models lock").clone()
    }

    async fn shutdown(self) {
        self.cancel.cancel();
        let _ = self.task.await;
    }
}

async fn handle_http_connection(mut stream: TcpStream, recorded_models: Arc<Mutex<Vec<String>>>) {
    let Ok((request_line, body)) = read_http_request(&mut stream).await else {
        return;
    };
    if request_line.starts_with("GET /v1/models") {
        let json = serde_json::json!({
            "data": [
                { "id": "gpt-catalog-alpha", "owned_by": "mock" },
                { "id": "gpt-catalog-beta", "owned_by": "mock" }
            ]
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            json.len(),
            json
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }

    let requested_model = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| value.get("model")?.as_str().map(str::to_owned));
    if let Some(model) = requested_model.as_ref() {
        recorded_models
            .lock()
            .expect("models lock")
            .push(model.clone());
    }

    if body.contains("MODEL_SWITCH_PING") {
        let model = requested_model.as_deref().unwrap_or("unknown");
        let text = format!("replied-for-{model}");
        let chunk = serde_json::json!({
            "id": "chatcmpl-model-switch",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": text },
                "finish_reason": null
            }]
        });
        let finish = serde_json::json!({
            "id": "chatcmpl-model-switch",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }]
        });
        let sse_body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }

    let is_alpha = body.contains("ALPHA");
    let tag = if is_alpha { "alpha" } else { "beta" };
    let expected_shell_output = format!("shell-output-from-{tag}");

    let sse_body = if body.contains(&expected_shell_output) {
        let text = format!("done-{tag}-utf8-✓");
        let chunk = serde_json::json!({
            "id": format!("chatcmpl-{tag}-final"),
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": text },
                "finish_reason": null
            }]
        });
        let finish = serde_json::json!({
            "id": format!("chatcmpl-{tag}-final"),
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }]
        });
        format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
    } else {
        let args = serde_json::json!({
            "command": format!("echo {tag}-check"),
            "cwd": null
        })
        .to_string();
        let chunk = serde_json::json!({
            "id": format!("chatcmpl-{tag}-tool"),
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": format!("call-{tag}-1"),
                        "type": "function",
                        "function": {
                            "name": merry::coding::CODING_LOOP_PROCESS_TOOL,
                            "arguments": args
                        }
                    }]
                },
                "finish_reason": null
            }]
        });
        let finish = serde_json::json!({
            "id": format!("chatcmpl-{tag}-tool"),
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "tool_calls"
            }]
        });
        format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
    };

    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        sse_body.len(),
        sse_body
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn read_http_request(stream: &mut TcpStream) -> std::io::Result<(String, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok((String::new(), String::new()));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]);
    let request_line = headers.lines().next().unwrap_or_default().to_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok((
        request_line,
        String::from_utf8_lossy(&buf[header_end..]).into_owned(),
    ))
}

#[tokio::test]
async fn concurrent_virtual_tui_sessions_run_independently_over_http_and_custom_shells() {
    let server = MockOpenAiServer::start().await;
    let temp = tempfile::tempdir().expect("tempdir");

    let ws_a = temp.path().join("ws-alpha");
    let state_a = temp.path().join("state-alpha");
    let mem_a = temp.path().join("mem-alpha");
    std::fs::create_dir_all(&ws_a).expect("ws-alpha");

    let ws_b = temp.path().join("ws-beta");
    let state_b = temp.path().join("state-beta");
    std::fs::create_dir_all(&ws_b).expect("ws-beta");

    let shell_a = TaggingShellRunner::new("alpha");
    let shell_b = TaggingShellRunner::new("beta");

    let provider_a = TuiProviderConfig::openai_compatible(
        "sk-alpha-test",
        Some(&server.base_url),
        OpenAiProtocol::ChatCompletions,
        "gpt-test-alpha",
    )
    .expect("provider alpha")
    .with_alias("alpha")
    .expect("alias alpha");
    let provider_b = TuiProviderConfig::openai_compatible(
        "sk-beta-test",
        Some(&server.base_url),
        OpenAiProtocol::ChatCompletions,
        "gpt-test-beta",
    )
    .expect("provider beta")
    .with_alias("beta")
    .expect("alias beta");

    let config_a = TuiConfig::new(&ws_a, &state_a, provider_a)
        .with_memory_dir(&mem_a)
        .with_process(TuiProcessConfig::from_runner(Arc::new(shell_a.clone())))
        .with_permission_mode(PermissionMode::AlwaysApprove);
    let config_b = TuiConfig::new(&ws_b, &state_b, provider_b)
        .without_durable_memory()
        .with_process(TuiProcessConfig::from_runner(Arc::new(shell_b.clone())))
        .with_permission_mode(PermissionMode::AlwaysApprove);

    let capture_a = ScreenCapture::default();
    let capture_b = ScreenCapture::default();

    let session_a = TuiSession::spawn_virtual(
        config_a,
        VirtualTerminalConfig::new(100, 30),
        capture_a.sink(),
    )
    .expect("spawn session alpha");
    let session_b = TuiSession::spawn_virtual(
        config_b,
        VirtualTerminalConfig::new(90, 26),
        capture_b.sink(),
    )
    .expect("spawn session beta");

    // Both sessions reach idle independently.
    capture_a
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;
    capture_b
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;

    // Resize session B independently while feeding UTF-8 input to both sessions.
    session_b.resize(110, 34);
    assert_eq!(session_b.handle().size().width, 110);
    assert_eq!(session_a.handle().size().width, 100);

    session_a
        .send_input("你好 ALPHA\r".as_bytes())
        .expect("send alpha");
    session_b
        .send_input("你好 BETA\r".as_bytes())
        .expect("send beta");

    capture_a.wait_until_contains("done-alpha-utf8-✓").await;
    capture_b.wait_until_contains("done-beta-utf8-✓").await;
    capture_a
        .wait_until_contains("\x1b]7501;state=done:app=merry\x1b\\")
        .await;
    capture_b
        .wait_until_contains("\x1b]7501;state=done:app=merry\x1b\\")
        .await;

    // Each custom shell runner received only its own session's command.
    let cmds_a = shell_a.recorded_commands();
    let cmds_b = shell_b.recorded_commands();
    assert_eq!(cmds_a.len(), 1, "alpha shell calls: {cmds_a:?}");
    assert_eq!(cmds_b.len(), 1, "beta shell calls: {cmds_b:?}");
    assert!(cmds_a[0].iter().any(|arg| arg.contains("alpha-check")));
    assert!(cmds_b[0].iter().any(|arg| arg.contains("beta-check")));

    // Storage & durable memory remained strictly isolated per session.
    assert!(state_a.join("sessions").is_dir());
    assert!(mem_a.join("global").is_dir());
    assert!(!state_a.join("memory").exists());
    assert!(state_b.join("sessions").is_dir());
    assert!(!state_b.join("memory").exists());

    // Graceful shutdown + wait must emit OSC 7501 clear and alt-screen exit,
    // and send_input after shutdown must return typed VirtualInputError::Closed.
    session_a.shutdown();
    session_b.shutdown();
    assert_eq!(
        session_a.send_input(b"after-shutdown"),
        Err(VirtualInputError::Closed)
    );
    tokio::time::timeout(Duration::from_secs(5), session_a.wait())
        .await
        .expect("session alpha shutdown timeout")
        .expect("session alpha clean exit");
    tokio::time::timeout(Duration::from_secs(5), session_b.wait())
        .await
        .expect("session beta shutdown timeout")
        .expect("session beta clean exit");

    let out_a = capture_a.snapshot();
    let out_b = capture_b.snapshot();
    assert!(out_a.contains("\x1b]7501;state=working:app=merry\x1b\\"));
    assert!(out_a.contains("\x1b]7501;state=done:app=merry\x1b\\"));
    assert!(out_a.contains("\x1b]7501;state=clear\x1b\\"));
    assert!(out_a.contains("\x1b[?1049l"));
    assert!(!out_a.contains("done-beta-utf8-✓"));

    assert!(out_b.contains("\x1b]7501;state=working:app=merry\x1b\\"));
    assert!(out_b.contains("\x1b]7501;state=done:app=merry\x1b\\"));
    assert!(out_b.contains("\x1b]7501;state=clear\x1b\\"));
    assert!(out_b.contains("\x1b[?1049l"));
    assert!(!out_b.contains("done-alpha-utf8-✓"));

    // Invalid UI config fails synchronously in spawn_virtual before entering terminal.
    let invalid_ui = TuiUiConfig {
        mouse_scroll_lines: 0,
        ..TuiUiConfig::default()
    };
    let invalid_provider = TuiProviderConfig::openai_compatible(
        "sk-invalid-ui",
        Some(&server.base_url),
        OpenAiProtocol::ChatCompletions,
        "gpt-test",
    )
    .expect("provider");
    let invalid_cfg = TuiConfig::new(&ws_a, &state_a, invalid_provider).with_ui(invalid_ui);
    assert!(
        TuiSession::spawn_virtual(
            invalid_cfg,
            VirtualTerminalConfig::new(80, 24),
            ScreenCapture::default().sink(),
        )
        .is_err(),
        "spawn_virtual must reject invalid TuiUiConfig synchronously"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn host_managed_virtual_session_discovers_switches_and_persists_models() {
    let server = MockOpenAiServer::start().await;
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let openai_default = TuiProviderConfig::openai_compatible(
        "sk-host-managed",
        Some(&server.base_url),
        OpenAiProtocol::ChatCompletions,
        "gpt-initial",
    )
    .expect("openai provider");
    let anthropic_default = TuiProviderConfig::anthropic(
        "sk-ant-host-managed",
        Some(&server.base_url),
        "claude-haiku-4-5",
    )
    .expect("anthropic provider");
    assert_eq!(openai_default.alias(), "openai");
    assert_eq!(anthropic_default.alias(), "anthropic");

    let build_config = || {
        TuiConfig::new(&workspace, &state_dir, openai_default.clone())
            .with_process(TuiProcessConfig::disabled())
            .with_skip_workspace_trust(true)
            .without_durable_memory()
    };

    // First session: `/model` discovers live catalog models from the host-injected
    // provider, switches the active model live, and uses it on the next request.
    let capture = ScreenCapture::default();
    let session = TuiSession::spawn_virtual(
        build_config(),
        VirtualTerminalConfig::new(100, 30),
        capture.sink(),
    )
    .expect("spawn session 1");
    capture
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;

    session.send_input(b"/model\r").expect("open model picker");
    capture.wait_until_contains("gpt-catalog-beta").await;
    assert!(
        !capture
            .snapshot()
            .contains("Providers are managed by the host"),
        "/model must open model discovery instead of rejecting host-managed sessions"
    );

    // Filter to `gpt-catalog-beta` and apply it in one step (without forcing a
    // second reasoning modal), then verify `/reasoning` adjusts thinking mode independently.
    let before_select = capture.byte_len();
    session
        .send_input(b"beta\r")
        .expect("select discovered model");
    capture
        .wait_until_contains_after(before_select, "catalog-beta")
        .await;
    session
        .send_input(b"/reasoning\r")
        .expect("open reasoning picker");
    capture.wait_until_contains("Thinking mode").await;
    let before_confirm = capture.byte_len();
    session
        .send_input(b"high\r")
        .expect("select reasoning effort");
    capture
        .wait_until_contains_after(before_confirm, "high")
        .await;

    session
        .send_input(b"MODEL_SWITCH_PING\r")
        .expect("send turn with switched model");
    capture
        .wait_until_contains("replied-for-gpt-catalog-beta")
        .await;
    capture
        .wait_until_contains("\x1b]7501;state=done:app=merry\x1b\\")
        .await;

    session.shutdown();
    tokio::time::timeout(Duration::from_secs(5), session.wait())
        .await
        .expect("session 1 shutdown timeout")
        .expect("session 1 clean exit");

    // Second session against the same state_dir: starts directly on the persisted
    // model selection even though the host config still passes `gpt-initial`.
    let capture_2 = ScreenCapture::default();
    let session_2 = TuiSession::spawn_virtual(
        build_config(),
        VirtualTerminalConfig::new(100, 30),
        capture_2.sink(),
    )
    .expect("spawn session 2");
    capture_2
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;
    capture_2.wait_until_contains("gpt-catalog-beta").await;

    session_2
        .send_input(b"MODEL_SWITCH_PING\r")
        .expect("send turn in restarted session");
    capture_2
        .wait_until_contains("replied-for-gpt-catalog-beta")
        .await;
    capture_2
        .wait_until_contains("\x1b]7501;state=done:app=merry\x1b\\")
        .await;

    session_2.shutdown();
    tokio::time::timeout(Duration::from_secs(5), session_2.wait())
        .await
        .expect("session 2 shutdown timeout")
        .expect("session 2 clean exit");

    assert_eq!(
        server.recorded_models(),
        vec!["gpt-catalog-beta".to_owned(), "gpt-catalog-beta".to_owned()]
    );
    server.shutdown().await;
}
