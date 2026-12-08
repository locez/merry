//! Reusable local mock OIDC + `/v1/models` server for `merry-app` and `merry-cli` SIWC tests.

use aws_lc_rs::{
    encoding::AsDer,
    rand::SystemRandom,
    rsa::{KeySize, PrivateDecryptingKey},
    signature::{KeyPair, RSA_PKCS1_SHA256, RsaKeyPair},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
    net::Ipv4Addr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
};

pub type RefreshGate = Arc<Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>;

pub struct MockSiwcIdp {
    pub issuer: String,
    pub refresh_hits: Arc<AtomicUsize>,
    pub revoke_hits: Arc<AtomicUsize>,
    pub fail_refresh_invalid_grant: Arc<AtomicBool>,
    pub fail_revoke: Arc<AtomicBool>,
    pub next_nonce: Arc<Mutex<Option<String>>>,
    pub refresh_gate: RefreshGate,
    handle: JoinHandle<()>,
}

impl Drop for MockSiwcIdp {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockSiwcIdp {
    pub async fn start() -> Self {
        let priv_key = PrivateDecryptingKey::generate(KeySize::Rsa2048).expect("rsa2048");
        let pkcs8 = priv_key.as_der().expect("pkcs8");
        let pair = Arc::new(RsaKeyPair::from_pkcs8(pkcs8.as_ref()).expect("pair"));
        let (n, e) = parse_rsa_pub_der(pair.public_key().as_ref());
        let jwks = json!({
            "keys": [{
                "kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
                "n": URL_SAFE_NO_PAD.encode(n), "e": URL_SAFE_NO_PAD.encode(e)
            }]
        })
        .to_string();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let issuer = format!("http://127.0.0.1:{port}");
        let refresh_hits = Arc::new(AtomicUsize::new(0));
        let revoke_hits = Arc::new(AtomicUsize::new(0));
        let fail_refresh_invalid_grant = Arc::new(AtomicBool::new(false));
        let fail_revoke = Arc::new(AtomicBool::new(false));
        let next_nonce: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let refresh_gate: RefreshGate = Arc::new(Mutex::new(None));
        let base_lock = Arc::new(OnceLock::new());
        let _ = base_lock.set(issuer.clone());

        let (rh, rvh, fr, frv, nn, rg) = (
            Arc::clone(&refresh_hits),
            Arc::clone(&revoke_hits),
            Arc::clone(&fail_refresh_invalid_grant),
            Arc::clone(&fail_revoke),
            Arc::clone(&next_nonce),
            Arc::clone(&refresh_gate),
        );
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let (base, pair, jwks, rh, rvh, fr, frv, nn, rg) = (
                    base_lock.get().expect("base").clone(),
                    Arc::clone(&pair),
                    jwks.clone(),
                    Arc::clone(&rh),
                    Arc::clone(&rvh),
                    Arc::clone(&fr),
                    Arc::clone(&frv),
                    Arc::clone(&nn),
                    Arc::clone(&rg),
                );
                tokio::spawn(async move {
                    let Some((path, body)) = read_http(&mut s).await else {
                        return;
                    };
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs();
                    let resp = match path.as_str() {
                        "/.well-known/openid-configuration" => http_json(
                            "200 OK",
                            &json!({
                                "issuer": base,
                                "authorization_endpoint": format!("{base}/oauth/authorize"),
                                "token_endpoint": format!("{base}/oauth/token"),
                                "jwks_uri": format!("{base}/jwks"),
                                "revocation_endpoint": format!("{base}/oauth/revoke")
                            })
                            .to_string(),
                        ),
                        "/jwks" => http_json("200 OK", &jwks),
                        "/v1/models" | "/models" => http_json(
                            "200 OK",
                            &json!({ "models": [
                                { "slug": "gpt-5.4", "visibility": "list" },
                                { "slug": "gpt-5.4-mini", "visibility": "list" }
                            ] })
                            .to_string(),
                        ),
                        "/oauth/token" if body.contains("grant_type=authorization_code") => {
                            let nonce = nn.lock().unwrap().clone();
                            let mut claims = json!({
                                "iss": base, "sub": "user_abc123", "aud": "oaiapp_test123",
                                "exp": now + 3600, "email": "alice@example.com", "name": "Alice"
                            });
                            if let Some(n) = nonce {
                                claims["nonce"] = Value::String(n);
                            }
                            let id_token = sign_jwt(&pair, &claims);
                            http_json(
                                "200 OK",
                                &json!({
                                    "access_token": "at_secret_initial_token",
                                    "refresh_token": "rt_secret_initial_token",
                                    "id_token": id_token,
                                    "expires_in": 3600,
                                    "scope": "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
                                })
                                .to_string(),
                            )
                        }
                        "/oauth/token" if body.contains("grant_type=refresh_token") => {
                            let n = rh.fetch_add(1, Ordering::SeqCst) + 1;
                            let gate = rg.lock().unwrap().take();
                            if let Some((entered_tx, release_rx)) = gate {
                                let _ = entered_tx.send(());
                                let _ = release_rx.await;
                            }
                            if fr.load(Ordering::SeqCst) {
                                http_json(
                                    "400 Bad Request",
                                    r#"{"error":"invalid_grant","error_description":"refresh token revoked"}"#,
                                )
                            } else {
                                let id_token = sign_jwt(
                                    &pair,
                                    &json!({
                                        "iss": base, "sub": "user_abc123", "aud": "oaiapp_test123",
                                        "exp": now + 3600, "email": "alice@example.com"
                                    }),
                                );
                                http_json(
                                    "200 OK",
                                    &json!({
                                        "access_token": format!("at_rotated_{n}"),
                                        "refresh_token": format!("rt_rotated_{n}"),
                                        "id_token": id_token,
                                        "expires_in": 3600,
                                        "scope": "openid offline_access chatgpt.tokens.use.direct"
                                    })
                                    .to_string(),
                                )
                            }
                        }
                        "/oauth/revoke" => {
                            rvh.fetch_add(1, Ordering::SeqCst);
                            if frv.load(Ordering::SeqCst) {
                                http_json("500 Internal Server Error", "{}")
                            } else {
                                http_json("200 OK", "{}")
                            }
                        }
                        _ => http_json("404 Not Found", "{}"),
                    };
                    let _ = s.write_all(resp.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });

        Self {
            issuer,
            refresh_hits,
            revoke_hits,
            fail_refresh_invalid_grant,
            fail_revoke,
            next_nonce,
            refresh_gate,
            handle,
        }
    }

    pub fn set_nonce_from_authorize_url(&self, authorize_url: &str) {
        if let Some(nonce) = authorize_url
            .split(['?', '&'])
            .find_map(|part| part.strip_prefix("nonce="))
        {
            *self.next_nonce.lock().unwrap() = Some(nonce.to_owned());
        }
    }

    pub fn state_from_authorize_url(authorize_url: &str) -> String {
        authorize_url
            .split(['?', '&'])
            .find_map(|part| part.strip_prefix("state="))
            .expect("state param")
            .to_owned()
    }
}

fn sign_jwt(pair: &RsaKeyPair, payload: &Value) -> String {
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"alg": "RS256", "kid": "k1"})).unwrap()),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap()),
    );
    let mut sig = vec![0u8; pair.public_modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        input.as_bytes(),
        &mut sig,
    )
    .expect("sign");
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(&sig))
}

fn parse_rsa_pub_der(der: &[u8]) -> (&[u8], &[u8]) {
    fn tlv(buf: &[u8], tag: u8) -> (&[u8], &[u8]) {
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
    let (seq, _) = tlv(der, 0x30);
    let (n, rest) = tlv(seq, 0x02);
    let (e, _) = tlv(rest, 0x02);
    (
        n.strip_prefix(&[0]).unwrap_or(n),
        e.strip_prefix(&[0]).unwrap_or(e),
    )
}

async fn read_http(s: &mut TcpStream) -> Option<(String, String)> {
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
    let content_len = lines
        .find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < content_len {
        let n = s.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    Some((
        path,
        String::from_utf8_lossy(&body[..content_len.min(body.len())]).into_owned(),
    ))
}

fn http_json(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
