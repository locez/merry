use super::*;
use crate::chatgpt_siwc_login::{ChatGptSiwcLoginOptions, ChatGptSiwcLoginSession};
use crate::config::XdgPaths;
use merry::providers::siwc::{DEFAULT_RESOURCE, PLAN_USAGE_SCOPES, VerifiedIdTokenClaims};
use serde_json::{Value, json};
use std::{
    net::Ipv4Addr,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
};

struct MockResponse {
    status: &'static str,
    body: String,
}

impl MockResponse {
    fn json(status: &'static str, value: &Value) -> Self {
        Self {
            status,
            body: serde_json::to_string(value).expect("serialize mock json"),
        }
    }
}

struct MockIdpServer {
    base_url: String,
    refresh_calls: Arc<AtomicUsize>,
    revoke_calls: Arc<AtomicUsize>,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

impl MockIdpServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(String, String, String, Arc<AtomicUsize>, Arc<AtomicUsize>) -> MockResponse
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind mock IdP");
        let port = listener.local_addr().expect("local addr").port();
        let base_url = format!("http://127.0.0.1:{port}");
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let revoke_calls = Arc::new(AtomicUsize::new(0));
        let refresh_for_srv = Arc::clone(&refresh_calls);
        let revoke_for_srv = Arc::clone(&revoke_calls);
        let handler = Arc::new(handler);
        let shutdown = CancellationToken::new();
        let shutdown_clone = shutdown.clone();

        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = shutdown_clone.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let refresh_calls = Arc::clone(&refresh_for_srv);
                let revoke_calls = Arc::clone(&revoke_for_srv);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    if let Some((method, target, body)) = read_http_req(&mut stream).await {
                        let resp = handler(method, target, body, refresh_calls, revoke_calls);
                        let raw = format!(
                            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp.status,
                            resp.body.len(),
                            resp.body
                        );
                        let _ = stream.write_all(raw.as_bytes()).await;
                        let _ = stream.flush().await;
                    }
                });
            }
        });

        Self {
            base_url,
            refresh_calls,
            revoke_calls,
            shutdown,
            task,
        }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

async fn read_http_req(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_text.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, val)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = val.trim().parse().unwrap_or(0);
        }
    }
    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[body_start..body_start + content_length]).into_owned();
    Some((method, target, body))
}

fn discovery_json(issuer: &str) -> Value {
    json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/oauth/token"),
        "jwks_uri": format!("{issuer}/jwks.json"),
        "revocation_endpoint": format!("{issuer}/oauth/revoke")
    })
}

fn make_store(dir: &Path, issuer: &str) -> ChatGptSiwcStore {
    let cfg = SiwcClientConfig::new(
        issuer.to_owned(),
        DEFAULT_RESOURCE,
        SiwcClientMode::Dynamic {
            agent_name_hint: "merry".to_owned(),
        },
    )
    .expect("valid loopback config");
    ChatGptSiwcStore::with_client_config(SiwcStorePaths::from_providers_dir(dir), None, cfg)
        .expect("store")
}

async fn seed_session(
    store: &ChatGptSiwcStore,
    issuer: &str,
    access_token: &str,
    refresh_token: &str,
    expires_at_unix_secs: u64,
) {
    let output = TokenExchangeOutput {
        client_id: "oaiapp_test123456".to_owned(),
        access_token: access_token.to_owned(),
        refresh_token: refresh_token.to_owned(),
        id_token: "id-tok-secret".to_owned(),
        expires_at_unix_secs,
        granted_scopes: PLAN_USAGE_SCOPES.iter().map(|s| (*s).to_owned()).collect(),
        claims: VerifiedIdTokenClaims {
            issuer: issuer.to_owned(),
            subject: "user_subject_12345".to_owned(),
            email: Some("alice@example.com".to_owned()),
            name: Some("Alice".to_owned()),
        },
    };
    store.commit_login(&output).await.expect("seed login");
}

#[tokio::test]
async fn host_id_is_stable_and_handles_concurrent_first_creation() {
    let temp = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(
        ChatGptSiwcStore::new(SiwcStorePaths::from_providers_dir(temp.path()), None)
            .expect("store"),
    );

    let mut handles = Vec::new();
    for _ in 0..8 {
        let s = Arc::clone(&store);
        handles.push(tokio::spawn(async move {
            s.ensure_host_id().await.expect("host id")
        }));
    }
    let mut ids = Vec::new();
    for handle in handles {
        ids.push(handle.await.expect("join"));
    }
    assert!(ids[0].starts_with("urn:uuid:"));
    for id in &ids[1..] {
        assert_eq!(id, &ids[0]);
    }
}

