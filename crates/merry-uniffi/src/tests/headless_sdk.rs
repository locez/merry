//! End-to-end integration tests for the headless UniFFI agent SDK surface.

use crate::{
    AgentRunMessage, HookPointKind, HookSubscriptionsRecord, HostLogSink, LogLevel, LogRecord,
    MerryAgentBuilder, MerryErrorDomainKind, MerryFfiError, MerryRetryabilityKind,
    OpenAiProtocolKind, ProviderConfig, ToolHookFilterRecord, ToolInvocationContentRecord,
    ToolInvocationResultItem, ToolSubmissionStatus, install_log_sink, version,
};
use axum::{Router, body::Body, extract::State, http::header, response::Response, routing::post};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::Notify};

#[derive(Clone)]
pub(super) struct MockOpenAiServer {
    responses: Arc<Mutex<VecDeque<MockReply>>>,
    hang_notify: Arc<Notify>,
}

pub(super) enum MockReply {
    Sse(String),
    Hang,
}

impl MockOpenAiServer {
    pub(super) async fn start(replies: Vec<MockReply>) -> (String, Arc<Notify>) {
        let hang_notify = Arc::new(Notify::new());
        let state = Self {
            responses: Arc::new(Mutex::new(VecDeque::from(replies))),
            hang_notify: Arc::clone(&hang_notify),
        };
        let app = Router::new()
            .route("/chat/completions", post(handle_chat_completions))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("mock local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), hang_notify)
    }
}

async fn handle_chat_completions(State(state): State<MockOpenAiServer>) -> Response {
    let reply = state
        .responses
        .lock()
        .expect("mock replies lock")
        .pop_front()
        .unwrap_or_else(|| MockReply::Sse(sse_text_turn("fallback")));
    match reply {
        MockReply::Sse(body) => Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(body))
            .expect("valid SSE response"),
        MockReply::Hang => {
            state.hang_notify.notify_waiters();
            std::future::pending::<Response>().await
        }
    }
}

pub(super) fn sse_text_turn(text: &str) -> String {
    let chunk1 = json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": null
        }]
    });
    let chunk2 = json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 12, "completion_tokens": 6, "total_tokens": 18 }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
}

pub(super) fn sse_tool_call_turn(call_id: &str, name: &str, args_json: &str) -> String {
    let chunk1 = json!({
        "id": "chatcmpl-tool",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": { "name": name, "arguments": args_json }
                }]
            },
            "finish_reason": null
        }]
    });
    let chunk2 = json!({
        "id": "chatcmpl-tool",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls"
        }],
        "usage": { "prompt_tokens": 15, "completion_tokens": 8, "total_tokens": 23 }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
}

pub(super) fn mock_provider(base_url: String) -> ProviderConfig {
    ProviderConfig::OpenAiCompatible {
        api_key: "test-key".to_owned(),
        model: "mock-model".to_owned(),
        base_url: Some(base_url),
        protocol: Some(OpenAiProtocolKind::ChatCompletions),
        context_window_tokens: Some(64_000),
        service_tier: None,
        proxy_policy: None,
        headers: None,
        extra_body_json: None,
        files_api_enabled: None,
    }
}

