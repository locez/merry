use crate::{
    AnthropicProvider,
    provider::{anthropic_request_headers, attach_resolved_headers, bounded_url_host},
};
use merry_llm::{
    ModelCard, ModelCatalog, ModelCatalogEntry, ModelCatalogError, ModelCatalogErrorKind,
    ModelCatalogFuture, ModelCatalogProvider, ModelName,
    provider_support::{
        BoundedReadError, MAX_MODEL_CATALOG_BODY_BYTES, MAX_MODEL_CATALOG_ENTRIES,
        classify_model_catalog_status_code, deserialize_lossy_opt, format_transport_error_message,
        read_bounded_exact,
    },
};
use serde::Deserialize;
use std::{collections::BTreeSet, num::NonZeroU64};
use tokio_util::sync::CancellationToken;

const MAX_CATALOG_PAGES: usize = 100;
const MAX_CURSOR_CHARS: usize = 256;

impl ModelCatalogProvider for AnthropicProvider {
    fn list_models<'a>(&'a self, cancellation_token: CancellationToken) -> ModelCatalogFuture<'a> {
        Box::pin(async move {
            if cancellation_token.is_cancelled() {
                return Err(ModelCatalogError::cancelled());
            }

            let endpoint = models_endpoint(self.config().base_url())?;
            let request_host = bounded_url_host(&endpoint);
            let mut after_id = None;
            let mut seen_cursors = BTreeSet::new();
            let mut models = Vec::new();

            for page_index in 0..MAX_CATALOG_PAGES {
                if cancellation_token.is_cancelled() {
                    return Err(ModelCatalogError::cancelled());
                }
                let mut page_endpoint = endpoint.clone();
                if let Some(cursor) = after_id.as_deref() {
                    page_endpoint
                        .query_pairs_mut()
                        .append_pair("after_id", cursor);
                }
                let headers = anthropic_request_headers(self.config(), "application/json", None);
                let request = attach_resolved_headers(self.client.get(page_endpoint), &headers)
                    .map_err(|error| {
                        ModelCatalogError::new(ModelCatalogErrorKind::Protocol, &error.to_string())
                    })?;
                let response = tokio::select! {
                    () = cancellation_token.cancelled() => {
                        return Err(ModelCatalogError::cancelled());
                    }
                    response = request.send() => response.map_err(|error| {
                        transport_error(&error, request_host.as_deref())
                    })?,
                };
                let status = response.status();
                if !status.is_success() {
                    return Err(status_error(status));
                }
                let body = read_bounded_body(response, &cancellation_token).await?;
                let page = serde_json::from_slice::<ModelsPage>(&body).map_err(|_| {
                    ModelCatalogError::new(
                        ModelCatalogErrorKind::Protocol,
                        "Anthropic model catalog returned malformed JSON",
                    )
                })?;
                if models.len().saturating_add(page.data.len()) > MAX_MODEL_CATALOG_ENTRIES {
                    return Err(ModelCatalogError::new(
                        ModelCatalogErrorKind::Protocol,
                        "Anthropic model catalog exceeded 10000 entries",
                    ));
                }
                for (entry_index, model) in page.data.into_iter().enumerate() {
                    let id = ModelName::new(&model.id).map_err(|_| {
                        ModelCatalogError::new(
                            ModelCatalogErrorKind::Protocol,
                            &format!(
                                "Anthropic model catalog page {page_index} entry {entry_index} has an invalid model ID"
                            ),
                        )
                    })?;
                    let owner = model
                        .owned_by
                        .as_deref()
                        .map(str::trim)
                        .filter(|owner| !owner.is_empty())
                        .map(str::to_owned);
                    let card = model.into_card();
                    models.push(ModelCatalogEntry::new(id, owner.as_deref())?.with_card(card));
                }
                if !page.has_more {
                    return Ok(ModelCatalog::new(models));
                }
                let cursor = validate_cursor(page.last_id.as_deref())?;
                if !seen_cursors.insert(cursor.clone()) {
                    return Err(ModelCatalogError::new(
                        ModelCatalogErrorKind::Protocol,
                        "Anthropic model catalog repeated a pagination cursor",
                    ));
                }
                after_id = Some(cursor);
            }

            Err(ModelCatalogError::new(
                ModelCatalogErrorKind::Protocol,
                "Anthropic model catalog exceeded 100 pages",
            ))
        })
    }
}