#[tokio::test]
async fn concurrent_in_process_and_cross_store_refreshes_serialize_to_single_idp_call() {
    let temp = tempfile::tempdir().expect("temp dir");
    let issuer_holder: Arc<std::sync::Mutex<String>> =
        Arc::new(std::sync::Mutex::new(String::new()));
    let issuer_srv = Arc::clone(&issuer_holder);
    let server = MockIdpServer::start(move |method, target, _body, refresh_calls, _| {
        let issuer = issuer_srv.lock().expect("lock").clone();
        match (method.as_str(), target.as_str()) {
            ("GET", "/.well-known/openid-configuration") => {
                MockResponse::json("200 OK", &discovery_json(&issuer))
            }
            ("POST", "/oauth/token") => {
                let n = refresh_calls.fetch_add(1, Ordering::SeqCst) + 1;
                std::thread::sleep(Duration::from_millis(80));
                MockResponse::json(
                    "200 OK",
                    &json!({
                        "access_token": format!("at-rotated-{n}"),
                        "refresh_token": format!("rt-rotated-{n}"),
                        "expires_in": 3600
                    }),
                )
            }
            _ => MockResponse::json("404 Not Found", &json!({})),
        }
    })
    .await;
    *issuer_holder.lock().expect("lock") = server.base_url.clone();

    let store_a = Arc::new(make_store(temp.path(), &server.base_url));
    let store_b = Arc::new(make_store(temp.path(), &server.base_url));
    seed_session(
        &store_a,
        &server.base_url,
        "at-old",
        "rt-old",
        now_unix_secs() + 3600,
    )
    .await;

    // 4 concurrent AfterRejection on store_a + 2 concurrent on independent store_b
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let s = Arc::clone(&store_a);
        tasks.push(tokio::spawn(async move {
            s.bearer_token(BearerTokenRefresh::AfterRejection {
                rejected_token: "at-old".to_owned(),
            })
            .await
        }));
    }
    for _ in 0..2 {
        let s = Arc::clone(&store_b);
        tasks.push(tokio::spawn(async move {
            s.bearer_token(BearerTokenRefresh::AfterRejection {
                rejected_token: "at-old".to_owned(),
            })
            .await
        }));
    }
    for task in tasks {
        let tok = task.await.expect("join").expect("token");
        assert_eq!(tok, "at-rotated-1");
    }
    // Cross-process lock + reload-under-lock ensures only 1 IdP refresh occurred!
    assert_eq!(server.refresh_calls.load(Ordering::SeqCst), 1);

    store_a.shutdown().await;
    store_b.shutdown().await;
    server.stop().await;
}

#[tokio::test]
async fn after_rejection_does_not_pass_through_stale_token_from_coalesced_if_needed() {
    let temp = tempfile::tempdir().expect("temp dir");
    let issuer_holder: Arc<std::sync::Mutex<String>> =
        Arc::new(std::sync::Mutex::new(String::new()));
    let issuer_srv = Arc::clone(&issuer_holder);
    let server = MockIdpServer::start(move |method, target, _body, refresh_calls, _| {
        let issuer = issuer_srv.lock().expect("lock").clone();
        match (method.as_str(), target.as_str()) {
            ("GET", "/.well-known/openid-configuration") => {
                MockResponse::json("200 OK", &discovery_json(&issuer))
            }
            ("POST", "/oauth/token") => {
                refresh_calls.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(
                    "200 OK",
                    &json!({
                        "access_token": "at-brand-new",
                        "refresh_token": "rt-brand-new",
                        "expires_in": 3600
                    }),
                )
            }
            _ => MockResponse::json("404 Not Found", &json!({})),
        }
    })
    .await;
    *issuer_holder.lock().expect("lock") = server.base_url.clone();

    let store = Arc::new(make_store(temp.path(), &server.base_url));
    // Session is NOT near expiry, so an IfNeeded refresh under lock returns `at-old`.
    seed_session(
        &store,
        &server.base_url,
        "at-old",
        "rt-old",
        now_unix_secs() + 3600,
    )
    .await;

    // Simulate an in-flight IfNeeded returning `at-old` by injecting a watch channel directly.
    let (tx, rx) = watch::channel(None);
    {
        let mut gate = store.refresh_gate.lock().await;
        gate.inflight = Some(rx);
    }

    let store_clone = Arc::clone(&store);
    let caller = tokio::spawn(async move {
        store_clone
            .bearer_token(BearerTokenRefresh::AfterRejection {
                rejected_token: "at-old".to_owned(),
            })
            .await
    });

    tokio::time::sleep(Duration::from_millis(20)).await;
    {
        let mut gate = store.refresh_gate.lock().await;
        gate.inflight = None;
    }
    tx.send(Some(Ok("at-old".to_owned()))).expect("send stale");

    // Must NOT return `at-old`; must re-enter once and force refresh to `at-brand-new`.
    let token = caller.await.expect("join").expect("fresh token");
    assert_eq!(token, "at-brand-new");
    assert_eq!(server.refresh_calls.load(Ordering::SeqCst), 1);

    store.shutdown().await;
    server.stop().await;
}

