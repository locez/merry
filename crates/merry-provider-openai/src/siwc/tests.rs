use super::{
    id_token::{JwkKey, JwksDocument, verify_id_token_at},
    *,
};
use aws_lc_rs::{
    rand::SystemRandom,
    rsa::{KeyPair, KeySize},
    signature::{KeyPair as _, RSA_PKCS1_SHA256},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use std::{
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
};
use tokio_util::sync::CancellationToken;

struct TestRsaSigner {
    keypair: KeyPair,
    kid: String,
    n_b64: String,
    e_b64: String,
}

impl TestRsaSigner {
    fn generate(kid: &str) -> Self {
        let keypair = KeyPair::generate(KeySize::Rsa2048).expect("generate RSA-2048 test key");
        let (n_b64, e_b64) = {
            let (n, e) = parse_pkcs1_rsa_public_key_der(keypair.public_key().as_ref());
            (URL_SAFE_NO_PAD.encode(n), URL_SAFE_NO_PAD.encode(e))
        };
        Self {
            keypair,
            kid: kid.to_owned(),
            n_b64,
            e_b64,
        }
    }

    fn jwk(&self) -> JwkKey {
        JwkKey {
            kty: "RSA".to_owned(),
            kid: Some(self.kid.clone()),
            key_use: Some("sig".to_owned()),
            alg: Some("RS256".to_owned()),
            n: Some(self.n_b64.clone()),
            e: Some(self.e_b64.clone()),
        }
    }

    fn jwks(&self) -> JwksDocument {
        JwksDocument {
            keys: vec![self.jwk()],
        }
    }

    fn jwks_json(&self) -> Value {
        json!({
            "keys": [{
                "kty": "RSA",
                "kid": self.kid,
                "use": "sig",
                "alg": "RS256",
                "n": self.n_b64,
                "e": self.e_b64
            }]
        })
    }

    fn sign_jwt(&self, header: &Value, payload: &Value) -> String {
        let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).expect("header json"));
        let payload_b64 =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).expect("payload json"));
        let signing_input = format!("{header_b64}.{payload_b64}");
        let mut sig = vec![0u8; self.keypair.public_modulus_len()];
        self.keypair
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                signing_input.as_bytes(),
                &mut sig,
            )
            .expect("sign RS256 JWT");
        let sig_b64 = URL_SAFE_NO_PAD.encode(&sig);
        format!("{signing_input}.{sig_b64}")
    }
}

fn parse_pkcs1_rsa_public_key_der(der: &[u8]) -> (&[u8], &[u8]) {
    fn read_tlv(input: &[u8], expected_tag: u8) -> (&[u8], &[u8]) {
        assert_eq!(input[0], expected_tag, "unexpected DER tag");
        let (len, header_len) = if input[1] & 0x80 == 0 {
            (input[1] as usize, 2)
        } else {
            let count = (input[1] & 0x7f) as usize;
            let mut len = 0usize;
            for &b in &input[2..2 + count] {
                len = (len << 8) | b as usize;
            }
            (len, 2 + count)
        };
        let value = &input[header_len..header_len + len];
        let rest = &input[header_len + len..];
        (value, rest)
    }

    let (seq, rest) = read_tlv(der, 0x30);
    assert!(rest.is_empty());
    let (n_raw, seq_rest) = read_tlv(seq, 0x02);
    let (e_raw, seq_end) = read_tlv(seq_rest, 0x02);
    assert!(seq_end.is_empty());
    let n = n_raw.strip_prefix(&[0x00]).unwrap_or(n_raw);
    let e = e_raw.strip_prefix(&[0x00]).unwrap_or(e_raw);
    (n, e)
}

#[derive(Clone)]
struct MockHttpResponse {
    status: &'static str,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl MockHttpResponse {
    fn json(status: &'static str, value: &Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type", "application/json".to_owned())],
            body: serde_json::to_string(value).expect("serialize mock json"),
        }
    }
}

#[derive(Debug, Clone)]
struct RecordedHttpRequest {
    method: String,
    target: String,
    body: String,
}