#[derive(Debug, Deserialize)]
struct ModelsPage {
    data: Vec<ModelWire>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    last_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ModelWire {
    id: String,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    owned_by: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    max_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    max_tokens: Option<u64>,
}

impl ModelWire {
    fn into_card(self) -> Option<ModelCard> {
        let card = ModelCard {
            display_name: self
                .display_name
                .and_then(|value| ModelCard::sanitize_display_name(&value)),
            max_input_tokens: self.max_input_tokens.and_then(NonZeroU64::new),
            max_output_tokens: self.max_tokens.and_then(NonZeroU64::new),
            ..ModelCard::default()
        };
        (!card.is_empty()).then_some(card)
    }
}

fn models_endpoint(base_url: &str) -> Result<reqwest::Url, ModelCatalogError> {
    crate::provider::anthropic_endpoint_url(base_url, "models").map_err(|_| {
        ModelCatalogError::new(
            ModelCatalogErrorKind::Protocol,
            "Anthropic model catalog base URL is invalid",
        )
    })
}

async fn read_bounded_body(
    response: reqwest::Response,
    cancellation_token: &CancellationToken,
) -> Result<Vec<u8>, ModelCatalogError> {
    let request_host = bounded_url_host(response.url());
    let content_length = response.content_length();
    let mut source = crate::provider::ReqwestChunkSource(response);
    read_bounded_exact(
        content_length,
        MAX_MODEL_CATALOG_BODY_BYTES,
        cancellation_token,
        &mut source,
    )
    .await
    .map_err(|error| match error {
        BoundedReadError::Cancelled => ModelCatalogError::cancelled(),
        BoundedReadError::TooLarge => catalog_too_large(),
        BoundedReadError::Source(error) => transport_error(&error, request_host.as_deref()),
    })
}

fn validate_cursor(cursor: Option<&str>) -> Result<String, ModelCatalogError> {
    let Some(cursor) = cursor else {
        return Err(invalid_cursor());
    };
    if cursor.trim().is_empty()
        || cursor.trim() != cursor
        || cursor.chars().any(char::is_control)
        || cursor.chars().count() > MAX_CURSOR_CHARS
    {
        return Err(invalid_cursor());
    }
    Ok(cursor.to_owned())
}

fn invalid_cursor() -> ModelCatalogError {
    ModelCatalogError::new(
        ModelCatalogErrorKind::Protocol,
        "Anthropic model catalog has_more response omitted a valid last_id cursor",
    )
}

fn status_error(status: reqwest::StatusCode) -> ModelCatalogError {
    let kind = classify_model_catalog_status_code(status.as_u16());
    let message = if kind == ModelCatalogErrorKind::Unsupported {
        format!(
            "Anthropic model catalog returned HTTP {status} (endpoint does not expose /v1/models; enter a model ID manually or use an OpenAI-compatible endpoint for model discovery)"
        )
    } else {
        format!("Anthropic model catalog returned HTTP {status}")
    };
    ModelCatalogError::new(kind, &message)
}

fn transport_error(error: &reqwest::Error, request_host: Option<&str>) -> ModelCatalogError {
    let message = format_transport_error_message("Anthropic model catalog", request_host, error);
    ModelCatalogError::new(ModelCatalogErrorKind::Transport, &message)
}

fn catalog_too_large() -> ModelCatalogError {
    ModelCatalogError::new(
        ModelCatalogErrorKind::Protocol,
        "Anthropic model catalog page exceeded 8 MiB",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AnthropicProviderConfig;
    use merry_llm::{ModelCatalogErrorKind, ModelCatalogProvider};
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn lists_paginated_anthropic_models_with_required_headers() {
        let pages = [
            Arc::new(
                br#"{"data":[{"id":"claude-zeta","type":"model"},{"id":"claude-alpha","type":"model"}],"has_more":true,"first_id":"claude-zeta","last_id":"claude-alpha"}"#.to_vec(),
            ),
            Arc::new(
                br#"{"data":[{"id":"claude-alpha","type":"model"},{"id":"claude-beta","type":"model"}],"has_more":false,"first_id":"claude-alpha","last_id":"claude-beta"}"#.to_vec(),
            ),
        ];
        let (base_url, requests) = serve_pages(vec![
            ("200 OK", pages[0].clone()),
            ("200 OK", pages[1].clone()),
        ])
        .await;
        let provider = AnthropicProvider::new(
            AnthropicProviderConfig::new("sk-ant-test-secret")
                .expect("valid config")
                .with_base_url(&base_url)
                .expect("valid base url")
                .with_api_version("2025-01-01")
                .expect("valid API version"),
        )
        .expect("valid provider");

        let catalog = provider
            .list_models(CancellationToken::new())
            .await
            .expect("models should load");
        let requests = requests.await.expect("requests should be captured");
        let first = requests[0].to_ascii_lowercase();

        assert!(requests[0].starts_with("GET /v1/models HTTP/1.1\r\n"));
        assert!(requests[1].starts_with("GET /v1/models?after_id=claude-alpha HTTP/1.1\r\n"));
        assert!(first.contains("x-api-key: sk-ant-test-secret\r\n"));
        assert!(first.contains("anthropic-version: 2025-01-01\r\n"));
        assert!(first.contains("user-agent: merry/"));
        assert_eq!(
            catalog
                .models()
                .iter()
                .map(|model| model.id().as_str())
                .collect::<Vec<_>>(),
            ["claude-alpha", "claude-beta", "claude-zeta"]
        );
    }

    #[tokio::test]
    async fn lists_models_with_custom_static_headers_and_omits_session_id_headers() {
        let page = Arc::new(
            br#"{"data":[{"id":"claude-alpha","type":"model"}],"has_more":false}"#.to_vec(),
        );
        let (base_url, requests) = serve_pages(vec![("200 OK", page)]).await;
        let headers = merry_llm::ProviderHeaders::new([
            ("anthropic-beta", "models-beta"),
            ("User-Agent", "custom-ant-models/1.0"),
            ("x-session", "${session_id}"),
        ])
        .expect("valid headers");
        let provider = AnthropicProvider::new(
            AnthropicProviderConfig::new("sk-ant-test-secret")
                .expect("valid config")
                .with_base_url(&base_url)
                .expect("valid base url")
                .with_headers(headers),
        )
        .expect("valid provider");

        let catalog = provider
            .list_models(CancellationToken::new())
            .await
            .expect("models should load");
        let requests = requests.await.expect("requests should be captured");
        let first = requests[0].to_ascii_lowercase();

        assert_eq!(catalog.models().len(), 1);
        assert!(first.contains("anthropic-beta: models-beta\r\n"));
        assert!(first.contains("user-agent: custom-ant-models/1.0\r\n"));
        assert!(!first.contains("user-agent: merry/"));
        assert!(!first.contains("x-session"));
    }

    #[tokio::test]
    async fn rejects_missing_pagination_cursor_and_maps_statuses() {
        let missing_cursor = Arc::new(
            br#"{"data":[{"id":"claude-alpha"}],"has_more":true,"last_id":null}"#.to_vec(),
        );
        let (base_url, _requests) = serve_pages(vec![("200 OK", missing_cursor)]).await;
        let error = provider_for(&base_url)
            .list_models(CancellationToken::new())
            .await
            .expect_err("missing cursor should fail");
        assert_eq!(error.kind(), ModelCatalogErrorKind::Protocol);

        for (status, expected) in [
            ("401 Unauthorized", ModelCatalogErrorKind::Authentication),
            ("404 Not Found", ModelCatalogErrorKind::Unsupported),
            ("429 Too Many Requests", ModelCatalogErrorKind::RateLimited),
            (
                "500 Internal Server Error",
                ModelCatalogErrorKind::Transport,
            ),
        ] {
            let body = Arc::new(b"provider secret body".to_vec());
            let (base_url, _requests) = serve_pages(vec![(status, body)]).await;
            let error = provider_for(&base_url)
                .list_models(CancellationToken::new())
                .await
                .expect_err("status should fail");
            assert_eq!(error.kind(), expected);
            assert!(!error.diagnostic().contains("provider secret body"));
            if expected == ModelCatalogErrorKind::Unsupported {
                assert!(error.diagnostic().contains("OpenAI-compatible"));
            }
        }
    }

    #[tokio::test]
    async fn lists_single_page_compatible_models_without_has_more_and_dedups_v1_suffix() {
        let page = Arc::new(
            br#"{"object":"list","data":[{"id":"anthropic/claude-sonnet-4","owned_by":"openrouter"},{"id":"deepseek-v4-pro","owned_by":"   "}]}"#
                .to_vec(),
        );
        let (base_url, requests) = serve_pages(vec![("200 OK", page)]).await;
        let provider = provider_for(&format!("{base_url}/zen/v1///"));

        let catalog = provider
            .list_models(CancellationToken::new())
            .await
            .expect("compatible single-page catalog without has_more should parse");
        let requests = requests.await.expect("requests should be captured");

        assert!(requests[0].starts_with("GET /zen/v1/models HTTP/1.1\r\n"));
        assert_eq!(catalog.models().len(), 2);
        assert_eq!(
            catalog.models()[0].id().as_str(),
            "anthropic/claude-sonnet-4"
        );
        assert_eq!(catalog.models()[0].owner(), Some("openrouter"));
        assert_eq!(catalog.models()[1].id().as_str(), "deepseek-v4-pro");
        assert_eq!(catalog.models()[1].owner(), None);
    }

    #[tokio::test]
    async fn rejects_oversized_anthropic_model_page() {
        let body = Arc::new(vec![b'x'; MAX_MODEL_CATALOG_BODY_BYTES + 1]);
        let (base_url, _requests) = serve_pages(vec![("200 OK", body)]).await;

        let error = provider_for(&base_url)
            .list_models(CancellationToken::new())
            .await
            .expect_err("oversized page should fail");

        assert_eq!(error.kind(), ModelCatalogErrorKind::Protocol);
    }

    #[tokio::test]
    async fn pre_cancelled_anthropic_catalog_stops_before_network() {
        let token = CancellationToken::new();
        token.cancel();

        let error = provider_for("http://127.0.0.1:1")
            .list_models(token)
            .await
            .expect_err("pre-cancelled discovery should stop");

        assert_eq!(error.kind(), ModelCatalogErrorKind::Cancelled);
    }

    #[tokio::test]
    async fn anthropic_catalog_transport_error_includes_host_and_underlying_cause() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("ephemeral listener");
        let address = listener.local_addr().expect("ephemeral addr");
        drop(listener);

        let error = provider_for(&format!("http://{address}"))
            .list_models(CancellationToken::new())
            .await
            .expect_err("closed port should fail transport");

        assert_eq!(error.kind(), ModelCatalogErrorKind::Transport);
        assert!(
            error.diagnostic().contains(&address.to_string()),
            "expected host in diagnostic, got: {}",
            error.diagnostic()
        );
        let url_suffix = format!("(http://{address}/v1/models): ");
        let cause = error
            .diagnostic()
            .split_once(&url_suffix)
            .map(|(_, tail)| tail.trim())
            .unwrap_or_default();
        assert!(
            !cause.is_empty(),
            "expected underlying cause chain after reqwest URL wrapper, got: {}",
            error.diagnostic()
        );
    }

    #[tokio::test]
    async fn anthropic_proxy_policy_supports_disabled_and_redacts_explicit_proxy_credentials() {
        let (base_url, _requests) = serve_pages(vec![(
            "200 OK",
            Arc::new(br#"{"data":[{"id":"claude-proxy-test"}],"has_more":false}"#.to_vec()),
        )])
        .await;
        let direct = AnthropicProvider::new(
            AnthropicProviderConfig::new("sk-ant-test")
                .expect("valid config")
                .with_base_url(&base_url)
                .expect("valid base URL")
                .with_proxy_policy(merry_core::HttpProxyPolicy::Disabled),
        )
        .expect("valid provider");
        let catalog = direct
            .list_models(CancellationToken::new())
            .await
            .expect("Disabled proxy policy should reach local server");
        assert_eq!(catalog.models()[0].id().as_str(), "claude-proxy-test");

        let closed = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("ephemeral bind");
        let closed_port = closed.local_addr().expect("ephemeral addr").port();
        drop(closed);

        let proxied = AnthropicProvider::new(
            AnthropicProviderConfig::new("sk-ant-test")
                .expect("valid config")
                .with_base_url(&base_url)
                .expect("valid base URL")
                .with_proxy_policy(
                    merry_core::HttpProxyPolicy::explicit(format!(
                        "socks5h://bob:topsecret@127.0.0.1:{closed_port}"
                    ))
                    .expect("valid explicit proxy"),
                ),
        )
        .expect("valid provider");
        let err = proxied
            .list_models(CancellationToken::new())
            .await
            .expect_err("unreachable explicit SOCKS5 proxy should fail");
        assert_eq!(err.kind(), ModelCatalogErrorKind::Transport);
        assert!(
            !err.diagnostic().contains("bob") && !err.diagnostic().contains("topsecret"),
            "proxy userinfo leaked in Anthropic diagnostic: {}",
            err.diagnostic()
        );
    }

    fn provider_for(base_url: &str) -> AnthropicProvider {
        AnthropicProvider::new(
            AnthropicProviderConfig::new("sk-ant-test")
                .expect("valid config")
                .with_base_url(base_url)
                .expect("valid base URL"),
        )
        .expect("valid provider")
    }

    #[tokio::test]
    async fn parses_anthropic_model_card_fields_lossily() {
        let page = Arc::new(
            br#"{
                "data": [
                    {"id": "claude-opus-4-6", "display_name": "Claude Opus 4.6", "max_input_tokens": 1000000, "max_tokens": 128000},
                    {"id": "claude-quirky", "display_name": 123, "max_input_tokens": "bad", "max_tokens": 0}
                ],
                "has_more": false
            }"#
            .to_vec(),
        );
        let (base_url, _requests) = serve_pages(vec![("200 OK", page)]).await;
        let catalog = provider_for(&base_url)
            .list_models(CancellationToken::new())
            .await
            .expect("catalog should parse");

        assert_eq!(catalog.models().len(), 2);
        let opus = catalog.models()[0].card().expect("opus card");
        assert_eq!(opus.display_name.as_deref(), Some("Claude Opus 4.6"));
        assert_eq!(opus.max_input_tokens.map(NonZeroU64::get), Some(1_000_000));
        assert_eq!(opus.max_output_tokens.map(NonZeroU64::get), Some(128_000));
        assert_eq!(catalog.models()[1].card(), None);
    }

    async fn serve_pages(
        pages: Vec<(&'static str, Arc<Vec<u8>>)>,
    ) -> (String, oneshot::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture listener");
        let address = listener.local_addr().expect("fixture address");
        let (requests_tx, requests_rx) = oneshot::channel();
        tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in pages {
                let (mut socket, _) = listener.accept().await.expect("fixture accept");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = socket.read(&mut buffer).await.expect("fixture read");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                requests.push(String::from_utf8_lossy(&request).into_owned());
                let headers = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket
                    .write_all(headers.as_bytes())
                    .await
                    .expect("fixture headers");
                let _ = socket.write_all(body.as_slice()).await;
            }
            let _ = requests_tx.send(requests);
        });
        (format!("http://{address}"), requests_rx)
    }
}
