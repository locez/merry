use crate::{
    OpenAiProvider,
    provider::{
        ReqwestChunkSource, attach_resolved_headers, bounded_url_host, openai_headers,
        resolve_bearer_token,
    },
    siwc_error::{
        extract_openai_error_details, is_terminal_siwc_auth_code, map_auth_token_error_to_catalog,
        siwc_static_message,
    },
};
use merry_llm::{
    BearerTokenRefresh, ModelCard, ModelCatalog, ModelCatalogEntry, ModelCatalogError,
    ModelCatalogErrorKind, ModelCatalogFuture, ModelCatalogProvider, ModelCost, ModelModalities,
    ModelName, ReasoningCapability, ReasoningEffort, TokenCostMicros,
    provider_support::{
        BoundedReadError, MAX_MODEL_CATALOG_BODY_BYTES, MAX_MODEL_CATALOG_ENTRIES,
        MAX_PROVIDER_ERROR_BODY_BYTES, classify_model_catalog_status_code, deserialize_lossy_opt,
        format_transport_error_message, read_bounded_exact, read_bounded_prefix,
    },
};
use serde::Deserialize;
use std::num::NonZeroU64;
use tokio_util::sync::CancellationToken;

impl ModelCatalogProvider for OpenAiProvider {
    fn list_models<'a>(&'a self, cancellation_token: CancellationToken) -> ModelCatalogFuture<'a> {
        Box::pin(async move {
            if cancellation_token.is_cancelled() {
                return Err(ModelCatalogError::cancelled());
            }

            let endpoint = models_endpoint(self.config().base_url())?;
            let request_host = bounded_url_host(&endpoint);
            let bearer_token = resolve_bearer_token(
                self.config().auth(),
                BearerTokenRefresh::IfNeeded,
                &cancellation_token,
            )
            .await
            .map_err(map_auth_token_error_to_catalog)?;

            let response = send_models_request(
                self,
                &endpoint,
                &bearer_token,
                request_host.as_deref(),
                &cancellation_token,
            )
            .await?;

            let response = if response.status() == reqwest::StatusCode::UNAUTHORIZED
                && self.config().is_chatgpt_plan()
            {
                let status = response.status();
                let Some(error_body) = read_bounded_prefix(
                    MAX_PROVIDER_ERROR_BODY_BYTES,
                    &cancellation_token,
                    &mut ReqwestChunkSource(response),
                )
                .await
                else {
                    return Err(ModelCatalogError::cancelled());
                };
                let details = extract_openai_error_details(&error_body);
                let code = details.as_ref().and_then(|details| details.code.as_deref());
                if is_terminal_siwc_auth_code(code) {
                    return Err(terminal_siwc_catalog_error(status, code));
                }

                let refreshed_token = resolve_bearer_token(
                    self.config().auth(),
                    BearerTokenRefresh::AfterRejection {
                        rejected_token: bearer_token,
                    },
                    &cancellation_token,
                )
                .await
                .map_err(map_auth_token_error_to_catalog)?;
                send_models_request(
                    self,
                    &endpoint,
                    &refreshed_token,
                    request_host.as_deref(),
                    &cancellation_token,
                )
                .await?
            } else {
                response
            };

            let status = response.status();
            if !status.is_success() {
                return Err(status_error(status));
            }
            let body = read_bounded_body(response, &cancellation_token).await?;
            parse_models_catalog(&body)
        })
    }
}

async fn send_models_request(
    provider: &OpenAiProvider,
    endpoint: &reqwest::Url,
    bearer_token: &str,
    request_host: Option<&str>,
    cancellation_token: &CancellationToken,
) -> Result<reqwest::Response, ModelCatalogError> {
    let headers = openai_headers(
        provider.config(),
        bearer_token,
        "application/json",
        false,
        None,
    );
    let request = attach_resolved_headers(provider.client.get(endpoint.clone()), &headers)
        .map_err(|error| {
            ModelCatalogError::new(ModelCatalogErrorKind::Protocol, &error.to_string())
        })?;

    tokio::select! {
        () = cancellation_token.cancelled() => Err(ModelCatalogError::cancelled()),
        response = request.send() => response.map_err(|error| {
            transport_error(&error, request_host)
        }),
    }
}

