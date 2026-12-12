use super::*;
use crate::config::ConfiguredProviderKind;
use flate2::{Compression, write::GzEncoder};
use merry::coding::CatalogContextWindowHint;
use merry::providers::{ModelCard, ModelStatus, ReasoningCapability, ReasoningEffort};
use std::{io::Write, num::NonZeroU64, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
};
use tokio_util::sync::CancellationToken;

struct FixtureResponse {
    status: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

async fn serve_sequence(
    responses: Vec<FixtureResponse>,
) -> (String, oneshot::Receiver<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fixture listener");
    let addr = listener.local_addr().expect("fixture addr");
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let mut captured = Vec::with_capacity(responses.len());
        for resp in responses {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req = Vec::new();
            let mut buf = [0_u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.expect("read");
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
            }
            captured.push(String::from_utf8_lossy(&req).into_owned());
            let mut head = format!("HTTP/1.1 {}\r\n", resp.status);
            for (k, v) in resp.headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                resp.body.len()
            ));
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&resp.body).await;
        }
        let _ = tx.send(captured);
    });
    (format!("http://{addr}/api.json"), rx)
}

fn gzip_bytes(input: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(input).expect("gzip write");
    enc.finish().expect("gzip finish")
}

fn sample_models_dev_json() -> &'static [u8] {
    br#"{
        "openai": {
            "models": {
                "gpt-5.4": {
                    "name": "GPT-5.4",
                    "status": "active",
                    "limit": {"context": 400000, "input": 272000, "output": 128000},
                    "capabilities": {"reasoning": {"supported": true, "effort": ["low", "medium", "high"], "default": "medium"}},
                    "modalities": {"input": ["text", "image"], "output": ["text"]},
                    "tool_call": true,
                    "structured_output": true,
                    "cost": {"input": 2.5, "output": 10.0}
                },
                "gpt-4o-mini": {
                    "name": "GPT-4o Mini",
                    "limit": {"context": 128000, "output": 16384},
                    "reasoning": false,
                    "tool_call": true
                }
            }
        },
        "anthropic": {
            "models": {
                "claude-opus-4-6": {
                    "name": "Claude Opus 4.6",
                    "limit": {"context": 1000000, "output": 128000},
                    "options": {"reasoning": true, "tool_call": true, "attachment": true},
                    "modalities": {"input": ["text", "image", "pdf"]},
                    "cost": {"input": 5.0, "output": 25.0}
                }
            }
        },
        "vendor-a": {
            "models": {
                "shared-ambiguous": {"limit": {"context": 32000}},
                "only-in-vendor-a": {"limit": {"context": 96000}}
            }
        },
        "vendor-b": {
            "models": {
                "shared-ambiguous": {"limit": {"context": 64000}}
            }
        }
    }"#
}