#[tokio::test]
async fn dropped_caller_still_persists_rotated_session_and_pending_save_recovers() {
    let temp = tempfile::tempdir().expect("temp dir");
    let issuer_holder: Arc<std::sync::Mutex<String>> =
        Arc::new(std::sync::Mutex::new(String::new()));
    let issuer_srv = Arc::clone(&issuer_holder);
    let entered = Arc::new(Notify::new());
    let entered_srv = Arc::clone(&entered);

    let server = MockIdpServer::start(move |method, target, _body, refresh_calls, _| {
        let issuer = issuer_srv.lock().expect("lock").clone();
        match (method.as_str(), target.as_str()) {
            ("GET", "/.well-known/openid-configuration") => {
                MockResponse::json("200 OK", &discovery_json(&issuer))
            }
            ("POST", "/oauth/token") => {
                let n = refresh_calls.fetch_add(1, Ordering::SeqCst) + 1;
                entered_srv.notify_one();
                std::thread::sleep(Duration::from_millis(120));
                MockResponse::json(
                    "200 OK",
                    &json!({
                        "access_token": format!("at-rot-{n}"),
                        "refresh_token": format!("rt-rot-{n}"),
                        "expires_in": 3600
                    }),
                )
            }
            _ => MockResponse::json("404 Not Found", &json!({})),
        }
    })
    .await;
    *issuer_holder.lock().expect("lock") = server.base_url.clone();

    let store = Arc::new(make_store(temp.path(), &server.base_url));
    seed_session(
        &store,
        &server.base_url,
        "at-0",
        "rt-0",
        now_unix_secs() + 10,
    )
    .await;

    // 1. Start refresh and drop caller future mid-flight.
    {
        let s1 = Arc::clone(&store);
        let fut = s1.bearer_token(BearerTokenRefresh::IfNeeded);
        tokio::pin!(fut);
        tokio::select! {
            _ = &mut fut => panic!("should still be waiting on server"),
            () = entered.notified() => {}
        }
    }
    // shutdown() awaits and reclaims the owned detached task!
    store.shutdown().await;
    // Disk now holds `at-rot-1` even though the caller dropped!
    let tok = store
        .bearer_token(BearerTokenRefresh::IfNeeded)
        .await
        .expect("persisted rotated token");
    assert_eq!(tok, "at-rot-1");

    // 2. Inject disk write failure -> buffers pending_save in memory -> next call flushes it!
    store.fail_next_save.store(true, Ordering::SeqCst);
    let tok2 = store
        .bearer_token(BearerTokenRefresh::AfterRejection {
            rejected_token: "at-rot-1".to_owned(),
        })
        .await
        .expect("still returns token on transient save error");
    assert_eq!(tok2, "at-rot-2");
    assert!(store.refresh_gate.lock().await.pending_save.is_some());

    // Next call flushes pending_save to disk without hitting IdP again.
    let calls_before = server.refresh_calls.load(Ordering::SeqCst);
    let tok3 = store
        .bearer_token(BearerTokenRefresh::IfNeeded)
        .await
        .expect("flushed pending save");
    assert_eq!(tok3, "at-rot-2");
    assert!(store.refresh_gate.lock().await.pending_save.is_none());
    assert_eq!(server.refresh_calls.load(Ordering::SeqCst), calls_before);

    store.shutdown().await;
    server.stop().await;
}