fn parse_models_catalog(body: &[u8]) -> Result<ModelCatalog, ModelCatalogError> {
    let wire = serde_json::from_slice::<ModelsResponse>(body).map_err(|_| {
        ModelCatalogError::new(
            ModelCatalogErrorKind::Protocol,
            "OpenAI-compatible model catalog returned malformed JSON",
        )
    })?;

    if let Some(data) = wire.data {
        if data.len() > MAX_MODEL_CATALOG_ENTRIES {
            return Err(ModelCatalogError::new(
                ModelCatalogErrorKind::Protocol,
                "OpenAI-compatible model catalog exceeded 10000 entries",
            ));
        }

        let mut models = Vec::with_capacity(data.len());
        for (index, model) in data.into_iter().enumerate() {
            let id = ModelName::new(&model.id).map_err(|_| {
                ModelCatalogError::new(
                    ModelCatalogErrorKind::Protocol,
                    &format!(
                        "OpenAI-compatible model catalog entry {index} has an invalid model ID"
                    ),
                )
            })?;
            let owner = model.owned_by.clone();
            let card = model.into_card();
            models.push(ModelCatalogEntry::new(id, owner.as_deref())?.with_card(card));
        }
        return Ok(ModelCatalog::new(models));
    }

    if let Some(siwc_models) = wire.models {
        if siwc_models.len() > MAX_MODEL_CATALOG_ENTRIES {
            return Err(ModelCatalogError::new(
                ModelCatalogErrorKind::Protocol,
                "OpenAI-compatible model catalog exceeded 10000 entries",
            ));
        }

        let mut models = Vec::with_capacity(siwc_models.len());
        for (index, model) in siwc_models.into_iter().enumerate() {
            if model.visibility.as_deref() != Some("list") {
                continue;
            }
            let id = ModelName::new(&model.slug).map_err(|_| {
                ModelCatalogError::new(
                    ModelCatalogErrorKind::Protocol,
                    &format!(
                        "OpenAI-compatible model catalog entry {index} has an invalid model ID"
                    ),
                )
            })?;
            let card = model.into_card();
            models.push(ModelCatalogEntry::new(id, None)?.with_card(card));
        }
        return Ok(ModelCatalog::from_ordered(models));
    }

    Err(ModelCatalogError::new(
        ModelCatalogErrorKind::Protocol,
        "OpenAI-compatible model catalog returned malformed JSON",
    ))
}

fn terminal_siwc_catalog_error(
    status: reqwest::StatusCode,
    code: Option<&str>,
) -> ModelCatalogError {
    if let Some(static_message) = siwc_static_message(code) {
        ModelCatalogError::new(
            ModelCatalogErrorKind::Authentication,
            &format!("OpenAI-compatible model catalog returned HTTP {status}: {static_message}"),
        )
    } else {
        status_error(status)
    }
}

#[derive(Debug, Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Option<Vec<ModelWire>>,
    #[serde(default)]
    models: Option<Vec<SiwcModelWire>>,
}

#[derive(Debug, Deserialize)]
struct ModelWire {
    id: String,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    owned_by: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    context_length: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    context_window: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    max_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    max_output_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    top_provider: Option<TopProviderWire>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    supported_parameters: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    architecture: Option<ArchitectureWire>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    pricing: Option<OpenRouterPricingWire>,
}

