use super::{
    Args, AuthCommand, AuthProvider, LoginArgs, LogoutArgs, StatusArgs,
    enabled::{AuthCommandContext, execute_auth_command},
};
use aws_lc_rs::{
    rand::SystemRandom,
    rsa::{KeyPair, KeySize},
    signature::{KeyPair as _, RSA_PKCS1_SHA256},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use merry_app::{
    chatgpt_siwc_store::{
        ChatGptSiwcStore, DEFAULT_RESOURCE, SiwcClientConfig, SiwcClientMode, SiwcStorePaths,
    },
    config::{MerryConfig, XdgPaths},
    preferences::TuiPreferencesStore,
};
use serde_json::json;
use std::{
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

struct MockAuthServer {
    base_url: String,
    nonce: Arc<Mutex<String>>,
    fail_revocation: Arc<AtomicBool>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl MockAuthServer {
    async fn start() -> Self {
        let keypair = Arc::new(KeyPair::generate(KeySize::Rsa2048).expect("rsa key"));
        let (n_b64, e_b64) = extract_rsa_jwk_parts(keypair.public_key().as_ref());
        let jwks = json!({
            "keys": [{
                "kty": "RSA",
                "kid": "cli-test-k1",
                "use": "sig",
                "alg": "RS256",
                "n": n_b64,
                "e": e_b64
            }]
        });

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind mock auth server");
        let port = listener.local_addr().expect("addr").port();
        let base_url = format!("http://127.0.0.1:{port}");
        let base_for_srv = base_url.clone();
        let nonce = Arc::new(Mutex::new(String::new()));
        let nonce_for_srv = Arc::clone(&nonce);
        let fail_revocation = Arc::new(AtomicBool::new(false));
        let fail_rev_srv = Arc::clone(&fail_revocation);
        let shutdown = CancellationToken::new();
        let shutdown_srv = shutdown.clone();

        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = shutdown_srv.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let issuer = base_for_srv.clone();
                let nonce = Arc::clone(&nonce_for_srv);
                let keypair = Arc::clone(&keypair);
                let jwks = jwks.clone();
                let fail_rev = Arc::clone(&fail_rev_srv);
                tokio::spawn(async move {
                    if let Some((method, target)) = read_req_line(&mut stream).await {
                        let (status, body) = match (method.as_str(), target.as_str()) {
                            ("GET", "/.well-known/openid-configuration") => (
                                "200 OK",
                                serde_json::to_string(&json!({
                                    "issuer": issuer,
                                    "authorization_endpoint": format!("{issuer}/authorize"),
                                    "token_endpoint": format!("{issuer}/oauth/token"),
                                    "jwks_uri": format!("{issuer}/jwks.json"),
                                    "revocation_endpoint": format!("{issuer}/oauth/revoke")
                                }))
                                .unwrap(),
                            ),
                            ("GET", "/jwks.json") => {
                                ("200 OK", serde_json::to_string(&jwks).unwrap())
                            }
                            ("POST", "/oauth/token") => {
                                let now = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap()
                                    .as_secs();
                                let nonce_val = nonce.lock().unwrap().clone();
                                let header_b64 = URL_SAFE_NO_PAD.encode(
                                    serde_json::to_vec(
                                        &json!({ "alg": "RS256", "kid": "cli-test-k1" }),
                                    )
                                    .unwrap(),
                                );
                                let payload_b64 = URL_SAFE_NO_PAD.encode(
                                    serde_json::to_vec(&json!({
                                        "iss": issuer,
                                        "sub": "user_cli_test_999999",
                                        "aud": "oaiapp_cli_test_12345",
                                        "exp": now + 3600,
                                        "nonce": nonce_val,
                                        "email": "cli-user@example.com"
                                    }))
                                    .unwrap(),
                                );
                                let signing_input = format!("{header_b64}.{payload_b64}");
                                let mut sig = vec![0u8; keypair.public_modulus_len()];
                                keypair
                                    .sign(
                                        &RSA_PKCS1_SHA256,
                                        &SystemRandom::new(),
                                        signing_input.as_bytes(),
                                        &mut sig,
                                    )
                                    .unwrap();
                                let id_token =
                                    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig));
                                (
                                    "200 OK",
                                    serde_json::to_string(&json!({
                                        "access_token": "SECRET_ACCESS_TOKEN_VALUE",
                                        "refresh_token": "SECRET_REFRESH_TOKEN_VALUE",
                                        "id_token": id_token,
                                        "expires_in": 3600
                                    }))
                                    .unwrap(),
                                )
                            }
                            ("GET", "/v1/models") => (
                                "200 OK",
                                serde_json::to_string(&json!({
                                    "models": [
                                        { "slug": "gpt-5.4", "visibility": "list" },
                                        { "slug": "gpt-5.4-mini", "visibility": "list" }
                                    ]
                                }))
                                .unwrap(),
                            ),
                            ("POST", "/oauth/revoke") => {
                                if fail_rev.load(Ordering::SeqCst) {
                                    ("500 Internal Server Error", "{}".to_owned())
                                } else {
                                    ("200 OK", String::new())
                                }
                            }
                            _ => ("404 Not Found", "{}".to_owned()),
                        };
                        let raw = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(raw.as_bytes()).await;
                        let _ = stream.flush().await;
                    }
                });
            }
        });

        Self {
            base_url,
            nonce,
            fail_revocation,
            shutdown,
            task,
        }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

