use super::{
    DEFAULT_RESOURCE, LoopbackCallbackParams, ReauthHint, SiwcClientConfig, SiwcClientMode,
    SiwcError, SiwcLoopbackServer, SiwcOAuthClient, encode_form,
    id_token::{JwkKey, JwksDocument, verify_id_token_at},
    parse_manual_callback_url,
};
use aws_lc_rs::{
    encoding::AsDer,
    rand::SystemRandom,
    rsa::{KeySize, PrivateDecryptingKey},
    signature::{KeyPair, RSA_PKCS1_SHA256, RsaKeyPair},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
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
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

struct TestSigner {
    pair: RsaKeyPair,
    kid: &'static str,
    n_b64: String,
    e_b64: String,
}

impl TestSigner {
    fn new(kid: &'static str) -> Self {
        let priv_key = PrivateDecryptingKey::generate(KeySize::Rsa2048).expect("rsa2048");
        let pkcs8 = priv_key.as_der().expect("pkcs8");
        let pair = RsaKeyPair::from_pkcs8(pkcs8.as_ref()).expect("pair");
        let (n, e) = parse_rsa_pub_der(pair.public_key().as_ref());
        let (n_b64, e_b64) = (URL_SAFE_NO_PAD.encode(n), URL_SAFE_NO_PAD.encode(e));
        Self {
            pair,
            kid,
            n_b64,
            e_b64,
        }
    }

    fn jwks(&self) -> Value {
        json!({ "keys": [{ "kty": "RSA", "kid": self.kid, "use": "sig", "alg": "RS256", "n": self.n_b64, "e": self.e_b64 }] })
    }

    fn sign(&self, header: &Value, payload: &Value) -> String {
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).expect("hdr")),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).expect("pay")),
        );
        let mut sig = vec![0u8; self.pair.public_modulus_len()];
        self.pair
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                input.as_bytes(),
                &mut sig,
            )
            .expect("sign");
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(&sig))
    }
}

fn parse_rsa_pub_der(der: &[u8]) -> (&[u8], &[u8]) {
    fn read_tlv(buf: &[u8], tag: u8) -> (&[u8], &[u8]) {
        assert_eq!(buf[0], tag);
        let (len, off) = if buf[1] & 0x80 == 0 {
            (buf[1] as usize, 2)
        } else {
            let n = (buf[1] & 0x7f) as usize;
            let mut l = 0usize;
            for &b in &buf[2..2 + n] {
                l = (l << 8) | b as usize;
            }
            (l, 2 + n)
        };
        (&buf[off..off + len], &buf[off + len..])
    }
    let (seq, _) = read_tlv(der, 0x30);
    let (n, rest) = read_tlv(seq, 0x02);
    let (e, _) = read_tlv(rest, 0x02);
    (
        n.strip_prefix(&[0]).unwrap_or(n),
        e.strip_prefix(&[0]).unwrap_or(e),
    )
}

struct HttpReq {
    path: String,
    body: String,
    headers: HashMap<String, String>,
}

struct MockServer {
    base_url: String,
    handle: JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockServer {
    async fn start(handler: impl Fn(HttpReq) -> String + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    if let Some(req) = read_http_req(&mut s).await {
                        let resp = h(req);
                        let _ = s.write_all(resp.as_bytes()).await;
                        let _ = s.shutdown().await;
                    }
                });
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            handle,
        }
    }
}

async fn read_http_req(s: &mut TcpStream) -> Option<HttpReq> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let head_end = loop {
        let n = s.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]);
    let mut lines = head.lines();
    let path = lines.next()?.split_whitespace().nth(1)?.to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < content_len {
        let n = s.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    Some(HttpReq {
        path,
        body: String::from_utf8_lossy(&body[..content_len.min(body.len())]).into_owned(),
        headers,
    })
}