struct MockOidcServer {
    base_url: String,
    recorded: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl MockOidcServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedHttpRequest, usize) -> MockHttpResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind mock OIDC listener");
        let port = listener.local_addr().expect("local addr").port();
        let base_url = format!("http://127.0.0.1:{port}");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = Arc::clone(&recorded);
        let counter = Arc::new(AtomicUsize::new(0));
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
                let recorded = Arc::clone(&recorded_clone);
                let counter = Arc::clone(&counter);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    if let Some(req) = read_http_request(&mut stream).await {
                        let idx = counter.fetch_add(1, Ordering::SeqCst);
                        recorded.lock().await.push(req.clone());
                        let resp = handler(&req, idx);
                        let mut raw = format!("HTTP/1.1 {}\r\n", resp.status);
                        for (k, v) in &resp.headers {
                            raw.push_str(&format!("{k}: {v}\r\n"));
                        }
                        raw.push_str(&format!(
                            "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp.body.len(),
                            resp.body
                        ));
                        let _ = stream.write_all(raw.as_bytes()).await;
                        let _ = stream.flush().await;
                    }
                });
            }
        });

        Self {
            base_url,
            recorded,
            shutdown,
            task,
        }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<RecordedHttpRequest> {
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
    Some(RecordedHttpRequest {
        method,
        target,
        body,
    })
}