#[tokio::test]
async fn invalid_grant_sets_snapshot_terminal_reauth_and_relogin_recovers() {
    let temp = tempfile::tempdir().expect("temp dir");
    let issuer_holder: Arc<std::sync::Mutex<String>> =
        Arc::new(std::sync::Mutex::new(String::new()));
    let issuer_srv = Arc::clone(&issuer_holder);
    let server = MockIdpServer::start(move |method, target, _body, refresh_calls, revoke_calls| {
        let issuer = issuer_srv.lock().expect("lock").clone();
        match (method.as_str(), target.as_str()) {
            ("GET", "/.well-known/openid-configuration") => {
                MockResponse::json("200 OK", &discovery_json(&issuer))
            }
            ("POST", "/oauth/token") => {
                refresh_calls.fetch_add(1, Ordering::SeqCst);
                MockResponse::json("400 Bad Request", &json!({ "error": "invalid_grant" }))
            }
            ("POST", "/oauth/revoke") => {
                revoke_calls.fetch_add(1, Ordering::SeqCst);
                MockResponse::json("500 Internal Server Error", &json!({ "error": "boom" }))
            }
            _ => MockResponse::json("404 Not Found", &json!({})),
        }
    })
    .await;
    *issuer_holder.lock().expect("lock") = server.base_url.clone();

    let store = make_store(temp.path(), &server.base_url);
    seed_session(
        &store,
        &server.base_url,
        "at-bad",
        "rt-bad",
        now_unix_secs() + 10,
    )
    .await;

    let err1 = store
        .bearer_token(BearerTokenRefresh::IfNeeded)
        .await
        .expect_err("invalid_grant requires reauth");
    assert!(matches!(err1, AuthTokenError::ReauthRequired { .. }));
    assert_eq!(server.refresh_calls.load(Ordering::SeqCst), 1);

    // Registration metadata retained, session cleared
    let st = store.status().await.expect("status");
    assert_eq!(st.state, SiwcAuthState::ReauthRequired);
    assert_eq!(st.email.as_deref(), Some("alice@example.com"));

    // Subsequent call does not hit IdP again
    let err2 = store
        .bearer_token(BearerTokenRefresh::IfNeeded)
        .await
        .expect_err("still reauth required");
    assert!(matches!(err2, AuthTokenError::ReauthRequired { .. }));
    assert_eq!(server.refresh_calls.load(Ordering::SeqCst), 1);

    // Login lock rejects concurrent login
    let _guard = store.acquire_login_lock().await.expect("first login lock");
    assert!(matches!(
        store.acquire_login_lock().await,
        Err(SiwcStoreError::LoginInProgress)
    ));
    drop(_guard);

    // Re-login clears terminal_reauth and restores token
    seed_session(
        &store,
        &server.base_url,
        "at-fresh",
        "rt-fresh",
        now_unix_secs() + 3600,
    )
    .await;
    assert_eq!(
        store
            .bearer_token(BearerTokenRefresh::IfNeeded)
            .await
            .expect("recovered"),
        "at-fresh"
    );

    // Logout clears local session even when remote revocation returns 500
    let cancel = CancellationToken::new();
    let out = store.logout(false, true, &cancel).await.expect("logout ok");
    assert!(out.had_session);
    assert!(!out.forgot_registration);
    assert!(out.revocation_warning.is_some());
    assert!(server.revoke_calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        store.status().await.expect("status").state,
        SiwcAuthState::ReauthRequired
    );

    // Logout with --forget removes registration completely
    let out2 = store.logout(true, false, &cancel).await.expect("forget ok");
    assert!(out2.forgot_registration);
    assert_eq!(
        store.status().await.expect("status").state,
        SiwcAuthState::SignedOut
    );

    store.shutdown().await;
    server.stop().await;
}