#[tokio::test]
async fn headless_stream_bridges_tools_hooks_and_returns_valid_wire_json() {
    assert!(!version().is_empty());

    let (base_url, _) = MockOpenAiServer::start(vec![
        MockReply::Sse(sse_tool_call_turn(
            "call_1",
            "lookup_weather",
            r#"{"city":"Tokyo"}"#,
        )),
        MockReply::Sse(sse_text_turn("Sunny in Tokyo, 22C.")),
    ])
    .await;

    let builder = MerryAgentBuilder::new("uniffi-headless-1".to_owned()).expect("builder");
    builder
        .set_provider(mock_provider(base_url))
        .expect("set provider");
    builder
        .register_bridge_tool(
            "lookup_weather".to_owned(),
            "Look up weather".to_owned(),
            r#"{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}"#
                .to_owned(),
        )
        .expect("register bridge tool");
    builder
        .set_hook_subscriptions(HookSubscriptionsRecord {
            before_model_step: false,
            after_model_step: false,
            before_tool_call: ToolHookFilterRecord::Only {
                tools: vec!["lookup_weather".to_owned()],
            },
            after_tool_call: ToolHookFilterRecord::None,
        })
        .expect("set hooks");

    let agent = builder.build_sync().expect("build agent");
    assert!(builder.is_consumed());
    assert!(matches!(
        builder.build_sync(),
        Err(MerryFfiError::Diagnostic { ref code, .. }) if code == "builder_consumed"
    ));

    let run = agent
        .stream(
            "What is the weather in Tokyo?".to_owned(),
            Vec::new(),
            None,
            None,
            None,
        )
        .expect("start run");

    let mut saw_event = false;
    let mut saw_hook = false;
    let mut saw_tool_batch = false;

    while let Some(msg) = run.next_message().await.expect("next_message") {
        match msg {
            AgentRunMessage::Event { event_json } => {
                // Verify raw unwrapped RuntimeEvent JSON shape (no NativeRunMessage wrapper).
                let parsed: Value = serde_json::from_str(&event_json).expect("valid event JSON");
                assert!(
                    parsed.get("event").is_none(),
                    "event_json must be raw RuntimeEvent JSON, got: {event_json}"
                );
                assert!(parsed.is_object());
                saw_event = true;
            }
            AgentRunMessage::HookInvocation {
                invocation_id,
                hook_point,
                invocation_json,
            } => {
                assert_eq!(hook_point, HookPointKind::BeforeToolCall);
                let parsed: Value = serde_json::from_str(&invocation_json).expect("hook JSON");
                assert_eq!(parsed["id"], invocation_id);
                assert_eq!(parsed["request"]["point"], "before_tool_call");
                assert_eq!(parsed["request"]["tool_name"], "lookup_weather");
                run.submit_hook_decision(
                    invocation_id,
                    r#"{"point":"before_tool_call","action":"allow"}"#.to_owned(),
                )
                .await
                .expect("submit hook allow");
                saw_hook = true;
            }
            AgentRunMessage::ToolInvocations {
                batch_id,
                invocations,
            } => {
                assert_eq!(invocations.len(), 1);
                assert_eq!(invocations[0].call_id, "call_1");
                assert_eq!(invocations[0].tool_name, "lookup_weather");
                let args: Value =
                    serde_json::from_str(&invocations[0].arguments_json).expect("args JSON");
                assert_eq!(args["city"], "Tokyo");
                let status = run
                    .submit_tool_results(
                        batch_id,
                        vec![ToolInvocationResultItem::Succeeded {
                            call_id: "call_1".to_owned(),
                            content: ToolInvocationContentRecord::Text {
                                text: "22C sunny".to_owned(),
                            },
                            media: Vec::new(),
                            artifacts: Vec::new(),
                        }],
                    )
                    .await
                    .expect("submit tool result");
                assert_eq!(status, ToolSubmissionStatus::Accepted);
                saw_tool_batch = true;
            }
        }
    }

    assert!(saw_event && saw_hook && saw_tool_batch);

    let result_json = run.result().await.expect("terminal result");
    let result: Value = serde_json::from_str(&result_json).expect("valid RunResult JSON");
    assert_eq!(result["status"]["kind"], "completed");
    assert_eq!(result["final_output"], "Sunny in Tokyo, 22C.");
    assert_eq!(result["model_turns_run"], 2);
    assert!(result["events"].is_array());
    agent.close().await.expect("close agent");
    assert!(agent.is_closed());
}