#[test]
fn id_token_rs256_verification_accepts_valid_and_rejects_invalid_cases() {
    let signer = TestRsaSigner::generate("kid-1");
    let jwks = signer.jwks();
    let now = 1_765_000_000u64;
    let header = json!({ "alg": "RS256", "kid": "kid-1", "typ": "JWT" });
    let valid_payload = json!({
        "iss": "https://auth.openai.com",
        "sub": "user_123",
        "aud": "oaiapp_abc",
        "exp": now + 3600,
        "nbf": now - 10,
        "nonce": "nonce-xyz",
        "email": "alice@example.com",
        "name": "Alice"
    });
    let valid_jwt = signer.sign_jwt(&header, &valid_payload);

    let claims = verify_id_token_at(
        &valid_jwt,
        &jwks,
        "https://auth.openai.com",
        "oaiapp_abc",
        Some("nonce-xyz"),
        now,
    )
    .expect("valid RS256 token should verify");
    assert_eq!(claims.subject, "user_123");
    assert_eq!(claims.email.as_deref(), Some("alice@example.com"));

    // Tampered signature
    let mut tampered = valid_jwt.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    assert!(matches!(
        verify_id_token_at(
            &tampered,
            &jwks,
            "https://auth.openai.com",
            "oaiapp_abc",
            Some("nonce-xyz"),
            now
        ),
        Err(SiwcError::InvalidIdToken { .. })
    ));

    // alg = HS256 / none rejected
    for bad_alg in ["HS256", "none"] {
        let bad_jwt = signer.sign_jwt(&json!({ "alg": bad_alg, "kid": "kid-1" }), &valid_payload);
        assert!(matches!(
            verify_id_token_at(
                &bad_jwt,
                &jwks,
                "https://auth.openai.com",
                "oaiapp_abc",
                Some("nonce-xyz"),
                now
            ),
            Err(SiwcError::InvalidIdToken { .. })
        ));
    }

    // Non-3-part JWT rejected
    assert!(
        verify_id_token_at(
            "a.b",
            &jwks,
            "https://auth.openai.com",
            "oaiapp_abc",
            None,
            now
        )
        .is_err()
    );

    // Wrong iss / aud / nonce / expired exp / future nbf / empty sub
    let bad_payloads = vec![
        json!({ "iss": "https://evil.example", "sub": "u", "aud": "oaiapp_abc", "exp": now + 60, "nonce": "nonce-xyz" }),
        json!({ "iss": "https://auth.openai.com", "sub": "u", "aud": "wrong_client", "exp": now + 60, "nonce": "nonce-xyz" }),
        json!({ "iss": "https://auth.openai.com", "sub": "u", "aud": "oaiapp_abc", "exp": now + 60, "nonce": "wrong" }),
        json!({ "iss": "https://auth.openai.com", "sub": "u", "aud": "oaiapp_abc", "exp": now - 61, "nonce": "nonce-xyz" }),
        json!({ "iss": "https://auth.openai.com", "sub": "u", "aud": "oaiapp_abc", "exp": now + 600, "nbf": now + 61, "nonce": "nonce-xyz" }),
        json!({ "iss": "https://auth.openai.com", "sub": "   ", "aud": "oaiapp_abc", "exp": now + 60, "nonce": "nonce-xyz" }),
        // Multi-aud missing or wrong azp
        json!({ "iss": "https://auth.openai.com", "sub": "u", "aud": ["oaiapp_abc", "other"], "exp": now + 60, "nonce": "nonce-xyz" }),
        json!({ "iss": "https://auth.openai.com", "sub": "u", "aud": ["oaiapp_abc", "other"], "azp": "other", "exp": now + 60, "nonce": "nonce-xyz" }),
        // Single-aud with mismatched azp (OIDC Core §3.1.3.7 Rule 5)
        json!({ "iss": "https://auth.openai.com", "sub": "u", "aud": "oaiapp_abc", "azp": "other_client", "exp": now + 60, "nonce": "nonce-xyz" }),
    ];
    for payload in bad_payloads {
        let jwt = signer.sign_jwt(&header, &payload);
        assert!(
            verify_id_token_at(
                &jwt,
                &jwks,
                "https://auth.openai.com",
                "oaiapp_abc",
                Some("nonce-xyz"),
                now
            )
            .is_err(),
            "expected rejection for payload {payload}"
        );
    }

    // Multi-aud with matching azp succeeds
    let multi_aud = signer.sign_jwt(
        &header,
        &json!({
            "iss": "https://auth.openai.com",
            "sub": "u",
            "aud": ["oaiapp_abc", "other"],
            "azp": "oaiapp_abc",
            "exp": now + 60,
            "nonce": "nonce-xyz"
        }),
    );
    assert!(
        verify_id_token_at(
            &multi_aud,
            &jwks,
            "https://auth.openai.com",
            "oaiapp_abc",
            Some("nonce-xyz"),
            now
        )
        .is_ok()
    );

    // Reject weak exponent e = 1
    let mut bad_e_jwk = signer.jwk();
    bad_e_jwk.e = Some(URL_SAFE_NO_PAD.encode([1u8]));
    let bad_e_jwks = JwksDocument {
        keys: vec![bad_e_jwk],
    };
    assert!(
        verify_id_token_at(
            &valid_jwt,
            &bad_e_jwks,
            "https://auth.openai.com",
            "oaiapp_abc",
            Some("nonce-xyz"),
            now
        )
        .is_err()
    );
}

#[test]
fn rfc3986_encoding_and_url_validation_enforce_protocol_invariants() {
    assert_eq!(rfc3986_encode("a b+c~-._/"), "a%20b%2Bc~-._%2F");
    assert!(!rfc3986_encode("openid profile").contains('+'));

    // https:// issuer rejects http://127.0.0.1 discovery endpoints (anti-downgrade)
    assert!(
        validate_discovery_endpoint_url("token_endpoint", "http://127.0.0.1:8080/token", false)
            .is_err()
    );
    assert!(
        validate_discovery_endpoint_url("token_endpoint", "http://127.0.0.1:8080/token", true)
            .is_ok()
    );

    // Manual callback parser enforces exact origin + port + path, no userinfo/fragment
    let expected = "http://127.0.0.1:1455/auth/callback";
    let parsed = parse_manual_callback_url(
        "http://127.0.0.1:1455/auth/callback?code=c1&state=s1&client_id=oaiapp_1",
        expected,
    )
    .expect("valid manual callback");
    assert_eq!(parsed.code.as_deref(), Some("c1"));
    assert_eq!(parsed.state.as_deref(), Some("s1"));
    assert_eq!(parsed.client_id.as_deref(), Some("oaiapp_1"));

    for bad in [
        "http://127.0.0.1:9999/auth/callback?code=c1&state=s1",
        "http://localhost:1455/auth/callback?code=c1&state=s1",
        "http://user:pass@127.0.0.1:1455/auth/callback?code=c1&state=s1",
        "http://127.0.0.1:1455/auth/callback?code=c1&state=s1#frag",
    ] {
        assert!(parse_manual_callback_url(bad, expected).is_err());
    }
}