fn extract_rsa_jwk_parts(der: &[u8]) -> (String, String) {
    fn read_tlv(input: &[u8], tag: u8) -> (&[u8], &[u8]) {
        assert_eq!(input[0], tag);
        let (len, hdr) = if input[1] & 0x80 == 0 {
            (input[1] as usize, 2)
        } else {
            let count = (input[1] & 0x7f) as usize;
            let mut l = 0usize;
            for &b in &input[2..2 + count] {
                l = (l << 8) | b as usize;
            }
            (l, 2 + count)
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
}

async fn read_req_line(stream: &mut TcpStream) -> Option<(String, String)> {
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
    let text = String::from_utf8_lossy(&buf[..header_end]);
    let mut parts = text.lines().next()?.split_whitespace();
    Some((parts.next()?.to_owned(), parts.next()?.to_owned()))
}

fn parse_auth_url_from_stderr(stderr_text: &str) -> (String, String, String) {
    let url = stderr_text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("http://127.0.0.1:"))
        .expect("authorize URL printed to stderr");
    let query = url.split_once('?').expect("query").1;
    let mut state = String::new();
    let mut nonce = String::new();
    let mut redirect_uri = String::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "state" => state = v.to_owned(),
                "nonce" => nonce = v.to_owned(),
                "redirect_uri" => {
                    redirect_uri = v.replace("%3A", ":").replace("%2F", "/");
                }
                _ => {}
            }
        }
    }
    (redirect_uri, state, nonce)
}

struct AuthTestEnv {
    server: MockAuthServer,
    _temp: tempfile::TempDir,
    paths: XdgPaths,
    store: Arc<ChatGptSiwcStore>,
}

impl AuthTestEnv {
    async fn start() -> Self {
        let server = MockAuthServer::start().await;
        let temp = tempfile::tempdir().expect("temp dir");
        let paths = XdgPaths::from_parts(
            temp.path().join("home"),
            Some(temp.path().join("config")),
            Some(temp.path().join("state")),
        )
        .with_data_home(temp.path().join("data"));
        let cfg = SiwcClientConfig::new(
            server.base_url.clone(),
            DEFAULT_RESOURCE,
            SiwcClientMode::Dynamic {
                agent_name_hint: "merry".to_owned(),
            },
        )
        .expect("siwc config");
        let store = Arc::new(
            ChatGptSiwcStore::with_client_config(SiwcStorePaths::from_xdg_paths(&paths), None, cfg)
                .expect("store"),
        );
        Self {
            server,
            _temp: temp,
            paths,
            store,
        }
    }

    async fn stop(self) {
        self.store.shutdown().await;
        self.server.stop().await;
    }
}

async fn read_stderr_until(reader: &mut tokio::io::DuplexStream, buf: &mut String, needle: &str) {
    let mut tmp = [0u8; 2048];
    while !buf.contains(needle) {
        let n = reader.read(&mut tmp).await.expect("read stderr");
        assert!(n > 0, "stderr closed before seeing {needle:?}; got: {buf}");
        buf.push_str(&String::from_utf8_lossy(&tmp[..n]));
    }
}