fn http_json(status: &str, extra_headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn id_token_rs256_verification_accepts_valid_and_rejects_invalid_cases() {
    let signer = TestSigner::new("k1");
    let jwks: JwksDocument = serde_json::from_value(signer.jwks()).expect("jwks");
    let now = 1_750_000_000u64;
    let hdr = json!({ "alg": "RS256", "kid": "k1" });
    let base = || {
        json!({
            "iss": "https://auth.openai.com", "sub": "user-123", "aud": "oaiapp_1",
            "exp": now + 600, "nbf": now - 10, "nonce": "n-1", "email": "alice@example.com", "name": "Alice"
        })
    };
    let verify = |tok: &str, nonce: Option<&str>| {
        verify_id_token_at(
            tok,
            &jwks,
            "https://auth.openai.com",
            "oaiapp_1",
            nonce,
            now,
        )
    };

    let valid = signer.sign(&hdr, &base());
    let claims = verify(&valid, Some("n-1")).expect("valid");
    assert_eq!(claims.subject, "user-123");
    assert_eq!(claims.email.as_deref(), Some("alice@example.com"));

    // Tampered signature, alg downgrade, malformed JWT.
    let mut tampered = valid.clone();
    tampered.push('A');
    assert!(matches!(
        verify(&tampered, Some("n-1")),
        Err(SiwcError::InvalidIdToken(_))
    ));
    assert!(matches!(
        verify(
            &signer.sign(&json!({"alg": "HS256", "kid": "k1"}), &base()),
            Some("n-1")
        ),
        Err(SiwcError::InvalidIdToken(_))
    ));
    assert!(matches!(
        verify("a.b", Some("n-1")),
        Err(SiwcError::InvalidIdToken(_))
    ));

    // Claim violations: bad iss, aud, nonce, exp, nbf, sub, multi-aud without azp, mismatched azp.
    for mut bad in [
        {
            let mut c = base();
            c["iss"] = json!("https://evil.example");
            c
        },
        {
            let mut c = base();
            c["aud"] = json!("other");
            c
        },
        {
            let mut c = base();
            c["nonce"] = json!("wrong");
            c
        },
        {
            let mut c = base();
            c["exp"] = json!(now - 61);
            c
        },
        {
            let mut c = base();
            c["nbf"] = json!(now + 61);
            c
        },
        {
            let mut c = base();
            c["sub"] = json!(" ");
            c
        },
        {
            let mut c = base();
            c["aud"] = json!(["oaiapp_1", "other"]);
            c
        },
        {
            let mut c = base();
            c["azp"] = json!("wrong");
            c
        },
    ] {
        let tok = signer.sign(&hdr, &bad);
        assert!(
            matches!(verify(&tok, Some("n-1")), Err(SiwcError::InvalidIdToken(_))),
            "should reject {bad}"
        );
        let _ = &mut bad;
    }

    // Multi-aud with matching azp succeeds.
    let mut multi = base();
    multi["aud"] = json!(["oaiapp_1", "other"]);
    multi["azp"] = json!("oaiapp_1");
    assert!(verify(&signer.sign(&hdr, &multi), Some("n-1")).is_ok());

    // Weak exponent e=1 rejected.
    let weak_jwks = JwksDocument {
        keys: vec![JwkKey {
            kty: "RSA".into(),
            kid: Some("k1".into()),
            key_use: Some("sig".into()),
            alg: Some("RS256".into()),
            n: Some(signer.n_b64.clone()),
            e: Some(URL_SAFE_NO_PAD.encode([1u8])),
        }],
    };
    assert!(matches!(
        verify_id_token_at(
            &valid,
            &weak_jwks,
            "https://auth.openai.com",
            "oaiapp_1",
            Some("n-1"),
            now
        ),
        Err(SiwcError::InvalidIdToken(_))
    ));
}

#[test]
fn url_encoding_and_callback_validation_enforce_invariants() {
    assert_eq!(
        encode_form(&[("s", "openid profile+email")]).replace('+', "%20"),
        "s=openid%20profile%2Bemail"
    );
    assert!(
        SiwcClientConfig::new(
            "https://auth.openai.com",
            "http://127.0.0.1:8080/v1",
            SiwcClientMode::Dynamic {
                agent_name_hint: "merry".into()
            }
        )
        .is_err()
    );

    let expected = "http://127.0.0.1:1455/auth/callback";
    let ok = parse_manual_callback_url(
        "http://127.0.0.1:1455/auth/callback?code=a+b&state=s+1&client_id=c+2",
        expected,
    )
    .expect("valid");
    assert_eq!(ok.code.as_deref(), Some("a+b"));
    assert_eq!(ok.state.as_deref(), Some("s+1"));
    assert_eq!(ok.client_id.as_deref(), Some("c+2"));

    for bad in [
        "https://127.0.0.1:1455/auth/callback?code=a&state=s",
        "http://127.0.0.1:1456/auth/callback?code=a&state=s",
        "http://127.0.0.1:1455/other?code=a&state=s",
        "http://127.0.0.1:1455/auth/callback?code=a&state=s#frag",
        "http://127.0.0.1:1455/auth/callback?code=a&code=b&state=s",
    ] {
        assert!(
            parse_manual_callback_url(bad, expected).is_err(),
            "should reject {bad}"
        );
    }
}

#[tokio::test]
async fn oauth_flow_diagnostics_redaction_redirects_and_refresh() {
    let signer = Arc::new(TestSigner::new("k1"));
    let base_holder = Arc::new(std::sync::OnceLock::<String>::new());
    let token_hits = Arc::new(AtomicUsize::new(0));
    let revoke_hits = Arc::new(AtomicUsize::new(0));
    let last_nonce = Arc::new(std::sync::Mutex::new(String::new()));

    let (s2, b2, th, rh, ln) = (
        Arc::clone(&signer),
        Arc::clone(&base_holder),
        Arc::clone(&token_hits),
        Arc::clone(&revoke_hits),
        Arc::clone(&last_nonce),
    );
    let server = MockServer::start(move |req| {
        let base = b2.get().expect("base").clone();
        match req.path.as_str() {
            "/.well-known/openid-configuration" => http_json("200 OK", "", &json!({
                "issuer": base, "authorization_endpoint": format!("{base}/oauth/authorize"),
                "token_endpoint": format!("{base}/oauth/token"), "jwks_uri": format!("{base}/jwks"),
                "revocation_endpoint": format!("{base}/oauth/revoke")
            }).to_string()),
            "/jwks" => http_json("200 OK", "", &s2.jwks().to_string()),
            "/oauth/token" => {
                th.fetch_add(1, Ordering::SeqCst);
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                let nonce = ln.lock().unwrap().clone();
                if req.body.contains("code=ok_code") {
                    assert_eq!(req.headers.get("accept").map(String::as_str), Some("application/json"));
                    let id = s2.sign(&json!({"alg":"RS256","kid":"k1"}), &json!({
                        "iss": base, "sub": "user-1", "aud": "oaiapp_dyn", "exp": now + 3600, "nonce": nonce, "email": "u@example.com"
                    }));
                    http_json("200 OK", "", &json!({
                        "access_token": "at_1", "refresh_token": "rt_1", "id_token": id, "expires_in": 3600,
                        "scope": "openid offline_access chatgpt.tokens.use.direct"
                    }).to_string())
                } else if req.body.contains("code=no_plan_code") {
                    http_json("200 OK", "", &json!({
                        "access_token": "at_free", "refresh_token": "rt_free", "id_token": "unused", "expires_in": 3600, "scope": "openid profile"
                    }).to_string())
                } else if req.body.contains("code=opaque_grant") {
                    http_json("400 Bad Request", "cf-ray: ray-123\r\n", &json!({"error": "invalid_grant"}).to_string())
                } else if req.body.contains("code=explicit_grant") {
                    let verifier = req.body.split('&').find_map(|p| p.strip_prefix("code_verifier=")).unwrap_or("");
                    http_json("400 Bad Request", "", &json!({
                        "error": "invalid_grant",
                        "error_description": format!("PKCE verification failed for {verifier}")
                    }).to_string())
                } else if req.body.contains("code=redirect_code") {
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                } else if req.body.contains("code=huge_err") {
                    let big = format!(r#"{{"error":"invalid_grant","error_description":"{}SECRET_LEAK"}}"#, "x".repeat(9000));
                    http_json("400 Bad Request", "", &big)
                } else if req.body.contains("code=server_500") {
                    http_json("500 Internal Server Error", "", r#"{"message":"boom"}"#)
                } else if req.body.contains("refresh_token=rt_1") {
                    assert!(!req.body.contains("scope="));
                    let id = s2.sign(&json!({"alg":"RS256","kid":"k1"}), &json!({
                        "iss": base, "sub": "user-1", "aud": "oaiapp_dyn", "exp": now + 3600
                    }));
                    http_json("200 OK", "", &json!({
                        "access_token": "at_2", "refresh_token": "rt_2", "id_token": id, "expires_in": 3600
                    }).to_string())
                } else if req.body.contains("refresh_token=rt_reused") {
                    http_json("400 Bad Request", "", r#"{"error":"refresh_token_reused"}"#)
                } else if req.body.contains("refresh_token=rt_wrong_sub") {
                    let id = s2.sign(&json!({"alg":"RS256","kid":"k1"}), &json!({
                        "iss": base, "sub": "user-other", "aud": "oaiapp_dyn", "exp": now + 3600
                    }));
                    http_json("200 OK", "", &json!({"access_token": "at_x", "id_token": id, "expires_in": 3600}).to_string())
                } else {
                    http_json("400 Bad Request", "", r#"{"error":"unknown"}"#)
                }
            }
            "/oauth/revoke" => {
                let n = rh.fetch_add(1, Ordering::SeqCst);
                if n == 0 { http_json("502 Bad Gateway", "", "{}") } else { http_json("200 OK", "", "{}") }
            }
            _ => http_json("404 Not Found", "", "{}"),
        }
    }).await;
    base_holder.set(server.base_url.clone()).unwrap();

    let cfg = SiwcClientConfig::new(
        &server.base_url,
        DEFAULT_RESOURCE,
        SiwcClientMode::Dynamic {
            agent_name_hint: "merry".into(),
        },
    )
    .unwrap();
    let client = SiwcOAuthClient::new(cfg).unwrap();
    let cancel = CancellationToken::new();
    let disc = client.discover(&cancel).await.unwrap();
    let pending = client
        .begin_authorization(&disc, "http://127.0.0.1:1455/auth/callback", "host-1", None)
        .unwrap();
    let nonce = pending
        .authorize_url
        .split('&')
        .find_map(|p| p.strip_prefix("nonce="))
        .unwrap()
        .to_owned();
    *last_nonce.lock().unwrap() = nonce;

    let cb = |code: &str| LoopbackCallbackParams {
        code: Some(code.into()),
        state: Some(pending.state.clone()),
        client_id: Some("oaiapp_dyn".into()),
        ..Default::default()
    };

    // State checked before error.
    let bad_state = LoopbackCallbackParams {
        state: Some("wrong".into()),
        error: Some("access_denied".into()),
        ..Default::default()
    };
    assert!(matches!(
        client
            .exchange_code(&disc, &pending, &bad_state, &cancel)
            .await,
        Err(SiwcError::StateMismatch)
    ));

    // Happy path.
    let out = client
        .exchange_code(&disc, &pending, &cb("ok_code"), &cancel)
        .await
        .unwrap();
    assert_eq!(out.client_id, "oaiapp_dyn");
    assert_eq!(out.claims.subject, "user-1");

    // Missing plan usage scope rejected.
    assert!(matches!(
        client
            .exchange_code(&disc, &pending, &cb("no_plan_code"), &cancel)
            .await,
        Err(SiwcError::MissingPlanUsageScope)
    ));

    // Opaque invalid_grant appends eligibility hint + cf-ray.
    let opaque_err = client
        .exchange_code(&disc, &pending, &cb("opaque_grant"), &cancel)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        opaque_err.contains("request_id ray-123") && opaque_err.contains("Plus/Pro/Team"),
        "{opaque_err}"
    );

    // Explicit error_description is preserved (with secret redacted in place) and does NOT append Plus/Pro/Team guesswork.
    let explicit_err = client
        .exchange_code(&disc, &pending, &cb("explicit_grant"), &cancel)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        explicit_err.contains("PKCE verification failed for [REDACTED]"),
        "{explicit_err}"
    );
    assert!(!explicit_err.contains("Plus/Pro/Team"), "{explicit_err}");

    // Redirect rejected; >8 KiB error body dropped; 500 not retried.
    assert!(
        client
            .exchange_code(&disc, &pending, &cb("redirect_code"), &cancel)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("302")
    );
    assert!(
        !client
            .exchange_code(&disc, &pending, &cb("huge_err"), &cancel)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("SECRET_LEAK")
    );
    let hits_before = token_hits.load(Ordering::SeqCst);
    assert!(matches!(
        client
            .exchange_code(&disc, &pending, &cb("server_500"), &cancel)
            .await,
        Err(SiwcError::Transient(_))
    ));
    assert_eq!(token_hits.load(Ordering::SeqCst), hits_before + 1);

    // Invalid reauth client_id rejected.
    assert!(
        client
            .begin_authorization(
                &disc,
                "http://127.0.0.1:1455/auth/callback",
                "host-1",
                Some(ReauthHint {
                    client_id: Some("dynamic_agent_client".into()),
                    ..Default::default()
                })
            )
            .is_err()
    );

    // Refresh rotation, terminal reused error, sub invariance, and revoke retry.
    let refreshed = client
        .refresh_tokens(&disc, "oaiapp_dyn", "rt_1", "user-1", &cancel)
        .await
        .unwrap();
    assert_eq!(refreshed.access_token, "at_2");
    assert!(matches!(
        client
            .refresh_tokens(&disc, "oaiapp_dyn", "rt_reused", "user-1", &cancel)
            .await,
        Err(SiwcError::InvalidGrant(_))
    ));
    assert!(matches!(
        client
            .refresh_tokens(&disc, "oaiapp_dyn", "rt_wrong_sub", "user-1", &cancel)
            .await,
        Err(SiwcError::InvalidIdToken(_))
    ));

    client
        .revoke_refresh_token(&disc, "oaiapp_dyn", "rt_2", &cancel)
        .await
        .unwrap();
    assert_eq!(revoke_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn loopback_server_handles_preconnect_state_xss_and_cancel() {
    let blocker = TcpListener::bind((Ipv4Addr::LOCALHOST, 1455)).await.ok();
    let server = SiwcLoopbackServer::bind().await.expect("bind");
    let port = server.port();
    if blocker.is_some() {
        assert_ne!(port, 1455);
    }

    let cancel = CancellationToken::new();
    let wait =
        tokio::spawn(server.wait_for_callback("st-1", Duration::from_secs(5), cancel.clone()));

    // Idle speculative preconnect must not stall subsequent requests.
    let _idle = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();

    // 404 and state mismatch do not terminate the server.
    for req in [
        "GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        "GET /auth/callback?state=wrong&code=abc HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    ] {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 404") || resp.starts_with("HTTP/1.1 400"),
            "{resp}"
        );
    }

    // Matching state with XSS payload is escaped and sets security headers.
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    s.write_all(b"GET /auth/callback?state=st-1&error=access_denied&error_description=%3Cscript%3Ealert(1)%3C/script%3E HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).await.unwrap();
    assert!(resp.contains("Cache-Control: no-store") && resp.contains("history.replaceState"));
    assert!(resp.contains("&lt;script&gt;") && !resp.contains("<script>alert(1)"));

    let cb = wait.await.unwrap().unwrap();
    assert_eq!(cb.error.as_deref(), Some("access_denied"));

    // Cancellation stops server cleanly.
    let server2 = SiwcLoopbackServer::bind().await.expect("bind2");
    let c2 = CancellationToken::new();
    c2.cancel();
    assert!(matches!(
        server2
            .wait_for_callback("st-2", Duration::from_secs(5), c2)
            .await,
        Err(SiwcError::Cancelled)
    ));
}
