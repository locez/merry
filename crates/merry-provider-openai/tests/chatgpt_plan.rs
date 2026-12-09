use futures_util::StreamExt;
use merry_llm::{
    AuthTokenError, BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh, GenerationConfig,
    ModelCatalogErrorKind, ModelCatalogProvider, ModelContent, ModelError, ModelEvent,
    ModelMessage, ModelMessageRole, ModelName, ModelProvider, ModelRequest, ModelStreamContext,
    ProviderErrorKind,
};
use merry_provider_openai::{OpenAiProvider, OpenAiProviderConfig, OpenAiServiceTier};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct ScriptedTokenProvider {
    responses: Arc<Mutex<VecDeque<Result<String, AuthTokenError>>>>,
    calls: Arc<Mutex<Vec<BearerTokenRefresh>>>,
}

impl ScriptedTokenProvider {
    fn new(responses: Vec<Result<String, AuthTokenError>>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(VecDeque::from(responses))),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn calls(&self) -> Vec<BearerTokenRefresh> {
        self.calls
            .lock()
            .expect("calls lock should not be poisoned")
            .clone()
    }
}

impl BearerTokenProvider for ScriptedTokenProvider {
    fn bearer_token<'a>(&'a self, refresh: BearerTokenRefresh) -> BearerTokenFuture<'a> {
        self.calls
            .lock()
            .expect("calls lock should not be poisoned")
            .push(refresh);
        let next = self
            .responses
            .lock()
            .expect("responses lock should not be poisoned")
            .pop_front()
            .unwrap_or_else(|| Err(AuthTokenError::reauth_required("no scripted tokens left")));
        Box::pin(async move { next })
    }
}

struct CapturedRequest {
    raw_headers: String,
    body: String,
}

async fn spawn_http_script_server(
    responses: Vec<(&'static str, &'static str, Vec<u8>)>,
) -> (String, Arc<Mutex<Vec<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let address = listener.local_addr().expect("listener addr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_task = Arc::clone(&captured);

    tokio::spawn(async move {
        for (status, content_type, body) in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let req = read_http_request(&mut socket).await;
            captured_task.lock().expect("captured lock").push(req);
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        }
    });

    (format!("http://{address}/v1"), captured)
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> CapturedRequest {
    let mut data = Vec::new();
    let mut buf = [0_u8; 2048];
    let header_end;
    loop {
        let read = socket.read(&mut buf).await.expect("read request");
        assert!(read > 0, "unexpected EOF reading HTTP headers");
        data.extend_from_slice(&buf[..read]);
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let raw_headers = String::from_utf8_lossy(&data[..header_end]).into_owned();
    let content_length = raw_headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while data.len() < header_end + content_length {
        let read = socket.read(&mut buf).await.expect("read request body");
        if read == 0 {
            break;
        }
        data.extend_from_slice(&buf[..read]);
    }
    let body = String::from_utf8_lossy(&data[header_end..]).into_owned();
    CapturedRequest { raw_headers, body }
}

fn sample_request() -> ModelRequest {
    ModelRequest::new(
        ModelName::new("gpt-5.4").expect("valid model"),
        vec![
            ModelMessage::new(
                ModelMessageRole::System,
                ModelContent::text("Be concise.").expect("valid"),
            )
            .expect("valid"),
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("Hi").expect("valid"),
            )
            .expect("valid"),
        ],
        Vec::new(),
        GenerationConfig::new(Some(512), true).expect("valid gen"),
    )
    .expect("valid request")
}

fn completed_sse_body() -> Vec<u8> {
    concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":5,\"output_tokens\":2,\"total_tokens\":7}}}\n\n",
    )
    .as_bytes()
    .to_vec()
}

fn chatgpt_provider(
    base_url: &str,
    token_provider: Arc<dyn BearerTokenProvider>,
) -> OpenAiProvider {
    OpenAiProvider::new(
        OpenAiProviderConfig::chatgpt_plan(token_provider)
            .expect("valid config")
            .with_base_url(base_url)
            .expect("valid base url")
            .with_service_tier(Some(OpenAiServiceTier::Priority))
            .expect("priority allowed on chatgpt plan"),
    )
    .expect("valid provider")
}