#[tokio::test]
async fn auth_login_status_and_logout_full_flow_with_eof_stdin_and_redaction() {
    let env = AuthTestEnv::start().await;
    let AuthTestEnv {
        server,
        _temp,
        paths,
        store,
    } = env;

    // 1. Login with `--no-browser` and immediate stdin EOF -> loopback still succeeds!
    let (stderr_writer, mut stderr_reader) = tokio::io::duplex(8192);
    let mut stderr_writer = stderr_writer;
    let mut stdout_buf = Vec::new();
    let server_nonce = Arc::clone(&server.nonce);
    let login_store = Arc::clone(&store);
    let login_paths = paths.clone();
    let api_base = format!("{}/v1", server.base_url);
    let login_task = tokio::spawn(async move {
        execute_auth_command(
            &Args {
                command: AuthCommand::Login(LoginArgs {
                    provider: AuthProvider::Chatgpt,
                    reauth: false,
                    no_browser: true,
                }),
            },
            AuthCommandContext {
                paths: login_paths,
                store: login_store,
                stdin: BufReader::new(tokio::io::empty()), // Immediate EOF!
                headless_env: true,
                api_base_url: Some(api_base),
                login_timeout: Duration::from_secs(10),
                cancel: CancellationToken::new(),
            },
            &mut stdout_buf,
            &mut stderr_writer,
        )
        .await
        .map(|()| stdout_buf)
    });

    // Read stderr until authorize URL + SSH instructions appear
    let mut stderr_captured = String::new();
    read_stderr_until(&mut stderr_reader, &mut stderr_captured, "ssh -L ").await;
    let (redirect_uri, state, nonce) = parse_auth_url_from_stderr(&stderr_captured);
    *server_nonce.lock().unwrap() = nonce;

    // Hit the loopback callback server directly (proving stdin EOF did NOT abort loopback!)
    let port: u16 = redirect_uri
        .strip_prefix("http://127.0.0.1:")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let mut cb_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect loopback");
    let cb_req = format!(
        "GET /auth/callback?code=cb-code-1&state={state}&client_id=oaiapp_cli_test_12345 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
    );
    cb_stream.write_all(cb_req.as_bytes()).await.unwrap();
    cb_stream.flush().await.unwrap();

    let stdout_bytes = login_task.await.expect("join").expect("login succeeded");
    let stdout_text = String::from_utf8(stdout_bytes).expect("utf8");
    assert!(
        stdout_text.contains("cli-user@example.com"),
        "{stdout_text}"
    );
    assert!(stdout_text.contains("gpt-5.4"), "{stdout_text}");
    assert!(stdout_text.contains("run `merry`"), "{stdout_text}");
    assert!(!stdout_text.contains("SECRET_ACCESS_TOKEN_VALUE"));
    assert!(!stdout_text.contains("SECRET_REFRESH_TOKEN_VALUE"));

    // Verify `[providers.chatgpt]` was upserted and `tui-preferences.toml` activated `chatgpt`
    let loaded_cfg = MerryConfig::load_optional(&paths)
        .expect("config loads")
        .expect("config exists");
    assert!(loaded_cfg.provider_profile("chatgpt").is_ok());
    let prefs = TuiPreferencesStore::new(paths.tui_preferences_file())
        .load_with_default_provider(None)
        .await
        .expect("prefs load");
    assert_eq!(prefs.provider.as_deref(), Some("chatgpt"));

    // 2. Status prints redacted info without leaking secrets
    let mut status_out = Vec::new();
    let mut status_err = Vec::new();
    execute_auth_command(
        &Args {
            command: AuthCommand::Status(StatusArgs { provider: None }),
        },
        AuthCommandContext {
            paths: paths.clone(),
            store: Arc::clone(&store),
            stdin: BufReader::new(tokio::io::empty()),
            headless_env: true,
            api_base_url: None,
            login_timeout: Duration::from_secs(5),
            cancel: CancellationToken::new(),
        },
        &mut status_out,
        &mut status_err,
    )
    .await
    .expect("status ok");
    let status_text = String::from_utf8(status_out).unwrap();
    assert!(status_text.contains("Signed in"), "{status_text}");
    assert!(
        status_text.contains("cli-user@example.com"),
        "{status_text}"
    );
    assert!(
        status_text.contains("chatgpt.tokens.use.direct"),
        "{status_text}"
    );
    assert!(!status_text.contains("SECRET_ACCESS_TOKEN_VALUE"));
    assert!(!status_text.contains("SECRET_REFRESH_TOKEN_VALUE"));

    // 3. Logout with failing remote revocation warns on stderr but still clears local session
    server.fail_revocation.store(true, Ordering::SeqCst);
    let mut logout_out = Vec::new();
    let mut logout_err = Vec::new();
    execute_auth_command(
        &Args {
            command: AuthCommand::Logout(LogoutArgs {
                provider: AuthProvider::Chatgpt,
                forget: false,
            }),
        },
        AuthCommandContext {
            paths: paths.clone(),
            store: Arc::clone(&store),
            stdin: BufReader::new(tokio::io::empty()),
            headless_env: true,
            api_base_url: None,
            login_timeout: Duration::from_secs(5),
            cancel: CancellationToken::new(),
        },
        &mut logout_out,
        &mut logout_err,
    )
    .await
    .expect("logout ok despite revocation failure");
    let logout_err_text = String::from_utf8(logout_err).unwrap();
    assert!(logout_err_text.contains("warning:"), "{logout_err_text}");
    let after = store.status().await.expect("status after logout");
    assert_eq!(
        after.state,
        merry_app::chatgpt_siwc_store::SiwcAuthState::ReauthRequired
    );

    store.shutdown().await;
    server.stop().await;
}