#[tokio::test]
async fn oauth_full_flow_scope_checks_redaction_redirects_and_retries() {
    let signer = Arc::new(TestRsaSigner::generate("k1"));
    let signer_for_server = Arc::clone(&signer);
    let now = super::id_token::current_unix_secs().expect("clock");
    let nonce_slot: Arc<std::sync::Mutex<String>> = Arc::new(std::sync::Mutex::new(String::new()));
    let nonce_for_server = Arc::clone(&nonce_slot);
    let issuer_slot: Arc<std::sync::Mutex<String>> = Arc::new(std::sync::Mutex::new(String::new()));
    let issuer_for_server = Arc::clone(&issuer_slot);
    let revoke_calls = Arc::new(AtomicUsize::new(0));
    let revoke_calls_srv = Arc::clone(&revoke_calls);

    let server = MockOidcServer::start(move |req, _idx| {
        let issuer = issuer_for_server.lock().expect("issuer lock").clone();
        match (req.method.as_str(), req.target.as_str()) {
            ("GET", "/.well-known/openid-configuration") => MockHttpResponse::json(
                "200 OK",
                &json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}/oauth/token"),
                    "jwks_uri": format!("{issuer}/jwks.json"),
                    "revocation_endpoint": format!("{issuer}/oauth/revoke")
                }),
            ),
            ("GET", "/jwks.json") => {
                MockHttpResponse::json("200 OK", &signer_for_server.jwks_json())
            }
            ("POST", "/oauth/token") => {
                if req.body.contains("grant_type=authorization_code") {
                    if req.body.contains("code=missing-scope-code") {
                        let nonce = nonce_for_server.lock().expect("nonce lock").clone();
                        let id_token = signer_for_server.sign_jwt(
                            &json!({ "alg": "RS256", "kid": "k1" }),
                            &json!({
                                "iss": issuer,
                                "sub": "user_1",
                                "aud": "oaiapp_dyn",
                                "exp": now + 3600,
                                "nonce": nonce,
                                "email": "u@example.com"
                            }),
                        );
                        return MockHttpResponse::json(
                            "200 OK",
                            &json!({
                                "access_token": "at-secret-1",
                                "refresh_token": "rt-secret-1",
                                "id_token": id_token,
                                "expires_in": 3600,
                                "scope": "openid profile email"
                            }),
                        );
                    }
                    if req.body.contains("code=redirect-code") {
                        return MockHttpResponse {
                            status: "302 Found",
                            headers: vec![("Location", format!("{issuer}/evil"))],
                            body: String::new(),
                        };
                    }
                    if req.body.contains("code=big-error-code") {
                        let giant = format!(
                            "{{\"error\":\"invalid_grant\",\"leak\":\"{}\"}}",
                            "SUPER_SECRET_MARKER_".repeat(500)
                        );
                        return MockHttpResponse {
                            status: "400 Bad Request",
                            headers: vec![("Content-Type", "application/json".to_owned())],
                            body: giant,
                        };
                    }
                    if req.body.contains("code=server-500-code") {
                        return MockHttpResponse::json(
                            "500 Internal Server Error",
                            &json!({ "error": "server_error" }),
                        );
                    }
                    let nonce = nonce_for_server.lock().expect("nonce lock").clone();
                    let id_token = signer_for_server.sign_jwt(
                        &json!({ "alg": "RS256", "kid": "k1" }),
                        &json!({
                            "iss": issuer,
                            "sub": "user_1",
                            "aud": "oaiapp_dyn",
                            "exp": now + 3600,
                            "nonce": nonce,
                            "email": "u@example.com"
                        }),
                    );
                    // Omit `scope` to verify RFC 6749 §5.1 fallback to PLAN_USAGE_SCOPES.
                    MockHttpResponse::json(
                        "200 OK",
                        &json!({
                            "access_token": "at-secret-ok",
                            "refresh_token": "rt-secret-ok",
                            "id_token": id_token,
                            "expires_in": 3600
                        }),
                    )
                } else {
                    // Refresh flow
                    assert!(
                        !req.body.contains("scope="),
                        "refresh request must omit scope"
                    );
                    if req.body.contains("refresh_token=rt-revoked") {
                        return MockHttpResponse::json(
                            "400 Bad Request",
                            &json!({ "error": "refresh_token_reused" }),
                        );
                    }
                    if req.body.contains("refresh_token=rt-503") {
                        return MockHttpResponse::json(
                            "503 Service Unavailable",
                            &json!({ "error": "temporarily_unavailable" }),
                        );
                    }
                    if req.body.contains("refresh_token=rt-wrong-sub") {
                        let wrong_id = signer_for_server.sign_jwt(
                            &json!({ "alg": "RS256", "kid": "k1" }),
                            &json!({
                                "iss": issuer,
                                "sub": "user_2_imposter",
                                "aud": "oaiapp_dyn",
                                "exp": now + 3600
                            }),
                        );
                        return MockHttpResponse::json(
                            "200 OK",
                            &json!({
                                "access_token": "at-refreshed",
                                "id_token": wrong_id,
                                "expires_in": 3600
                            }),
                        );
                    }
                    if req.body.contains("refresh_token=rt-missing-scope") {
                        return MockHttpResponse::json(
                            "200 OK",
                            &json!({
                                "access_token": "at-refreshed",
                                "scope": "openid email",
                                "expires_in": 3600
                            }),
                        );
                    }
                    if req.body.contains("refresh_token=rt-expires-zero") {
                        return MockHttpResponse::json(
                            "200 OK",
                            &json!({ "access_token": "at-refreshed", "expires_in": 0 }),
                        );
                    }
                    if req.body.contains("refresh_token=rt-expires-overflow") {
                        return MockHttpResponse::json(
                            "200 OK",
                            &json!({ "access_token": "at-refreshed", "expires_in": u64::MAX }),
                        );
                    }
                    MockHttpResponse::json(
                        "200 OK",
                        &json!({
                            "access_token": "at-refreshed",
                            "refresh_token": "rt-refreshed",
                            "expires_in": 3600
                        }),
                    )
                }
            }
            ("POST", "/oauth/revoke") => {
                let n = revoke_calls_srv.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    MockHttpResponse {
                        status: "502 Bad Gateway",
                        headers: vec![],
                        body: "bad gateway".to_owned(),
                    }
                } else {
                    MockHttpResponse {
                        status: "200 OK",
                        headers: vec![],
                        body: String::new(),
                    }
                }
            }
            _ => MockHttpResponse {
                status: "404 Not Found",
                headers: vec![],
                body: String::new(),
            },
        }
    })
    .await;

    *issuer_slot.lock().expect("issuer lock") = server.base_url.clone();
    let cfg = SiwcClientConfig::new(
        server.base_url.clone(),
        DEFAULT_RESOURCE,
        SiwcClientMode::Dynamic {
            agent_name_hint: "merry".to_owned(),
        },
    )
    .expect("valid loopback config");
    let client = SiwcOAuthClient::new(cfg).expect("oauth client");
    let cancel = CancellationToken::new();
    let discovery = client.discover(&cancel).await.expect("discover");

    let pending = client
        .begin_authorization(
            &discovery,
            "http://127.0.0.1:1455/auth/callback",
            "urn:uuid:11111111-1111-4111-8111-111111111111",
            None,
        )
        .expect("begin auth");
    // Extract nonce from authorize URL for mock ID token signing.
    let parsed_auth = reqwest::Url::parse(pending.authorize_url()).expect("parse authorize url");
    let nonce = parsed_auth
        .query_pairs()
        .find(|(k, _)| k == "nonce")
        .map(|(_, v)| v.into_owned())
        .expect("nonce param");
    *nonce_slot.lock().expect("nonce lock") = nonce;
    assert!(pending.authorize_url().contains("scope=openid%20profile"));
    assert!(pending.authorize_url().contains("agent_name_hint=merry"));
    assert!(
        pending
            .authorize_url()
            .contains("client_id=dynamic_agent_client")
    );

    // State mismatch checked BEFORE error/code
    let bad_state = LoopbackCallbackParams {
        state: Some("wrong".to_owned()),
        error: Some("access_denied".to_owned()),
        ..Default::default()
    };
    assert!(matches!(
        client.validate_callback(&pending, &bad_state),
        Err(SiwcError::StateMismatch)
    ));

    // Dynamic registration callback must carry issued client_id != dynamic_agent_client
    let cb = LoopbackCallbackParams {
        code: Some("auth-code-ok".to_owned()),
        state: Some(pending.state().to_owned()),
        client_id: Some("oaiapp_dyn".to_owned()),
        ..Default::default()
    };
    let validated = client
        .validate_callback(&pending, &cb)
        .expect("valid callback");
    let exchanged = client
        .exchange_code(&discovery, &pending, &validated, &cancel)
        .await
        .expect("exchange succeeds");
    assert_eq!(exchanged.client_id, "oaiapp_dyn");
    assert!(
        exchanged
            .granted_scopes
            .iter()
            .any(|s| s == PLAN_USAGE_SCOPE)
    );

    // Debug redaction checks
    let pending_dbg = format!("{pending:?}");
    assert!(!pending_dbg.contains(pending.state()));
    let validated_dbg = format!("{validated:?}");
    assert!(!validated_dbg.contains("auth-code-ok"));
    let exchanged_dbg = format!("{exchanged:?}");
    assert!(!exchanged_dbg.contains("at-secret-ok"));
    assert!(!exchanged_dbg.contains("rt-secret-ok"));
    assert!(!exchanged_dbg.contains(&exchanged.id_token));

    // Missing plan usage scope rejected
    let missing_scope_cb = client
        .validate_callback(
            &pending,
            &LoopbackCallbackParams {
                code: Some("missing-scope-code".to_owned()),
                state: Some(pending.state().to_owned()),
                client_id: Some("oaiapp_dyn".to_owned()),
                scope: Some("openid profile email".to_owned()),
                ..Default::default()
            },
        )
        .expect("cb");
    assert_eq!(
        missing_scope_cb.callback_scopes(),
        Some(
            &[
                "openid".to_owned(),
                "profile".to_owned(),
                "email".to_owned()
            ][..]
        )
    );
    let identity_only = client
        .exchange_code(&discovery, &pending, &missing_scope_cb, &cancel)
        .await
        .expect("identity-only sign-in succeeds without plan usage scope");
    assert!(!identity_only.has_plan_usage_scope());

    // 302 redirect rejected by Policy::none()
    let redir_cb = client
        .validate_callback(
            &pending,
            &LoopbackCallbackParams {
                code: Some("redirect-code".to_owned()),
                state: Some(pending.state().to_owned()),
                client_id: Some("oaiapp_dyn".to_owned()),
                ..Default::default()
            },
        )
        .expect("cb");
    assert!(matches!(
        client
            .exchange_code(&discovery, &pending, &redir_cb, &cancel)
            .await,
        Err(SiwcError::Transient { .. })
    ));

    // Oversized (> 8 KiB) error body dropped completely (no leak, no invalid_grant parse)
    let big_err_cb = client
        .validate_callback(
            &pending,
            &LoopbackCallbackParams {
                code: Some("big-error-code".to_owned()),
                state: Some(pending.state().to_owned()),
                client_id: Some("oaiapp_dyn".to_owned()),
                ..Default::default()
            },
        )
        .expect("cb");
    let big_err = client
        .exchange_code(&discovery, &pending, &big_err_cb, &cancel)
        .await
        .expect_err("oversized error must fail");
    assert!(!big_err.to_string().contains("SUPER_SECRET_MARKER"));
    assert!(matches!(big_err, SiwcError::Transient { .. }));

    // One-time code on 500 is NOT retried (exactly 1 POST)
    let before = server.recorded.lock().await.len();
    let err_500_cb = client
        .validate_callback(
            &pending,
            &LoopbackCallbackParams {
                code: Some("server-500-code".to_owned()),
                state: Some(pending.state().to_owned()),
                client_id: Some("oaiapp_dyn".to_owned()),
                ..Default::default()
            },
        )
        .expect("cb");
    assert!(matches!(
        client
            .exchange_code(&discovery, &pending, &err_500_cb, &cancel)
            .await,
        Err(SiwcError::Transient { .. })
    ));
    assert_eq!(server.recorded.lock().await.len() - before, 1);

    // Invalid reauth client_id (dynamic sentinel / whitespace) rejected before browser launch
    for bad_client_id in [DYNAMIC_AGENT_CLIENT_ID, "   ", "bad client"] {
        assert!(matches!(
            client.begin_authorization(
                &discovery,
                "http://127.0.0.1:1455/auth/callback",
                "urn:uuid:11111111-1111-4111-8111-111111111111",
                Some(ReauthHint {
                    client_id: Some(bad_client_id.to_owned()),
                    ..Default::default()
                }),
            ),
            Err(SiwcError::InvalidConfig { .. })
        ));
    }

    // Refresh success, terminal InvalidGrant, Transient 503, and OIDC/expires_in rejections
    let refreshed = client
        .refresh_tokens(&discovery, "oaiapp_dyn", "rt-ok", "user_1", &cancel)
        .await
        .expect("refresh ok");
    assert_eq!(refreshed.access_token, "at-refreshed");
    assert!(!format!("{refreshed:?}").contains("at-refreshed"));
    assert!(matches!(
        client
            .refresh_tokens(&discovery, "oaiapp_dyn", "rt-revoked", "user_1", &cancel)
            .await,
        Err(SiwcError::InvalidGrant { ref code, .. }) if code == "refresh_token_reused"
    ));
    let literal_plus = parse_manual_callback_url(
        "http://127.0.0.1:1455/auth/callback?code=ac+plus&state=st+1&client_id=oaiapp+1&error_description=bad+grant",
        "http://127.0.0.1:1455/auth/callback",
    )
    .expect("parses callback with literal plus");
    assert_eq!(literal_plus.code.as_deref(), Some("ac+plus"));
    assert_eq!(literal_plus.state.as_deref(), Some("st+1"));
    assert_eq!(literal_plus.client_id.as_deref(), Some("oaiapp+1"));
    assert_eq!(literal_plus.error_description.as_deref(), Some("bad grant"));
    assert!(matches!(
        client
            .refresh_tokens(&discovery, "oaiapp_dyn", "rt-503", "user_1", &cancel)
            .await,
        Err(SiwcError::Transient { .. })
    ));
    assert!(matches!(
        client
            .refresh_tokens(&discovery, "oaiapp_dyn", "rt-wrong-sub", "user_1", &cancel)
            .await,
        Err(SiwcError::InvalidIdToken { .. })
    ));
    assert!(matches!(
        client
            .refresh_tokens(
                &discovery,
                "oaiapp_dyn",
                "rt-missing-scope",
                "user_1",
                &cancel
            )
            .await,
        Err(SiwcError::MissingPlanUsageScope)
    ));
    for bad_rt in ["rt-expires-zero", "rt-expires-overflow"] {
        assert!(matches!(
            client
                .refresh_tokens(&discovery, "oaiapp_dyn", bad_rt, "user_1", &cancel)
                .await,
            Err(SiwcError::MalformedTokenResponse)
        ));
    }

    // Revocation retries on 502 then succeeds on 200
    client
        .revoke_refresh_token(&discovery, "oaiapp_dyn", "rt-ok", &cancel)
        .await
        .expect("revocation succeeds after retry");
    assert_eq!(revoke_calls.load(Ordering::SeqCst), 2);

    server.stop().await;
}