#[test]
fn parses_models_dev_and_resolves_with_precedence_and_loopback_isolation() {
    let providers = models_dev::parse_models_dev_api_json(sample_models_dev_json()).expect("parse");
    let registry = ModelCardRegistry::empty();
    registry.replace_index(ModelCardsIndex { providers });

    // GPT-5.4 prefers limit.input (272_000) over limit.context (400_000).
    let gpt = registry
        .resolve(
            "openai/gpt-5.4-20260301",
            ModelCardLookupContext {
                provider_kind: Some(ConfiguredProviderKind::OpenAiCompatible),
                base_url: Some("https://proxy.example.test/v1"),
                provider_card: None,
            },
        )
        .expect("gpt card");
    assert_eq!(
        gpt.catalog_window_hint(),
        Some(CatalogContextWindowHint::ModelRegistry(
            NonZeroU64::new(272_000).unwrap()
        ))
    );
    assert_eq!(gpt.card.status, Some(ModelStatus::Active));
    assert_eq!(
        gpt.card
            .reasoning
            .as_ref()
            .and_then(|r| r.default_effort.as_ref())
            .map(ReasoningEffort::as_str),
        Some("medium")
    );

    // Anthropic provider card with only display_name keeps window_source = Registry.
    let provider_only_name = ModelCard {
        display_name: Some("Provider Name".to_owned()),
        ..ModelCard::default()
    };
    let opus = registry
        .resolve(
            "claude-opus-4-6",
            ModelCardLookupContext {
                provider_kind: Some(ConfiguredProviderKind::Anthropic),
                base_url: Some("https://api.anthropic.com"),
                provider_card: Some(&provider_only_name),
            },
        )
        .expect("opus card");
    assert_eq!(opus.card.display_name.as_deref(), Some("Provider Name"));
    assert_eq!(opus.window_source, Some(ModelCardWindowSource::Registry));
    assert_eq!(
        opus.catalog_window_hint(),
        Some(CatalogContextWindowHint::ModelRegistry(
            NonZeroU64::new(1_000_000).unwrap()
        ))
    );

    // Provider card with explicit context_window tags window_source = ProviderCatalog.
    let siwc_card = ModelCard {
        context_window: NonZeroU64::new(500_000),
        reasoning: Some(ReasoningCapability {
            supported: true,
            supported_efforts: vec![ReasoningEffort::new("high").unwrap()],
            default_effort: None,
        }),
        ..ModelCard::default()
    };
    let merged_siwc = registry
        .resolve(
            "gpt-5.4",
            ModelCardLookupContext {
                provider_kind: Some(ConfiguredProviderKind::ChatGptPlan),
                base_url: Some("https://chatgpt.com/backend-api/codex"),
                provider_card: Some(&siwc_card),
            },
        )
        .expect("siwc merged");
    assert_eq!(
        merged_siwc.window_source,
        Some(ModelCardWindowSource::ProviderCatalog)
    );
    assert_eq!(
        merged_siwc
            .card
            .effective_context_window()
            .map(NonZeroU64::get),
        Some(500_000)
    );

    // Ambiguous non-canonical full-table model is rejected; unique match succeeds.
    assert!(
        registry
            .resolve("shared-ambiguous", ModelCardLookupContext::default())
            .is_none()
    );
    assert_eq!(
        registry
            .resolve("only-in-vendor-a", ModelCardLookupContext::default())
            .and_then(|r| r.card.effective_context_window())
            .map(NonZeroU64::get),
        Some(96_000)
    );

    // Loopback endpoints skip cloud registry fallback.
    assert!(
        registry
            .resolve(
                "gpt-5.4",
                ModelCardLookupContext {
                    provider_kind: Some(ConfiguredProviderKind::OpenAiCompatible),
                    base_url: Some("http://127.0.0.1:11434/v1"),
                    provider_card: None,
                }
            )
            .is_none()
    );
}

#[tokio::test]
async fn sync_handles_gzip_etag_ttl_url_change_and_corrupt_cache() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cache_path = temp.path().join("model-cards.json");

    // Corrupt cache fails open to empty registry.
    tokio::fs::write(&cache_path, b"{not valid json")
        .await
        .expect("corrupt write");
    let registry = Arc::new(ModelCardRegistry::load_from_cache_path(
        &cache_path,
        "http://127.0.0.1/api.json",
    ));
    assert!(
        registry
            .resolve("gpt-5.4", ModelCardLookupContext::default())
            .is_none()
    );

    let (url, requests_rx) = serve_sequence(vec![
        FixtureResponse {
            status: "200 OK",
            headers: vec![
                ("Content-Encoding", "gzip".to_owned()),
                ("ETag", "\"v1\"".to_owned()),
            ],
            body: gzip_bytes(sample_models_dev_json()),
        },
        FixtureResponse {
            status: "304 Not Modified",
            headers: vec![("ETag", "\"v1\"".to_owned())],
            body: Vec::new(),
        },
    ])
    .await;

    let mut epoch_rx = registry.subscribe();
    let svc = ModelCardsSyncService::new(
        Arc::clone(&registry),
        cache_path.clone(),
        url.clone(),
        merry::HttpProxyPolicy::Disabled,
        false,
    )
    .with_ttl(Duration::from_secs(3600));

    // Initial sync downloads gzip, updates registry, and bumps epoch.
    let updated = svc
        .refresh_conditional(CancellationToken::new())
        .await
        .expect("initial sync");
    assert_eq!(
        updated,
        ModelCardsRefreshOutcome::Updated { model_count: 6 }
    );
    assert!(epoch_rx.has_changed().expect("watch"));
    assert!(*epoch_rx.borrow_and_update() > 0);

    // Within TTL, background refresh skips network completely.
    let mut handle = svc.start_background_sync();
    handle.shutdown().await;

    // Conditional refresh sends If-None-Match and receives 304.
    let not_mod = svc
        .refresh_conditional(CancellationToken::new())
        .await
        .expect("304 sync");
    assert_eq!(not_mod, ModelCardsRefreshOutcome::NotModified);

    let requests = requests_rx.await.expect("requests");
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("accept-encoding: gzip")
    );
    assert!(
        requests[1]
            .to_ascii_lowercase()
            .contains("if-none-match: \"v1\"")
    );

    // Unnormalized equivalent URL (uppercase host / missing trailing slash) matches cache.
    let cache_dir = tempfile::tempdir().expect("tempdir");
    let custom_cache = cache_dir.path().join("custom.json");
    std::fs::write(
        &custom_cache,
        r#"{
            "version": 1,
            "source_url": "https://mirror.corp/",
            "fetched_at_unix_ms": 1,
            "providers": {
                "customvendor": {
                    "alpha-1": { "context_window": 64000 }
                }
            }
        }"#,
    )
    .expect("write cache");
    let normalized_hit =
        ModelCardRegistry::load_from_cache_path(&custom_cache, "https://MIRROR.CORP");
    let vendor_hit = normalized_hit
        .resolve("CustomVendor/alpha-1", ModelCardLookupContext::default())
        .expect("normalized URL cache hit + case-insensitive vendor prefix");
    assert_eq!(
        vendor_hit.card.context_window.map(NonZeroU64::get),
        Some(64_000)
    );

    // Changing source_url treats old disk cache as a miss.
    let switched =
        ModelCardRegistry::load_from_cache_path(&cache_path, "https://other.test/api.json");
    assert!(
        switched
            .resolve("gpt-5.4", ModelCardLookupContext::default())
            .is_none()
    );
}