#[tokio::test]
async fn manual_paste_routes_invalid_url_warning_to_injected_stderr_and_completes() {
    let env = AuthTestEnv::start().await;
    let (mut stdin_writer, stdin_reader) = tokio::io::duplex(4096);
    let (mut stderr_writer, mut stderr_reader) = tokio::io::duplex(8192);
    let mut stdout_buf = Vec::new();
    let login_store = Arc::clone(&env.store);
    let login_paths = env.paths.clone();
    let api_base = format!("{}/v1", env.server.base_url);
    let login_task = tokio::spawn(async move {
        execute_auth_command(
            &Args {
                command: AuthCommand::Login(LoginArgs {
                    provider: AuthProvider::Chatgpt,
                    reauth: false,
                    no_browser: true,
                }),
            },
            AuthCommandContext {
                paths: login_paths,
                store: login_store,
                stdin: BufReader::new(stdin_reader),
                headless_env: true,
                api_base_url: Some(api_base),
                login_timeout: Duration::from_secs(10),
                cancel: CancellationToken::new(),
            },
            &mut stdout_buf,
            &mut stderr_writer,
        )
        .await
        .map(|()| stdout_buf)
    });

    let mut stderr_captured = String::new();
    read_stderr_until(&mut stderr_reader, &mut stderr_captured, "ssh -L ").await;
    let (redirect_uri, state, nonce) = parse_auth_url_from_stderr(&stderr_captured);
    *env.server.nonce.lock().unwrap() = nonce;

    // Paste an invalid URL first: warning must go to the injected stderr stream.
    stdin_writer
        .write_all(b"https://not-loopback.example/callback?code=bad\n")
        .await
        .unwrap();
    stdin_writer.flush().await.unwrap();
    read_stderr_until(
        &mut stderr_reader,
        &mut stderr_captured,
        "Invalid callback URL",
    )
    .await;

    // Now paste the valid callback URL while keeping stdin open (no EOF).
    let valid_cb =
        format!("{redirect_uri}?code=cb-manual-1&state={state}&client_id=oaiapp_cli_test_12345\n");
    stdin_writer.write_all(valid_cb.as_bytes()).await.unwrap();
    stdin_writer.flush().await.unwrap();

    let stdout_bytes = login_task
        .await
        .expect("join")
        .expect("manual login succeeded");
    let stdout_text = String::from_utf8(stdout_bytes).expect("utf8");
    assert!(
        stdout_text.contains("Signed in to ChatGPT"),
        "{stdout_text}"
    );
    drop(stdin_writer);
    env.stop().await;
}

#[tokio::test]
async fn manual_mode_cancellation_with_open_stdin_exits_promptly() {
    let env = AuthTestEnv::start().await;
    let (_stdin_writer, stdin_reader) = tokio::io::duplex(4096);
    let (mut stderr_writer, mut stderr_reader) = tokio::io::duplex(8192);
    let mut stdout_buf = Vec::new();
    let cancel = CancellationToken::new();
    let cancel_for_cmd = cancel.clone();
    let login_store = Arc::clone(&env.store);
    let login_paths = env.paths.clone();
    let api_base = format!("{}/v1", env.server.base_url);
    let login_task = tokio::spawn(async move {
        execute_auth_command(
            &Args {
                command: AuthCommand::Login(LoginArgs {
                    provider: AuthProvider::Chatgpt,
                    reauth: false,
                    no_browser: true,
                }),
            },
            AuthCommandContext {
                paths: login_paths,
                store: login_store,
                stdin: BufReader::new(stdin_reader),
                headless_env: true,
                api_base_url: Some(api_base),
                login_timeout: Duration::from_secs(30),
                cancel: cancel_for_cmd,
            },
            &mut stdout_buf,
            &mut stderr_writer,
        )
        .await
    });

    let mut stderr_captured = String::new();
    read_stderr_until(&mut stderr_reader, &mut stderr_captured, "ssh -L ").await;

    // Simulate Ctrl+C while `_stdin_writer` stays open without EOF.
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), login_task)
        .await
        .expect("login task should exit promptly after cancel")
        .expect("join");
    let err = result.expect_err("cancelled login returns error");
    assert!(err.to_lowercase().contains("cancel"), "{err}");
    env.stop().await;
}