#[tokio::test]
async fn loopback_server_handles_fallback_preconnect_404_state_mismatch_xss_and_cancel() {
    // Occupy 1455 (or if already occupied, fallback still triggers) to verify :0 fallback.
    let occupant = TcpListener::bind((Ipv4Addr::LOCALHOST, 1455)).await.ok();
    let server = SiwcLoopbackServer::bind()
        .await
        .expect("bind loopback with fallback");
    if occupant.is_some() {
        assert_ne!(server.port(), 1455);
    }
    let port = server.port();
    assert_eq!(
        server.redirect_uri(),
        format!("http://127.0.0.1:{port}/auth/callback")
    );
    drop(occupant);

    let cancel = CancellationToken::new();
    let expected_state = "state-expected-123";
    let wait_task = tokio::spawn(server.wait_for_callback(
        expected_state,
        Duration::from_secs(10),
        cancel.clone(),
    ));

    // 1. Open an idle speculative preconnect socket and leave it open — must not block real requests!
    let _idle_preconnect = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect idle preconnect");

    // 2. /favicon.ico returns 404 and server keeps listening
    let resp_404 =
        send_raw_http(port, "GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await;
    assert!(resp_404.starts_with("HTTP/1.1 404 Not Found"));

    // 3. State mismatch even with error=access_denied returns 400 and keeps listening
    let resp_400 = send_raw_http(
        port,
        "GET /auth/callback?state=wrong&error=access_denied HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert!(resp_400.starts_with("HTTP/1.1 400 Bad Request"));

    // 4. Matching state with XSS payload in error_description returns escaped 200 HTML
    let resp_200 = send_raw_http(
        port,
        "GET /auth/callback?state=state-expected-123&error=access_denied&error_description=%3Cscript%3Ealert(1)%3C/script%3E HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert!(resp_200.starts_with("HTTP/1.1 200 OK"));
    assert!(resp_200.contains("Cache-Control: no-store"));
    assert!(resp_200.contains("Referrer-Policy: no-referrer"));
    assert!(resp_200.contains("X-Content-Type-Options: nosniff"));
    assert!(resp_200.contains("history.replaceState"));
    assert!(!resp_200.contains("<script>alert(1)</script>"));
    assert!(resp_200.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

    let params = wait_task
        .await
        .expect("join wait")
        .expect("callback received");
    assert_eq!(params.state.as_deref(), Some(expected_state));
    assert_eq!(params.error.as_deref(), Some("access_denied"));

    // 5. Matching state missing both `code` and `error` responds 400 Bad Request
    let server_missing = SiwcLoopbackServer::bind()
        .await
        .expect("bind server_missing");
    let missing_port = server_missing.port();
    let wait_missing = tokio::spawn(server_missing.wait_for_callback(
        "s-missing",
        Duration::from_secs(10),
        CancellationToken::new(),
    ));
    let resp_missing = send_raw_http(
        missing_port,
        "GET /auth/callback?state=s-missing HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert!(resp_missing.starts_with("HTTP/1.1 400 Bad Request"));
    assert!(resp_missing.contains("Invalid Sign-in Callback"));
    let _ = wait_missing.await.expect("join missing");

    // 6. Cancellation closes port promptly (also tolerates huge Duration without panic)
    let server2 = SiwcLoopbackServer::bind().await.expect("bind server2");
    let cancel2 = CancellationToken::new();
    let cancel2_clone = cancel2.clone();
    let wait2 = tokio::spawn(server2.wait_for_callback("s2", Duration::MAX, cancel2_clone));
    cancel2.cancel();
    assert!(matches!(
        wait2.await.expect("join cancel"),
        Err(SiwcError::Cancelled)
    ));
}

async fn send_raw_http(port: u16, request: &str) -> String {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect loopback");
    stream.write_all(request.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");
    let mut resp = Vec::new();
    let _ = stream.read_to_end(&mut resp).await;
    String::from_utf8_lossy(&resp).into_owned()
}