#[tokio::test]
async fn login_session_completes_via_manual_callback_and_survives_dropped_manual_channel() {
    use aws_lc_rs::{
        rand::SystemRandom,
        rsa::{KeyPair, KeySize},
        signature::{KeyPair as _, RSA_PKCS1_SHA256},
    };
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let keypair = Arc::new(KeyPair::generate(KeySize::Rsa2048).expect("rsa key"));
    let (n_b64, e_b64) = {
        let der = keypair.public_key().as_ref();
        fn read_tlv(input: &[u8], tag: u8) -> (&[u8], &[u8]) {
            assert_eq!(input[0], tag);
            let (len, hdr) = if input[1] & 0x80 == 0 {
                (input[1] as usize, 2)
            } else {
                let c = (input[1] & 0x7f) as usize;
                let mut l = 0usize;
                for &b in &input[2..2 + c] {
                    l = (l << 8) | b as usize;
                }
                (l, 2 + c)
            };
            (&input[hdr..hdr + len], &input[hdr + len..])
        }
        let (seq, _) = read_tlv(der, 0x30);
        let (n_raw, rest) = read_tlv(seq, 0x02);
        let (e_raw, _) = read_tlv(rest, 0x02);
        (
            URL_SAFE_NO_PAD.encode(n_raw.strip_prefix(&[0]).unwrap_or(n_raw)),
            URL_SAFE_NO_PAD.encode(e_raw.strip_prefix(&[0]).unwrap_or(e_raw)),
        )
    };

    let issuer_holder: Arc<std::sync::Mutex<String>> =
        Arc::new(std::sync::Mutex::new(String::new()));
    let nonce_holder: Arc<std::sync::Mutex<String>> =
        Arc::new(std::sync::Mutex::new(String::new()));
    let issuer_srv = Arc::clone(&issuer_holder);
    let nonce_srv = Arc::clone(&nonce_holder);
    let keypair_srv = Arc::clone(&keypair);
    let jwks = json!({
        "keys": [{
            "kty": "RSA",
            "kid": "k1",
            "use": "sig",
            "alg": "RS256",
            "n": n_b64,
            "e": e_b64
        }]
    });

    let server = MockIdpServer::start(move |method, target, _body, _, _| {
        let issuer = issuer_srv.lock().expect("lock").clone();
        match (method.as_str(), target.as_str()) {
            ("GET", "/.well-known/openid-configuration") => {
                MockResponse::json("200 OK", &discovery_json(&issuer))
            }
            ("GET", "/jwks.json") => MockResponse::json("200 OK", &jwks),
            ("POST", "/oauth/token") => {
                let nonce = nonce_srv.lock().expect("lock").clone();
                let header_b64 = URL_SAFE_NO_PAD
                    .encode(serde_json::to_vec(&json!({ "alg": "RS256", "kid": "k1" })).unwrap());
                let payload_b64 = URL_SAFE_NO_PAD.encode(
                    serde_json::to_vec(&json!({
                        "iss": issuer,
                        "sub": "user_login_1",
                        "aud": "oaiapp_issued_1",
                        "exp": now_unix_secs() + 3600,
                        "nonce": nonce,
                        "email": "bob@example.com"
                    }))
                    .unwrap(),
                );
                let signing_input = format!("{header_b64}.{payload_b64}");
                let mut sig = vec![0u8; keypair_srv.public_modulus_len()];
                keypair_srv
                    .sign(
                        &RSA_PKCS1_SHA256,
                        &SystemRandom::new(),
                        signing_input.as_bytes(),
                        &mut sig,
                    )
                    .expect("sign");
                let id_token = format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig));
                MockResponse::json(
                    "200 OK",
                    &json!({
                        "access_token": "at-login-1",
                        "refresh_token": "rt-login-1",
                        "id_token": id_token,
                        "expires_in": 3600
                    }),
                )
            }
            ("GET", "/v1/models") => MockResponse::json(
                "200 OK",
                &json!({
                    "models": [
                        { "slug": "gpt-5.4", "visibility": "list" },
                        { "slug": "gpt-5.4-mini", "visibility": "list" }
                    ]
                }),
            ),
            _ => MockResponse::json("404 Not Found", &json!({})),
        }
    })
    .await;
    *issuer_holder.lock().expect("lock") = server.base_url.clone();

    let temp = tempfile::tempdir().expect("temp dir");
    let paths = XdgPaths::from_parts(
        temp.path().join("home"),
        Some(temp.path().join("config")),
        Some(temp.path().join("state")),
    )
    .with_data_home(temp.path().join("data"));
    let store = Arc::new(make_store(&paths.managed_config_dir(), &server.base_url));
    let cancel = CancellationToken::new();

    let session = ChatGptSiwcLoginSession::start(
        paths.clone(),
        Arc::clone(&store),
        ChatGptSiwcLoginOptions {
            reauth: false,
            alias: None,
            api_base_url: Some(format!("{}/v1", server.base_url)),
        },
        &cancel,
    )
    .await
    .expect("start login session");

    // Extract state & nonce from authorize URL
    let auth_url = session.authorize_url().to_owned();
    let query = auth_url.split_once('?').expect("query").1;
    let mut state = String::new();
    let mut nonce = String::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "state" {
                state = v.to_owned();
            } else if k == "nonce" {
                nonce = v.to_owned();
            }
        }
    }
    *nonce_holder.lock().expect("lock") = nonce;

    let manual_url = format!(
        "{}?code=manual-code-1&state={state}&client_id=oaiapp_issued_1",
        session.redirect_uri()
    );
    let parsed = session
        .parse_manual_callback(&manual_url)
        .expect("parse manual callback");
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(parsed).expect("send manual callback");

    let outcome = session
        .complete(Duration::from_secs(10), Some(rx), cancel)
        .await
        .expect("login succeeds");
    assert_eq!(outcome.commit.email.as_deref(), Some("bob@example.com"));
    assert_eq!(outcome.default_model.as_deref(), Some("gpt-5.4"));
    assert_eq!(
        outcome
            .discovered_catalog
            .as_ref()
            .expect("catalog")
            .models()
            .len(),
        2
    );

    store.shutdown().await;
    server.stop().await;
}