#[tokio::test]
async fn sync_rejects_gzip_bomb_unsafe_urls_redirects_and_cancellation() {
    assert!(sync::validate_source_url("http://models.dev/api.json").is_err());
    assert!(sync::validate_source_url("https://user:pass@models.dev/api.json").is_err());
    assert!(sync::validate_source_url("https://models.dev/api.json").is_ok());
    assert!(sync::validate_source_url("http://127.0.0.1:8080/api.json").is_ok());

    let temp = tempfile::tempdir().expect("tempdir");
    let make_svc = |url: String| {
        ModelCardsSyncService::new(
            Arc::new(ModelCardRegistry::empty()),
            temp.path().join("model-cards.json"),
            url,
            merry::HttpProxyPolicy::Disabled,
            false,
        )
    };

    // Pre-cancelled token short-circuits without network.
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let cancel_err = make_svc("http://127.0.0.1:1/api.json".to_owned())
        .refresh_force(pre_cancel)
        .await
        .expect_err("cancelled refresh must fail");
    assert!(matches!(cancel_err, ModelCardsError::Cancelled));

    // Redirect with embedded credentials is rejected by redirect policy.
    let (cred_url, _rx) = serve_sequence(vec![FixtureResponse {
        status: "302 Found",
        headers: vec![(
            "Location",
            "http://user:pass@127.0.0.1:9/api.json".to_owned(),
        )],
        body: Vec::new(),
    }])
    .await;
    let cred_err = make_svc(cred_url)
        .refresh_force(CancellationToken::new())
        .await
        .expect_err("redirect with credentials must fail");
    assert!(matches!(cred_err, ModelCardsError::Transport(_)));

    // Redirect loop exceeding MAX_REDIRECTS (5) is rejected.
    let loop_responses: Vec<FixtureResponse> = (0..6)
        .map(|i| FixtureResponse {
            status: "302 Found",
            headers: vec![("Location", format!("/hop-{}", i + 1))],
            body: Vec::new(),
        })
        .collect();
    let (loop_url, _rx) = serve_sequence(loop_responses).await;
    let loop_err = make_svc(loop_url)
        .refresh_force(CancellationToken::new())
        .await
        .expect_err("too many redirects must fail");
    assert!(matches!(loop_err, ModelCardsError::Transport(_)));

    // Gzip bomb exceeding 16 MiB decompressed cap is rejected.
    let bomb = gzip_bytes(&vec![b' '; 17 * 1024 * 1024]);
    let (bomb_url, _rx) = serve_sequence(vec![FixtureResponse {
        status: "200 OK",
        headers: vec![("Content-Encoding", "gzip".to_owned())],
        body: bomb,
    }])
    .await;
    let err = make_svc(bomb_url)
        .refresh_force(CancellationToken::new())
        .await
        .expect_err("gzip bomb must be rejected");
    assert!(err.to_string().contains("decompressed payload exceeded"));
}