#[tokio::test]
async fn stream_model_refreshes_once_on_401_and_succeeds() {
    let (base_url, captured) = spawn_http_script_server(vec![
        (
            "401 Unauthorized",
            "application/json",
            br#"{"error":{"code":"invalid_api_key","message":"expired"}}"#.to_vec(),
        ),
        ("200 OK", "text/event-stream", completed_sse_body()),
    ])
    .await;
    let tokens = Arc::new(ScriptedTokenProvider::new(vec![
        Ok("tok-stale".to_owned()),
        Ok("tok-fresh".to_owned()),
    ]));
    let provider = chatgpt_provider(
        &base_url,
        Arc::clone(&tokens) as Arc<dyn BearerTokenProvider>,
    );

    let mut stream = provider
        .stream_model(sample_request(), ModelStreamContext::default())
        .await
        .expect("retry after refresh should succeed");
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        events.push(item.expect("stream event ok"));
    }

    assert!(
        events
            .iter()
            .any(|e| matches!(e, ModelEvent::Completed { .. }))
    );
    assert_eq!(
        tokens.calls(),
        vec![
            BearerTokenRefresh::IfNeeded,
            BearerTokenRefresh::AfterRejection {
                rejected_token: "tok-stale".to_owned()
            },
        ]
    );
    let reqs = captured.lock().expect("captured lock");
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[0]
            .raw_headers
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-stale\r\n")
    );
    assert!(
        reqs[1]
            .raw_headers
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-fresh\r\n")
    );
    let body: serde_json::Value = serde_json::from_str(&reqs[0].body).expect("json body");
    assert_eq!(body["instructions"], "Be concise.");
    assert!(body.get("max_output_tokens").is_none());
    assert_eq!(body["service_tier"], "priority");
    for req in &reqs[..2] {
        assert!(
            req.raw_headers
                .to_ascii_lowercase()
                .contains("openai-service-tier: priority\r\n")
        );
    }
}

#[tokio::test]
async fn stream_model_skips_refresh_on_terminal_siwc_401_codes() {
    for code in [
        "subscription_sharing_invalid_user",
        "chatpass_v2_scope_not_authorized",
        "chatpass_v2_invalid_authorization_context",
    ] {
        let body = format!(r#"{{"error":{{"code":"{code}","message":"Invalid access_token"}}}}"#)
            .into_bytes();
        let (base_url, captured) =
            spawn_http_script_server(vec![("401 Unauthorized", "application/json", body)]).await;
        let tokens = Arc::new(ScriptedTokenProvider::new(vec![
            Ok("tok-1".to_owned()),
            Ok("tok-should-not-be-requested".to_owned()),
        ]));
        let provider = chatgpt_provider(
            &base_url,
            Arc::clone(&tokens) as Arc<dyn BearerTokenProvider>,
        );

        let err = match provider
            .stream_model(sample_request(), ModelStreamContext::default())
            .await
        {
            Ok(_) => panic!("terminal 401 should fail fast for {code}"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), ProviderErrorKind::Authentication);
        assert!(err.message().contains(code));
        assert!(!err.message().contains("access_token"));
        assert_eq!(tokens.calls(), vec![BearerTokenRefresh::IfNeeded]);
        assert_eq!(captured.lock().expect("captured lock").len(), 1);
    }
}

#[tokio::test]
async fn stream_model_does_not_refresh_more_than_once_on_repeated_401() {
    let (base_url, captured) = spawn_http_script_server(vec![
        (
            "401 Unauthorized",
            "application/json",
            br#"{"detail":"Invalid access_token"}"#.to_vec(),
        ),
        (
            "401 Unauthorized",
            "application/json",
            br#"{"detail":"Invalid access_token"}"#.to_vec(),
        ),
    ])
    .await;
    let tokens = Arc::new(ScriptedTokenProvider::new(vec![
        Ok("tok-1".to_owned()),
        Ok("tok-2".to_owned()),
        Ok("tok-3-must-not-run".to_owned()),
    ]));
    let provider = chatgpt_provider(
        &base_url,
        Arc::clone(&tokens) as Arc<dyn BearerTokenProvider>,
    );

    let err = match provider
        .stream_model(sample_request(), ModelStreamContext::default())
        .await
    {
        Ok(_) => panic!("repeated 401 must fail after 1 retry"),
        Err(err) => err,
    };
    assert_eq!(err.kind(), ProviderErrorKind::Authentication);
    assert!(err.message().contains("ChatGPT authentication failed"));
    assert_eq!(tokens.calls().len(), 2);
    assert_eq!(captured.lock().expect("captured lock").len(), 2);
}

#[tokio::test]
async fn stream_model_maps_siwc_http_error_codes_correctly() {
    let cases = [
        (
            "429 Too Many Requests",
            r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"Usage cap hit"}}"#,
            ProviderErrorKind::QuotaExceeded,
            "https://chatgpt.com/settings/usage",
        ),
        (
            "403 Forbidden",
            r#"{"error":{"code":"subscription_sharing_user_not_eligible","message":"Plan ineligible"}}"#,
            ProviderErrorKind::Authentication,
            "subscription_sharing_user_not_eligible",
        ),
        (
            "400 Bad Request",
            r#"{"error":{"code":"subscription_sharing_unsupported_capability","param":"service_tier","message":"Unsupported"}}"#,
            ProviderErrorKind::InvalidRequest,
            "param: service_tier",
        ),
        (
            "403 Forbidden",
            r#"{"error":{"code":"subscription_sharing_route_not_supported","message":"Route blocked"}}"#,
            ProviderErrorKind::InvalidRequest,
            "subscription_sharing_route_not_supported",
        ),
        (
            "503 Service Unavailable",
            r#"{"error":{"code":"subscription_sharing_usage_unavailable","message":"Try later"}}"#,
            ProviderErrorKind::Unavailable,
            "subscription_sharing_usage_unavailable",
        ),
    ];

    for (status, body, expected_kind, expected_text) in cases {
        let (base_url, _) =
            spawn_http_script_server(vec![(status, "application/json", body.as_bytes().to_vec())])
                .await;
        let tokens = Arc::new(ScriptedTokenProvider::new(vec![Ok("tok-1".to_owned())]));
        let provider = chatgpt_provider(&base_url, tokens);

        let err = match provider
            .stream_model(sample_request(), ModelStreamContext::default())
            .await
        {
            Ok(_) => panic!("error status should fail"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), expected_kind, "for body {body}");
        assert!(
            err.message().contains(expected_text),
            "expected {expected_text:?} in {:?}",
            err.message()
        );
    }
}