#[derive(Debug, Deserialize)]
struct TopProviderWire {
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    context_length: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    max_completion_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ArchitectureWire {
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    input_modalities: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    output_modalities: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterPricingWire {
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    prompt: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    completion: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    input_cache_read: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    input_cache_write: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    internal_reasoning: Option<String>,
}

impl ModelWire {
    fn into_card(self) -> Option<ModelCard> {
        let display_name = self
            .display_name
            .or(self.name)
            .and_then(|value| ModelCard::sanitize_display_name(&value));
        let top_ctx = self.top_provider.as_ref().and_then(|tp| tp.context_length);
        let top_out = self
            .top_provider
            .as_ref()
            .and_then(|tp| tp.max_completion_tokens);
        let context_window = self
            .context_window
            .or(self.context_length)
            .or(top_ctx)
            .and_then(NonZeroU64::new);
        let max_input_tokens = self.max_input_tokens.and_then(NonZeroU64::new);
        let max_output_tokens = self.max_output_tokens.or(top_out).and_then(NonZeroU64::new);

        let mut supports_tool_call = None;
        let mut supports_structured_output = None;
        let mut reasoning = None;
        if let Some(params) = self.supported_parameters {
            let has = |needle: &str| params.iter().any(|p| p.eq_ignore_ascii_case(needle));
            if has("tools") {
                supports_tool_call = Some(true);
            }
            if has("structured_outputs") || has("response_format") {
                supports_structured_output = Some(true);
            }
            if has("reasoning") || has("include_reasoning") || has("reasoning_effort") {
                reasoning = Some(ReasoningCapability {
                    supported: true,
                    supported_efforts: Vec::new(),
                    default_effort: None,
                });
            }
        }

        let input_modalities = self
            .architecture
            .as_ref()
            .and_then(|arch| arch.input_modalities.as_deref())
            .and_then(|items| ModelModalities::from_labels(items.iter().map(String::as_str)));
        let output_modalities = self
            .architecture
            .as_ref()
            .and_then(|arch| arch.output_modalities.as_deref())
            .and_then(|items| ModelModalities::from_labels(items.iter().map(String::as_str)));
        let cost = self.pricing.and_then(parse_per_token_pricing);

        let card = ModelCard {
            display_name,
            context_window,
            max_input_tokens,
            max_output_tokens,
            reasoning,
            input_modalities,
            output_modalities,
            supports_tool_call,
            supports_structured_output,
            supports_attachments: None,
            cost,
            status: None,
        };
        (!card.is_empty()).then_some(card)
    }
}

fn parse_per_token_pricing(wire: OpenRouterPricingWire) -> Option<ModelCost> {
    let parse = |raw: Option<String>| -> Option<TokenCostMicros> {
        let per_token: f64 = raw?.trim().parse().ok()?;
        TokenCostMicros::from_usd_per_million(per_token * 1_000_000.0)
    };
    let cost = ModelCost {
        input: parse(wire.prompt),
        output: parse(wire.completion),
        cache_read: parse(wire.input_cache_read),
        cache_write: parse(wire.input_cache_write),
        reasoning: parse(wire.internal_reasoning),
    };
    (!cost.is_empty()).then_some(cost)
}

#[derive(Debug, Deserialize)]
struct SiwcModelWire {
    slug: String,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    visibility: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    context_window: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    max_context_window: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    default_reasoning_level: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    supported_reasoning_levels: Option<Vec<serde_json::Value>>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    input_modalities: Option<Vec<String>>,
}

impl SiwcModelWire {
    fn into_card(self) -> Option<ModelCard> {
        let display_name = self
            .display_name
            .and_then(|value| ModelCard::sanitize_display_name(&value));
        let context_window = self
            .context_window
            .or(self.max_context_window)
            .and_then(NonZeroU64::new);
        let default_effort = self
            .default_reasoning_level
            .as_deref()
            .and_then(|raw| ReasoningEffort::new(raw).ok());
        let mut supported_efforts = Vec::new();
        if let Some(levels) = self.supported_reasoning_levels {
            for level in levels {
                let raw = level
                    .as_str()
                    .or_else(|| level.get("effort").and_then(serde_json::Value::as_str));
                if let Some(effort) = raw.and_then(|value| ReasoningEffort::new(value).ok())
                    && !supported_efforts.contains(&effort)
                {
                    supported_efforts.push(effort);
                }
            }
        }
        let reasoning = (!supported_efforts.is_empty() || default_effort.is_some()).then_some(
            ReasoningCapability {
                supported: true,
                supported_efforts,
                default_effort,
            },
        );
        let input_modalities = self
            .input_modalities
            .as_deref()
            .and_then(|items| ModelModalities::from_labels(items.iter().map(String::as_str)));

        let card = ModelCard {
            display_name,
            context_window,
            max_input_tokens: None,
            max_output_tokens: None,
            reasoning,
            input_modalities,
            output_modalities: None,
            supports_tool_call: None,
            supports_structured_output: None,
            supports_attachments: None,
            cost: None,
            status: None,
        };
        (!card.is_empty()).then_some(card)
    }
}

fn models_endpoint(base_url: &str) -> Result<reqwest::Url, ModelCatalogError> {
    let mut endpoint = reqwest::Url::parse(base_url).map_err(|_| {
        ModelCatalogError::new(
            ModelCatalogErrorKind::Protocol,
            "OpenAI-compatible model catalog base URL is invalid",
        )
    })?;
    endpoint
        .path_segments_mut()
        .map_err(|()| {
            ModelCatalogError::new(
                ModelCatalogErrorKind::Protocol,
                "OpenAI-compatible model catalog base URL cannot contain path segments",
            )
        })?
        .pop_if_empty()
        .push("models");
    Ok(endpoint)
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

fn status_error(status: reqwest::StatusCode) -> ModelCatalogError {
    let kind = classify_model_catalog_status_code(status.as_u16());
    ModelCatalogError::new(
        kind,
        &format!("OpenAI-compatible model catalog returned HTTP {status}"),
    )
}

fn transport_error(error: &reqwest::Error, request_host: Option<&str>) -> ModelCatalogError {
    let message =
        format_transport_error_message("OpenAI-compatible model catalog", request_host, error);
    ModelCatalogError::new(ModelCatalogErrorKind::Transport, &message)
}

fn catalog_too_large() -> ModelCatalogError {
    ModelCatalogError::new(
        ModelCatalogErrorKind::Protocol,
        "OpenAI-compatible model catalog exceeded 8 MiB",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpenAiProviderConfig;
    use merry_llm::{ModelCatalogErrorKind, ModelCatalogProvider};
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn lists_models_with_openai_compatible_headers_and_normalization() {
        let body = br#"{"object":"list","data":[{"id":"zeta","owned_by":"gateway"},{"id":"alpha","owned_by":"openai"},{"id":"alpha","owned_by":"duplicate"}]}"#;
        let (base_url, request) = serve_response("200 OK", body).await;
        let provider = OpenAiProvider::new(
            OpenAiProviderConfig::new("sk-test-secret")
                .expect("valid config")
                .with_base_url(&format!("{base_url}/v1"))
                .expect("valid base url")
                .with_organization("org-test")
                .expect("valid organization")
                .with_project("proj-test")
                .expect("valid project"),
        )
        .expect("valid provider");

        let catalog = provider
            .list_models(CancellationToken::new())
            .await
            .expect("models should load");
        let request = request.await.expect("request should be captured");
        let request_lower = request.to_ascii_lowercase();

        assert!(request.starts_with("GET /v1/models HTTP/1.1\r\n"));
        assert!(request_lower.contains("authorization: bearer sk-test-secret\r\n"));
        assert!(request_lower.contains("openai-organization: org-test\r\n"));
        assert!(request_lower.contains("openai-project: proj-test\r\n"));
        assert!(request_lower.contains("user-agent: merry/"));
        assert_eq!(catalog.models().len(), 2);
        assert_eq!(catalog.models()[0].id().as_str(), "alpha");
        assert_eq!(catalog.models()[0].owner(), Some("openai"));
        assert_eq!(catalog.models()[1].id().as_str(), "zeta");
    }

    #[tokio::test]
    async fn lists_models_with_custom_static_headers_and_omits_session_id_headers() {
        let body = br#"{"object":"list","data":[{"id":"alpha","owned_by":"gateway"}]}"#;
        let (base_url, request) = serve_response("200 OK", body).await;
        let headers = merry_llm::ProviderHeaders::new([
            ("HTTP-Referer", "https://example.test"),
            ("User-Agent", "custom-catalog/1.0"),
            ("x-opencode-session", "${session_id}"),
        ])
        .expect("valid headers");
        let provider = OpenAiProvider::new(
            OpenAiProviderConfig::new("sk-test-secret")
                .expect("valid config")
                .with_base_url(&format!("{base_url}/v1"))
                .expect("valid base url")
                .with_headers(headers)
                .expect("headers allowed"),
        )
        .expect("valid provider");

        let catalog = provider
            .list_models(CancellationToken::new())
            .await
            .expect("models should load");
        let request = request.await.expect("request should be captured");
        let request_lower = request.to_ascii_lowercase();

        assert_eq!(catalog.models().len(), 1);
        assert!(request_lower.contains("http-referer: https://example.test\r\n"));
        assert!(request_lower.contains("user-agent: custom-catalog/1.0\r\n"));
        assert!(!request_lower.contains("user-agent: merry/"));
        assert!(!request_lower.contains("x-opencode-session"));
    }

    #[tokio::test]
    async fn maps_model_catalog_http_statuses_without_response_bodies() {
        for (status, expected) in [
            ("404 Not Found", ModelCatalogErrorKind::Unsupported),
            ("401 Unauthorized", ModelCatalogErrorKind::Authentication),
            ("429 Too Many Requests", ModelCatalogErrorKind::RateLimited),
            (
                "500 Internal Server Error",
                ModelCatalogErrorKind::Transport,
            ),
        ] {
            let (base_url, _request) = serve_response(status, b"provider secret body").await;
            let provider = OpenAiProvider::new(
                OpenAiProviderConfig::new("sk-test")
                    .expect("valid config")
                    .with_base_url(&format!("{base_url}/v1"))
                    .expect("valid base url"),
            )
            .expect("valid provider");

            let error = provider
                .list_models(CancellationToken::new())
                .await
                .expect_err("status should fail");

            assert_eq!(error.kind(), expected);
            assert!(!error.diagnostic().contains("provider secret body"));
        }
    }

    #[tokio::test]
    async fn rejects_malformed_and_oversized_model_catalogs() {
        let (base_url, _request) = serve_response("200 OK", b"not json").await;
        let provider = provider_for(&base_url);
        let malformed = provider
            .list_models(CancellationToken::new())
            .await
            .expect_err("malformed JSON should fail");
        assert_eq!(malformed.kind(), ModelCatalogErrorKind::Protocol);

        let oversized_body = Arc::new(vec![b'x'; MAX_MODEL_CATALOG_BODY_BYTES + 1]);
        let (base_url, _request) = serve_response_arc("200 OK", oversized_body).await;
        let oversized = provider_for(&base_url)
            .list_models(CancellationToken::new())
            .await
            .expect_err("oversized response should fail");
        assert_eq!(oversized.kind(), ModelCatalogErrorKind::Protocol);
    }

    #[tokio::test]
    async fn pre_cancelled_model_catalog_does_not_start_http_request() {
        let provider = provider_for("http://127.0.0.1:1");
        let token = CancellationToken::new();
        token.cancel();

        let error = provider
            .list_models(token)
            .await
            .expect_err("pre-cancelled discovery should stop");

        assert_eq!(error.kind(), ModelCatalogErrorKind::Cancelled);
    }

    #[tokio::test]
    async fn openai_catalog_transport_error_includes_host_and_underlying_cause() {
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

    fn provider_for(base_url: &str) -> OpenAiProvider {
        OpenAiProvider::new(
            OpenAiProviderConfig::new("sk-test")
                .expect("valid config")
                .with_base_url(&format!("{base_url}/v1"))
                .expect("valid base url"),
        )
        .expect("valid provider")
    }

    #[test]
    fn parses_siwc_and_gateway_model_cards_lossily() {
        let siwc_body = br#"{
            "models": [
                {
                    "slug": "gpt-6.2-sol",
                    "visibility": "list",
                    "display_name": "GPT-6.2-Sol",
                    "context_window": 500000,
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [
                        {"effort": "low"},
                        {"effort": "medium"},
                        {"effort": "bad\neffort"},
                        {"effort": "high"},
                        {"effort": "high"}
                    ],
                    "input_modalities": ["text", "image"]
                },
                {
                    "slug": "hidden-model",
                    "visibility": "hide"
                }
            ]
        }"#;
        let siwc = parse_models_catalog(siwc_body).expect("siwc catalog");
        assert_eq!(siwc.models().len(), 1);
        let card = siwc.models()[0].card().expect("siwc card");
        assert_eq!(card.display_name.as_deref(), Some("GPT-6.2-Sol"));
        assert_eq!(card.context_window.map(NonZeroU64::get), Some(500_000));
        assert!(card.input_modalities.expect("modalities").image);
        let reasoning = card.reasoning.as_ref().expect("reasoning");
        assert!(reasoning.supported);
        assert_eq!(
            reasoning
                .supported_efforts
                .iter()
                .map(ReasoningEffort::as_str)
                .collect::<Vec<_>>(),
            ["low", "medium", "high"]
        );
        assert_eq!(
            reasoning
                .default_effort
                .as_ref()
                .map(ReasoningEffort::as_str),
            Some("medium")
        );

        let gateway_body = br#"{
            "data": [
                {
                    "id": "anthropic/claude-opus",
                    "name": "Claude Opus",
                    "context_length": 1000000,
                    "top_provider": {"max_completion_tokens": 128000},
                    "supported_parameters": ["tools", "reasoning", "structured_outputs"],
                    "architecture": {"input_modalities": ["text", "image", "pdf"]},
                    "pricing": {"prompt": "0.000005", "completion": "0.000025"}
                },
                {
                    "id": "quirky-gateway-model",
                    "context_length": "128000",
                    "top_provider": "invalid",
                    "supported_parameters": 42,
                    "pricing": {"prompt": "not-a-number"}
                }
            ]
        }"#;
        let gateway = parse_models_catalog(gateway_body).expect("gateway catalog");
        assert_eq!(gateway.models().len(), 2);
        let opus = gateway.models()[0].card().expect("opus card");
        assert_eq!(opus.context_window.map(NonZeroU64::get), Some(1_000_000));
        assert_eq!(opus.max_output_tokens.map(NonZeroU64::get), Some(128_000));
        assert_eq!(opus.supports_tool_call, Some(true));
        assert_eq!(opus.supports_structured_output, Some(true));
        assert!(opus.reasoning.as_ref().is_some_and(|r| r.supported));
        assert!(opus.input_modalities.expect("modalities").pdf);
        assert_eq!(
            opus.cost.and_then(|c| c.input).map(TokenCostMicros::micros),
            Some(5_000_000)
        );
        assert_eq!(gateway.models()[1].card(), None);
    }

    async fn serve_response(
        status: &'static str,
        body: &'static [u8],
    ) -> (String, oneshot::Receiver<String>) {
        serve_response_arc(status, Arc::new(body.to_vec())).await
    }

    async fn serve_response_arc(
        status: &'static str,
        body: Arc<Vec<u8>>,
    ) -> (String, oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture listener");
        let address = listener.local_addr().expect("fixture address");
        let (request_tx, request_rx) = oneshot::channel();
        tokio::spawn(async move {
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
            let _ = request_tx.send(String::from_utf8_lossy(&request).into_owned());
            let headers = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket
                .write_all(headers.as_bytes())
                .await
                .expect("fixture headers");
            let _ = socket.write_all(body.as_slice()).await;
        });
        (format!("http://{address}"), request_rx)
    }
}