#[tokio::test]
async fn request_cancel_unblocks_pending_stream_and_produces_cancelled_result() {
    let (base_url, hang_notify) = MockOpenAiServer::start(vec![MockReply::Hang]).await;
    let builder = MerryAgentBuilder::new("uniffi-cancel-1".to_owned()).expect("builder");
    builder
        .set_provider(mock_provider(base_url))
        .expect("set provider");
    let agent = builder.build_sync().expect("build");
    let run = agent
        .stream("Hang forever".to_owned(), Vec::new(), None, None, None)
        .expect("stream");

    let run_for_reader = Arc::clone(&run);
    let reader = tokio::spawn(async move {
        while let Some(_msg) = run_for_reader.next_message().await.expect("next") {}
    });

    hang_notify.notified().await;
    run.request_cancel();
    reader.await.expect("reader finished after cancel");

    let result_json = run.cancel().await.expect("cancel result");
    let result: Value = serde_json::from_str(&result_json).expect("valid JSON");
    assert_eq!(result["status"]["kind"], "cancelled");
    agent.close().await.expect("close");
}

#[tokio::test]
async fn interactive_session_manages_queue_persists_and_resumes() {
    let temp = TempDir::new().expect("tempdir");
    let store_path = temp.path().join("sessions").to_string_lossy().into_owned();
    let (base_url, _) = MockOpenAiServer::start(vec![
        MockReply::Sse(sse_tool_call_turn("call_gate", "gate", r#"{"tag":"t1"}"#)),
        MockReply::Sse(sse_text_turn("First interactive reply.")),
        MockReply::Sse(sse_text_turn("Follow-up interactive reply.")),
    ])
    .await;

    let builder = MerryAgentBuilder::new("uniffi-interactive-1".to_owned()).expect("builder");
    builder
        .set_provider(mock_provider(base_url.clone()))
        .expect("provider");
    builder
        .register_bridge_tool(
            "gate".to_owned(),
            "Hold turn open".to_owned(),
            r#"{"type":"object","properties":{"tag":{"type":"string"}},"required":["tag"]}"#
                .to_owned(),
        )
        .expect("register gate tool");
    builder
        .set_session_store(store_path.clone())
        .expect("session store");
    let agent = builder.build().await.expect("async build");
    let session = agent.start_session().expect("start session");

    session
        .submit_input("start turn one".to_owned(), Vec::new(), None)
        .await
        .expect("submit initial turn");

    let mut saw_first_reply = false;
    let mut saw_followup_reply = false;
    let mut saw_agent_run_state_changed = false;
    while let Some(msg) = session.next_message().await.expect("next") {
        match msg {
            AgentRunMessage::ToolInvocations {
                batch_id,
                invocations,
            } => {
                assert_eq!(invocations[0].call_id, "call_gate");
                // Queue follow-ups while the first turn is held open at a tool boundary.
                let first = session
                    .submit_input("draft one".to_owned(), Vec::new(), None)
                    .await
                    .expect("submit draft one");
                let second = session
                    .queue_input("draft two".to_owned(), Vec::new())
                    .await
                    .expect("queue draft two");
                session.set_paused(true).await.expect("pause");
                session
                    .update_input(first.id, "edited one".to_owned())
                    .await
                    .expect("update draft one");
                session
                    .remove_input(second.id)
                    .await
                    .expect("remove draft two");
                let snap = session.input_snapshot().await.expect("input_snapshot");
                assert!(snap.paused);
                assert_eq!(snap.items.len(), 1);
                assert_eq!(snap.items[0].text, "edited one");
                session
                    .submit_tool_results(
                        batch_id,
                        vec![ToolInvocationResultItem::Succeeded {
                            call_id: "call_gate".to_owned(),
                            content: ToolInvocationContentRecord::Text {
                                text: "passed".to_owned(),
                            },
                            media: Vec::new(),
                            artifacts: Vec::new(),
                        }],
                    )
                    .await
                    .expect("submit gate result");
            }
            AgentRunMessage::Event { event_json } => {
                if event_json.contains(r#""type":"agent_run_state_changed""#) {
                    saw_agent_run_state_changed = true;
                }
                if event_json.contains("First interactive reply.") && !saw_first_reply {
                    saw_first_reply = true;
                    session.flush().await.expect("flush paused queue");
                } else if event_json.contains("Follow-up interactive reply.") {
                    saw_followup_reply = true;
                } else if saw_followup_reply
                    && event_json.contains(r#""state":"waiting_for_input""#)
                {
                    break;
                }
            }
            AgentRunMessage::HookInvocation { .. } => {}
        }
    }
    assert!(saw_first_reply && saw_followup_reply && saw_agent_run_state_changed);

    session.save_session(None).await.expect("save session");
    session.close().await.expect("close session");
    agent.close().await.expect("close agent");

    // Resume from persisted session store.
    let resume_builder =
        MerryAgentBuilder::new("uniffi-interactive-1".to_owned()).expect("resume builder");
    resume_builder
        .set_provider(mock_provider(base_url))
        .expect("provider");
    resume_builder
        .set_session_store(store_path)
        .expect("session store");
    let resumed = resume_builder.resume(None).await.expect("resume agent");
    assert_eq!(resumed.session_id(), "uniffi-interactive-1");
    resumed.close().await.expect("close resumed");
}

#[test]
fn host_log_sink_can_be_installed_swapped_and_cleared_idempotently() {
    struct CaptureSink(Mutex<Vec<LogRecord>>);
    impl HostLogSink for CaptureSink {
        fn on_log(&self, record: LogRecord) {
            self.0.lock().expect("log lock").push(record);
        }
    }

    let sink_a = Arc::new(CaptureSink(Mutex::new(Vec::new())));
    install_log_sink(LogLevel::Info, Some(sink_a.clone()));
    tracing::info!(target: "merry.uniffi.test", "first log");
    assert!(
        sink_a
            .0
            .lock()
            .expect("sink_a")
            .iter()
            .any(|rec| rec.target == "merry.uniffi.test" && rec.message.contains("first log"))
    );

    let sink_b = Arc::new(CaptureSink(Mutex::new(Vec::new())));
    install_log_sink(LogLevel::Warn, Some(sink_b.clone()));
    tracing::info!(target: "merry.uniffi.test", "filtered out info");
    tracing::warn!(target: "merry.uniffi.test", "second log");
    let records_b = sink_b.0.lock().expect("sink_b").clone();
    assert!(!records_b.iter().any(|r| r.message.contains("filtered out")));
    assert!(records_b.iter().any(|r| r.message.contains("second log")));

    install_log_sink(LogLevel::Error, None);
    let count_before = sink_b.0.lock().expect("sink_b").len();
    tracing::error!(target: "merry.uniffi.test", "after clear");
    assert_eq!(sink_b.0.lock().expect("sink_b").len(), count_before);
}

#[test]
fn missing_primary_provider_returns_structured_config_diagnostic() {
    let builder = MerryAgentBuilder::new("missing-provider".to_owned()).expect("builder");
    let err = builder.build_sync().err().expect("missing provider error");
    assert!(matches!(
        err,
        MerryFfiError::Diagnostic {
            domain: MerryErrorDomainKind::Config,
            retryability: MerryRetryabilityKind::UserActionRequired,
            ..
        }
    ));
}

#[test]
fn provider_and_mcp_proxy_policy_accepts_valid_policies_and_rejects_invalid_urls() {
    let builder = MerryAgentBuilder::new("proxy-policy-valid".to_owned()).expect("builder");
    let openai = |protocol, tier: Option<&str>, proxy_policy| ProviderConfig::OpenAiCompatible {
        api_key: "sk-test".into(),
        model: "gpt-4.1-mini".into(),
        base_url: None,
        protocol,
        context_window_tokens: None,
        service_tier: tier.map(str::to_owned),
        proxy_policy,
        headers: None,
        extra_body_json: None,
        files_api_enabled: None,
    };
    let explicit = |url: &str| Some(crate::ProxyPolicy::Explicit { url: url.into() });
    let is_cfg_err = |e| {
        matches!(
            e,
            MerryFfiError::Diagnostic {
                domain: MerryErrorDomainKind::Config,
                ..
            }
        )
    };

    builder
        .set_provider(openai(
            None,
            Some("fast"),
            Some(crate::ProxyPolicy::Disabled),
        ))
        .unwrap();
    builder
        .set_compaction_provider(openai(None, None, explicit("socks5h://127.0.0.1:1080")))
        .unwrap();
    assert!(is_cfg_err(
        builder
            .set_provider(openai(
                Some(OpenAiProtocolKind::ChatCompletions),
                Some("ultrafast"),
                None
            ))
            .unwrap_err()
    ));
    #[cfg(feature = "anthropic")]
    {
        let ant = |sp: &str| ProviderConfig::Anthropic {
            api_key: "sk-ant-test".into(),
            model: "claude-sonnet-4-5".into(),
            base_url: None,
            context_window_tokens: None,
            speed: Some(sp.into()),
            proxy_policy: Some(crate::ProxyPolicy::Disabled),
            headers: None,
            extra_body_json: None,
            files_api_enabled: None,
        };
        builder.set_provider(ant("fast")).unwrap();
        assert!(is_cfg_err(
            builder.set_provider(ant("ultrafast")).unwrap_err()
        ));
    }
    let bad_cg = ProviderConfig::ChatGptPlan {
        model: "gpt-5.4".into(),
        base_url: None,
        context_window_tokens: None,
        service_tier: Some("flex".into()),
        proxy_policy: None,
        files_api_enabled: None,
    };
    assert!(is_cfg_err(builder.set_provider(bad_cg).unwrap_err()));
    assert!(is_cfg_err(
        builder
            .set_provider(openai(None, None, explicit("ftp://127.0.0.1:21")))
            .unwrap_err()
    ));

    #[cfg(feature = "mcp")]
    {
        let invalid_mcp_err = builder
            .set_mcp_servers(vec![crate::McpServerConfigRecord {
                id: "docs".to_owned(),
                url: "https://example.com/mcp".to_owned(),
                headers: Vec::new(),
                tools: None,
                proxy_policy: Some(crate::ProxyPolicy::Explicit {
                    url: "socks4://127.0.0.1:1080".to_owned(),
                }),
            }])
            .expect_err("invalid MCP proxy URL must fail fast in set_mcp_servers");
        assert!(matches!(
            invalid_mcp_err,
            MerryFfiError::Diagnostic {
                domain: MerryErrorDomainKind::Config,
                ..
            }
        ));
    }
}

#[tokio::test]
async fn chatgpt_plan_builder_is_order_independent_and_refreshes_on_401() {
    use axum::http::{HeaderMap, StatusCode};

    #[derive(Clone)]
    struct ScriptedHostTokens {
        seen_rejected: Arc<Mutex<Vec<Option<String>>>>,
    }
    impl crate::HostBearerTokenProvider for ScriptedHostTokens {
        fn start(
            &self,
            request: crate::HostBearerTokenRequest,
            responder: Arc<crate::BearerTokenResponder>,
        ) {
            let token = if request.rejected_token.is_none() {
                "tok-initial"
            } else {
                "tok-refreshed"
            };
            self.seen_rejected
                .lock()
                .expect("seen_rejected lock")
                .push(request.rejected_token);
            responder.resolve(token.to_owned());
        }
        fn cancel(&self, _request_id: String) {}
    }

    let app = Router::new().route(
        "/responses",
        post(|headers: HeaderMap| async move {
            let auth = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth == "Bearer tok-initial" {
                return Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"error":{"code":"invalid_api_key","message":"expired"}}"#,
                    ))
                    .expect("401 response");
            }
            assert_eq!(auth, "Bearer tok-refreshed");
            let sse = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"siwc-ok\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"siwc-ok\"}]}],\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"total_tokens\":6}}}\n\n",
            );
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(sse))
                .expect("200 SSE response")
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://{addr}");

    // Order 1: set_provider BEFORE set_bearer_token_provider.
    let tokens = Arc::new(ScriptedHostTokens {
        seen_rejected: Arc::new(Mutex::new(Vec::new())),
    });
    let builder = MerryAgentBuilder::new("siwc-order-1".to_owned()).expect("builder");
    builder
        .set_provider(ProviderConfig::ChatGptPlan {
            model: "gpt-5.4".to_owned(),
            base_url: Some(base_url.clone()),
            context_window_tokens: None,
            service_tier: Some("ultrafast".to_owned()),
            proxy_policy: Some(crate::ProxyPolicy::Disabled),
            files_api_enabled: None,
        })
        .expect("set ChatGptPlan provider first");
    builder
        .set_bearer_token_provider(Some(Arc::clone(&tokens) as _))
        .expect("set bearer token provider second");
    let agent = builder.build_sync().expect("build order 1");
    let run = agent
        .stream("hello".to_owned(), Vec::new(), None, None, None)
        .expect("start run");
    while run.next_message().await.expect("next").is_some() {}
    let result_json = run.result().await.expect("result");
    let result: Value = serde_json::from_str(&result_json).expect("valid RunResult JSON");
    assert_eq!(result["final_output"], "siwc-ok");
    assert_eq!(
        *tokens.seen_rejected.lock().expect("lock"),
        vec![None, Some("tok-initial".to_owned())]
    );
    agent.close().await.expect("close");

    // Order 2: set_bearer_token_provider BEFORE set_provider.
    let builder2 = MerryAgentBuilder::new("siwc-order-2".to_owned()).expect("builder2");
    builder2
        .set_bearer_token_provider(Some(tokens))
        .expect("set bearer token provider first");
    builder2
        .set_provider(ProviderConfig::ChatGptPlan {
            model: "gpt-5.4".to_owned(),
            base_url: Some(base_url),
            context_window_tokens: None,
            service_tier: None,
            proxy_policy: Some(crate::ProxyPolicy::Disabled),
            files_api_enabled: None,
        })
        .expect("set ChatGptPlan provider second");
    let agent2 = builder2.build_sync().expect("build order 2");
    agent2.close().await.expect("close 2");

    // Missing token provider fails at build_sync with Config error.
    let builder3 = MerryAgentBuilder::new("siwc-missing-token".to_owned()).expect("builder3");
    builder3
        .set_provider(ProviderConfig::ChatGptPlan {
            model: "gpt-5.4".to_owned(),
            base_url: None,
            context_window_tokens: None,
            service_tier: None,
            proxy_policy: None,
            files_api_enabled: None,
        })
        .expect("set provider");
    let err = builder3
        .build_sync()
        .err()
        .expect("missing token provider must fail");
    assert!(matches!(
        err,
        MerryFfiError::Diagnostic {
            domain: MerryErrorDomainKind::Config,
            ..
        }
    ));
}

async fn spawn_single_turn_chat_mock(
    reply_text: &'static str,
) -> (
    std::net::SocketAddr,
    Arc<Mutex<Vec<(String, String)>>>,
    Arc<Mutex<Option<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    use axum::http::HeaderMap;

    let captured_headers: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let headers_sink = Arc::clone(&captured_headers);
    let body_sink = Arc::clone(&captured_body);

    let app = Router::new().route(
        "/chat/completions",
        post(move |headers: HeaderMap, body: String| {
            let headers_sink = Arc::clone(&headers_sink);
            let body_sink = Arc::clone(&body_sink);
            async move {
                let mut recorded = headers_sink.lock().expect("headers lock");
                for (name, value) in &headers {
                    if let Ok(text) = value.to_str() {
                        recorded.push((name.as_str().to_owned(), text.to_owned()));
                    }
                }
                *body_sink.lock().expect("body lock") =
                    Some(serde_json::from_str::<Value>(&body).expect("valid JSON body"));
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(sse_text_turn(reply_text)))
                    .expect("SSE response")
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, captured_headers, captured_body, server_task)
}

#[tokio::test]
async fn provider_extensions_and_private_reasoning_visibility_reach_wire_request() {
    use std::collections::HashMap;

    let (addr, captured_headers, captured_body, server_task) =
        spawn_single_turn_chat_mock("ok").await;

    // Fail-fast boundary validation in set_provider.
    let invalid_builder = MerryAgentBuilder::new("uniffi-ext-bad".to_owned()).expect("builder");
    for (headers, extra_body_json) in [
        (Some(HashMap::from([("Host".into(), "evil".into())])), None),
        (None, Some("not-json".to_owned())),
    ] {
        let err = invalid_builder
            .set_provider(ProviderConfig::OpenAiCompatible {
                api_key: "sk-test".to_owned(),
                model: "mock-model".to_owned(),
                base_url: Some(format!("http://{addr}")),
                protocol: Some(OpenAiProtocolKind::ChatCompletions),
                context_window_tokens: None,
                service_tier: None,
                proxy_policy: Some(crate::ProxyPolicy::Disabled),
                headers,
                extra_body_json,
                files_api_enabled: None,
            })
            .expect_err("invalid extension must fail fast");
        assert!(matches!(
            err,
            MerryFfiError::Diagnostic {
                domain: MerryErrorDomainKind::Config,
                ..
            }
        ));
    }

    // Valid extensions + Private reasoning visibility end-to-end.
    let builder = MerryAgentBuilder::new("uniffi-ext-session".to_owned()).expect("builder");
    builder
        .set_provider(ProviderConfig::OpenAiCompatible {
            api_key: "sk-test".to_owned(),
            model: "mock-model".to_owned(),
            base_url: Some(format!("http://{addr}")),
            protocol: Some(OpenAiProtocolKind::ChatCompletions),
            context_window_tokens: Some(64_000),
            service_tier: None,
            proxy_policy: Some(crate::ProxyPolicy::Disabled),
            headers: Some(HashMap::from([(
                "X-Session-Id".to_owned(),
                "${session_id}".to_owned(),
            )])),
            extra_body_json: Some(r#"{"metadata":{"tenant":"acme"}}"#.to_owned()),
            files_api_enabled: None,
        })
        .expect("valid provider extensions");
    builder
        .set_prompt_profile(crate::PromptProfileRecord {
            base_instructions: None,
            progress_commentary: Some(false),
            progress_commentary_instructions: None,
            stable_blocks: Vec::new(),
            reasoning_visibility: Some(crate::ReasoningVisibilityKind::Private),
        })
        .expect("private prompt profile");

    let agent = builder.build_sync().expect("build agent");
    let duplicate_err = agent
        .stream(
            "hello".to_owned(),
            Vec::new(),
            None,
            None,
            Some(crate::EphemeralTurnContextRecord {
                blocks: vec![
                    crate::PromptBlockRecord {
                        tag: "dup".to_owned(),
                        text: "one".to_owned(),
                    },
                    crate::PromptBlockRecord {
                        tag: "dup".to_owned(),
                        text: "two".to_owned(),
                    },
                ],
                scope: crate::EphemeralContextScopeRecord::FirstStep,
            }),
        )
        .err()
        .expect("duplicate ephemeral block tag must fail");
    assert!(matches!(
        duplicate_err,
        MerryFfiError::Diagnostic {
            domain: MerryErrorDomainKind::Config,
            ..
        }
    ));

    let run = agent
        .stream(
            "hello".to_owned(),
            Vec::new(),
            None,
            None,
            Some(crate::EphemeralTurnContextRecord {
                blocks: vec![crate::PromptBlockRecord {
                    tag: "ide_view".to_owned(),
                    text: "cursor=42".to_owned(),
                }],
                scope: crate::EphemeralContextScopeRecord::FirstStep,
            }),
        )
        .expect("start run");
    while run.next_message().await.expect("next").is_some() {}
    let _ = run.result().await.expect("result");
    agent.close().await.expect("close");
    server_task.abort();

    let recorded_headers = captured_headers.lock().expect("headers lock");
    assert!(
        recorded_headers
            .iter()
            .any(|(k, v)| k == "x-session-id" && v == "uniffi-ext-session"),
        "expected interpolated x-session-id header, got: {recorded_headers:?}"
    );
    let body = captured_body
        .lock()
        .expect("body lock")
        .clone()
        .expect("captured body");
    assert_eq!(body["metadata"]["tenant"], "acme");
    let messages_json = body["messages"].to_string();
    assert!(
        !messages_json.contains("merry_reasoning_language"),
        "Private reasoning visibility must omit merry_reasoning_language"
    );
    let messages = body["messages"].as_array().expect("messages array");
    let last_msg = messages.last().expect("trailing volatile user message");
    assert_eq!(last_msg["role"], "user");
    assert_eq!(last_msg["content"], "<ide_view>\ncursor=42\n</ide_view>");
}

#[tokio::test]
async fn structured_output_native_schema_and_tools_conflict_across_uniffi() {
    let (addr, _headers, captured_body, server_task) =
        spawn_single_turn_chat_mock("```json\n{\"summary\":\"uniffi-ok\"}\n```").await;
    let schema = r#"{"type":"object","properties":{"summary":{"type":"string","description":"Summary."}},"required":["summary"],"additionalProperties":false}"#;
    let native_opts = crate::StructuredOutputOptionsRecord {
        mode: crate::StructuredOutputModeKind::NativeSchema,
        strict: true,
        lenient_fence: true,
    };

    let builder = MerryAgentBuilder::new("uniffi-native-so".to_owned()).expect("builder");
    builder
        .set_provider(ProviderConfig::OpenAiCompatible {
            api_key: "sk-test".to_owned(),
            model: "mock-model".to_owned(),
            base_url: Some(format!("http://{addr}")),
            protocol: Some(OpenAiProtocolKind::ChatCompletions),
            context_window_tokens: None,
            service_tier: None,
            proxy_policy: Some(crate::ProxyPolicy::Disabled),
            headers: None,
            extra_body_json: None,
            files_api_enabled: None,
        })
        .expect("provider");
    let agent = builder.build_sync().expect("agent");

    let run = agent
        .stream(
            "Summarize.".to_owned(),
            Vec::new(),
            Some(schema.to_owned()),
            Some(native_opts),
            None,
        )
        .expect("start native structured run");
    while run.next_message().await.expect("next").is_some() {}
    let result: Value =
        serde_json::from_str(&run.result().await.expect("result")).expect("json result");
    agent.close().await.expect("close");
    server_task.abort();

    assert_eq!(result["status"]["kind"], "completed");
    assert!(result["final_output"].is_null());
    assert!(result["final_output_json"].get("call_id").is_none());
    assert_eq!(
        result["final_output_json"]["json"],
        r#"{"summary":"uniffi-ok"}"#
    );
    let body = captured_body.lock().expect("body").clone().expect("sent");
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert!(body.get("tools").is_none());

    let tool_builder = MerryAgentBuilder::new("uniffi-so-conflict".to_owned()).expect("builder");
    tool_builder
        .set_provider(ProviderConfig::OpenAiCompatible {
            api_key: "sk-test".to_owned(),
            model: "mock-model".to_owned(),
            base_url: Some(format!("http://{addr}")),
            protocol: Some(OpenAiProtocolKind::ChatCompletions),
            context_window_tokens: None,
            service_tier: None,
            proxy_policy: Some(crate::ProxyPolicy::Disabled),
            headers: None,
            extra_body_json: None,
            files_api_enabled: None,
        })
        .expect("provider");
    tool_builder
        .register_bridge_tool(
            "lookup".to_owned(),
            "Lookup".to_owned(),
            r#"{"type":"object","properties":{}}"#.to_owned(),
        )
        .expect("tool");
    let tool_agent = tool_builder.build_sync().expect("agent");
    let err = tool_agent
        .stream(
            "Summarize.".to_owned(),
            Vec::new(),
            Some(schema.to_owned()),
            Some(native_opts),
            None,
        )
        .err()
        .expect("native schema with registered tool must fail closed");
    assert!(matches!(
        err,
        MerryFfiError::Diagnostic {
            domain: MerryErrorDomainKind::Config,
            ..
        }
    ));
    tool_agent.close().await.expect("close");
}
