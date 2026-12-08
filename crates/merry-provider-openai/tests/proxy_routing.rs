use merry_core::HttpProxyPolicy;
use merry_llm::{ModelCatalogErrorKind, ModelCatalogProvider};
use merry_provider_openai::{OpenAiProvider, OpenAiProviderConfig};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    process::Command,
};
use tokio_util::sync::CancellationToken;

const ENV_CHILD_MODE: &str = "MERRY_PROXY_TEST_CHILD";
const ENV_UPSTREAM_BASE_URL: &str = "MERRY_PROXY_TEST_UPSTREAM";
const ENV_LIVE_SOCKS_URL: &str = "MERRY_PROXY_TEST_LIVE_SOCKS";

async fn spawn_models_upstream() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("upstream listener");
    let addr = listener.local_addr().expect("upstream addr");
    let handle = tokio::spawn(async move {
        let body = br#"{"object":"list","data":[{"id":"gpt-proxy-test","owned_by":"openai"}]}"#;
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.write_all(body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/v1"), handle)
}

/// Minimal RFC 1928 SOCKS5 TCP relay (no-auth, CONNECT for IPv4 & domain).
async fn spawn_socks5_relay() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("socks5 listener");
    let addr = listener.local_addr().expect("socks5 addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_clone);
            tokio::spawn(async move {
                let mut greeting = [0u8; 2];
                if client.read_exact(&mut greeting).await.is_err() || greeting[0] != 0x05 {
                    return;
                }
                let mut methods = vec![0u8; usize::from(greeting[1])];
                if client.read_exact(&mut methods).await.is_err() {
                    return;
                }
                if client.write_all(&[0x05, 0x00]).await.is_err() {
                    return;
                }

                let mut head = [0u8; 4];
                if client.read_exact(&mut head).await.is_err() || head[0] != 0x05 || head[1] != 0x01
                {
                    return;
                }
                let target = match head[3] {
                    0x01 => {
                        let mut ip = [0u8; 4];
                        let mut port = [0u8; 2];
                        if client.read_exact(&mut ip).await.is_err()
                            || client.read_exact(&mut port).await.is_err()
                        {
                            return;
                        }
                        let addr = SocketAddr::V4(SocketAddrV4::new(
                            Ipv4Addr::from(ip),
                            u16::from_be_bytes(port),
                        ));
                        TcpStream::connect(addr).await
                    }
                    0x03 => {
                        let mut len = [0u8; 1];
                        if client.read_exact(&mut len).await.is_err() {
                            return;
                        }
                        let mut domain = vec![0u8; usize::from(len[0])];
                        let mut port = [0u8; 2];
                        if client.read_exact(&mut domain).await.is_err()
                            || client.read_exact(&mut port).await.is_err()
                        {
                            return;
                        }
                        let Ok(host) = String::from_utf8(domain) else {
                            return;
                        };
                        TcpStream::connect((host.as_str(), u16::from_be_bytes(port))).await
                    }
                    _ => return,
                };
                let Ok(mut upstream) = target else {
                    let _ = client
                        .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return;
                };
                hits.fetch_add(1, Ordering::SeqCst);
                if client
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    (addr, hits, handle)
}

async fn closed_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("ephemeral bind");
    listener.local_addr().expect("ephemeral addr").port()
}

fn build_provider(base_url: &str, policy: HttpProxyPolicy) -> OpenAiProvider {
    let config = OpenAiProviderConfig::new("sk-proxy-test")
        .expect("valid config")
        .with_base_url(base_url)
        .expect("valid base url")
        .with_proxy_policy(policy);
    OpenAiProvider::new(config).expect("valid provider")
}

#[tokio::test]
async fn explicit_socks5_and_socks5h_proxies_route_openai_requests() {
    let (base_url, upstream_handle) = spawn_models_upstream().await;
    let (socks_addr, hits, socks_handle) = spawn_socks5_relay().await;

    for scheme in ["socks5", "socks5h"] {
        let before = hits.load(Ordering::SeqCst);
        let provider = build_provider(
            &base_url,
            HttpProxyPolicy::explicit(format!("{scheme}://{socks_addr}")).expect("valid proxy"),
        );
        let catalog = provider
            .list_models(CancellationToken::new())
            .await
            .expect("request through SOCKS5 proxy should succeed");
        assert_eq!(catalog.models().len(), 1);
        assert_eq!(catalog.models()[0].id().as_str(), "gpt-proxy-test");
        assert!(
            hits.load(Ordering::SeqCst) > before,
            "{scheme} proxy should have handled the connection"
        );
    }

    socks_handle.abort();
    upstream_handle.abort();
}

#[tokio::test]
async fn explicit_proxy_credentials_are_redacted_on_transport_error() {
    let closed_port = closed_loopback_port().await;
    let provider = build_provider(
        "http://127.0.0.1:9/v1",
        HttpProxyPolicy::explicit(format!("socks5h://alice:p)s,s;x'y@127.0.0.1:{closed_port}"))
            .expect("valid proxy"),
    );

    let err = provider
        .list_models(CancellationToken::new())
        .await
        .expect_err("closed proxy port should fail");
    assert_eq!(err.kind(), ModelCatalogErrorKind::Transport);
    assert!(
        !err.diagnostic().contains("alice") && !err.diagnostic().contains("p)s,s;x'y"),
        "proxy credentials must not leak in diagnostics: {}",
        err.diagnostic()
    );
}

#[tokio::test]
async fn env_proxy_policies_bypass_poisoned_socks_env_and_support_live_socks_env() {
    if let Ok(mode) = std::env::var(ENV_CHILD_MODE) {
        let base_url = std::env::var(ENV_UPSTREAM_BASE_URL).expect("upstream URL");
        match mode.as_str() {
            "poisoned_env" => {
                // Default SystemEnv picks up the poisoned ALL_PROXY and fails.
                let sys_err = build_provider(&base_url, HttpProxyPolicy::SystemEnv)
                    .list_models(CancellationToken::new())
                    .await
                    .expect_err("poisoned ALL_PROXY should fail under SystemEnv");
                assert_eq!(sys_err.kind(), ModelCatalogErrorKind::Transport);

                // Disabled ignores ALL_PROXY and connects directly to upstream.
                let direct = build_provider(&base_url, HttpProxyPolicy::Disabled)
                    .list_models(CancellationToken::new())
                    .await
                    .expect("Disabled proxy policy must bypass poisoned ALL_PROXY");
                assert_eq!(direct.models()[0].id().as_str(), "gpt-proxy-test");

                // Explicit ignores poisoned ALL_PROXY and routes through the explicit live SOCKS5 proxy.
                let live_socks = std::env::var(ENV_LIVE_SOCKS_URL).expect("live socks URL");
                let explicit = build_provider(
                    &base_url,
                    HttpProxyPolicy::explicit(&live_socks).expect("valid explicit proxy"),
                )
                .list_models(CancellationToken::new())
                .await
                .expect("Explicit proxy policy must override poisoned ALL_PROXY");
                assert_eq!(explicit.models()[0].id().as_str(), "gpt-proxy-test");
            }
            "live_socks_env" => {
                // SystemEnv natively routes through ALL_PROXY=socks5://...
                let catalog = build_provider(&base_url, HttpProxyPolicy::SystemEnv)
                    .list_models(CancellationToken::new())
                    .await
                    .expect("SystemEnv must work with valid ALL_PROXY=socks5://...");
                assert_eq!(catalog.models()[0].id().as_str(), "gpt-proxy-test");
            }
            other => panic!("unexpected child mode: {other}"),
        }
        return;
    }

    let (base_url, upstream_handle) = spawn_models_upstream().await;
    let (socks_addr, hits, socks_handle) = spawn_socks5_relay().await;
    let closed_port = closed_loopback_port().await;
    let exe = std::env::current_exe().expect("current test binary");

    let run_child = async |mode: &str, all_proxy: String| {
        let mut cmd = Command::new(&exe);
        cmd.arg("--exact")
            .arg("env_proxy_policies_bypass_poisoned_socks_env_and_support_live_socks_env")
            .arg("--nocapture")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env(ENV_CHILD_MODE, mode)
            .env(ENV_UPSTREAM_BASE_URL, &base_url)
            .env(ENV_LIVE_SOCKS_URL, format!("socks5://{socks_addr}"))
            .env("ALL_PROXY", all_proxy);
        let output = cmd.output().await.expect("spawn isolated proxy child test");
        assert!(
            output.status.success(),
            "child test `{mode}` failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };

    run_child("poisoned_env", format!("socks5://127.0.0.1:{closed_port}")).await;
    let hits_after_poisoned = hits.load(Ordering::SeqCst);
    assert!(
        hits_after_poisoned >= 1,
        "Explicit proxy in poisoned_env child must have routed through live SOCKS5 relay"
    );

    run_child("live_socks_env", format!("socks5://{socks_addr}")).await;
    assert!(
        hits.load(Ordering::SeqCst) > hits_after_poisoned,
        "SystemEnv in live_socks_env child must have routed through ALL_PROXY SOCKS5 relay"
    );

    socks_handle.abort();
    upstream_handle.abort();
}