#[tokio::test]
async fn list_models_parses_siwc_ordered_models_and_refreshes_once_on_401() {
    let siwc_body = br#"{
        "models": [
            {"slug": "gpt-5.4", "display_name": "GPT-5.4", "visibility": "list", "context_window": 372000},
            {"slug": "internal-hidden", "visibility": "hide"},
            {"slug": "gpt-5-mini", "visibility": "list"},
            {"slug": "gpt-5.4", "visibility": "list"},
            {"slug": "gpt-4.1", "visibility": "list"}
        ]
    }"#;
    let (base_url, _) = spawn_http_script_server(vec![
        (
            "401 Unauthorized",
            "application/json",
            br#"{"detail":"expired raw secret body"}"#.to_vec(),
        ),
        ("200 OK", "application/json", siwc_body.to_vec()),
    ])
    .await;
    let tokens = Arc::new(ScriptedTokenProvider::new(vec![
        Ok("tok-old".to_owned()),
        Ok("tok-new".to_owned()),
    ]));
    let provider = chatgpt_provider(
        &base_url,
        Arc::clone(&tokens) as Arc<dyn BearerTokenProvider>,
    );

    let catalog = provider
        .list_models(CancellationToken::new())
        .await
        .expect("SIWC models should load after single 401 refresh");
    let ids: Vec<&str> = catalog.models().iter().map(|m| m.id().as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.4", "gpt-5-mini", "gpt-4.1"]);
    assert_eq!(
        tokens.calls(),
        vec![
            BearerTokenRefresh::IfNeeded,
            BearerTokenRefresh::AfterRejection {
                rejected_token: "tok-old".to_owned()
            },
        ]
    );
}

#[tokio::test]
async fn list_models_terminal_401_skips_refresh_without_leaking_body() {
    let (base_url, captured) = spawn_http_script_server(vec![(
        "401 Unauthorized",
        "application/json",
        br#"{"error":{"code":"chatpass_v2_scope_not_authorized","message":"raw-secret-upstream-text"}}"#
            .to_vec(),
    )])
    .await;
    let tokens = Arc::new(ScriptedTokenProvider::new(vec![
        Ok("tok-1".to_owned()),
        Ok("tok-2".to_owned()),
    ]));
    let provider = chatgpt_provider(
        &base_url,
        Arc::clone(&tokens) as Arc<dyn BearerTokenProvider>,
    );

    let err = provider
        .list_models(CancellationToken::new())
        .await
        .expect_err("terminal 401 must fail fast");
    assert_eq!(err.kind(), ModelCatalogErrorKind::Authentication);
    assert!(!err.diagnostic().contains("raw-secret-upstream-text"));
    assert_eq!(tokens.calls(), vec![BearerTokenRefresh::IfNeeded]);
    assert_eq!(captured.lock().expect("captured lock").len(), 1);
}

#[tokio::test]
async fn cancellation_aborts_pending_bearer_token_resolution() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct HangingTokenProvider {
        started: Arc<Notify>,
        release: Arc<Notify>,
        calls: Arc<AtomicUsize>,
    }
    impl BearerTokenProvider for HangingTokenProvider {
        fn bearer_token<'a>(&'a self, _refresh: BearerTokenRefresh) -> BearerTokenFuture<'a> {
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            let calls = Arc::clone(&self.calls);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                release.notified().await;
                Ok("never".to_owned())
            })
        }
    }

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = chatgpt_provider(
        "http://127.0.0.1:1/v1",
        Arc::new(HangingTokenProvider {
            started: Arc::clone(&started),
            release,
            calls: Arc::clone(&calls),
        }),
    );
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let cancel_task = tokio::spawn(async move {
        started.notified().await;
        cancel_trigger.cancel();
    });

    let result = provider
        .stream_model(sample_request(), ModelStreamContext::new(cancel))
        .await;
    cancel_task.await.expect("cancel task completed");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(result, Err(ModelError::Cancelled)));
}

#[tokio::test]
async fn non_ascii_bearer_token_fails_as_authentication_not_transport() {
    let tokens = Arc::new(ScriptedTokenProvider::new(vec![Ok(
        "tok-bad-é-token".to_owned()
    )]));
    let provider = chatgpt_provider("http://127.0.0.1:1/v1", tokens);
    let err = match provider
        .stream_model(sample_request(), ModelStreamContext::default())
        .await
    {
        Ok(_) => panic!("non-ASCII token must fail closed"),
        Err(err) => err,
    };
    assert_eq!(err.kind(), ProviderErrorKind::Authentication);
}
