use crate::{
    OpenAiProtocol, OpenAiProviderConfig, OpenAiProviderError, OpenAiServiceTier,
    render::ResponsesWireMode,
};
use merry_core::SessionId;
use merry_llm::{
    ModelError, ModelRequest, ModelStreamContext, ResolvedHttpHeader,
    provider_support::PROVIDER_USER_AGENT,
};
#[cfg(test)]
use serde_json::Value;
use std::borrow::Cow;

const AUTHORIZATION_HEADER: &str = "Authorization";
const ACCEPT_HEADER: &str = "Accept";
const SSE_ACCEPT_HEADER_VALUE: &str = "text/event-stream";
const USER_AGENT_HEADER: &str = "User-Agent";
const OPENAI_ORGANIZATION_HEADER: &str = "OpenAI-Organization";
const OPENAI_PROJECT_HEADER: &str = "OpenAI-Project";
const OPENAI_SERVICE_TIER_HEADER: &str = "OpenAI-Service-Tier";

#[derive(Debug, Clone, PartialEq)]
pub(super) struct OpenAiHttpRequest {
    pub(super) endpoint: reqwest::Url,
    pub(super) headers: Vec<ResolvedHttpHeader>,
    pub(super) body: Vec<u8>,
}

impl OpenAiHttpRequest {
    #[cfg(test)]
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|header| header.name.eq_ignore_ascii_case(name))
            .map(|header| header.value.as_str())
    }

    #[cfg(test)]
    pub(super) fn body_json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("valid rendered json")
    }
}

pub(crate) fn openai_headers(
    config: &OpenAiProviderConfig,
    bearer_token: &str,
    accept: &'static str,
    include_service_tier: bool,
    session_id: Option<&SessionId>,
) -> Vec<ResolvedHttpHeader> {
    let mut headers = vec![
        ResolvedHttpHeader {
            name: Cow::Borrowed(AUTHORIZATION_HEADER),
            value: format!("Bearer {bearer_token}"),
            sensitive: true,
        },
        ResolvedHttpHeader {
            name: Cow::Borrowed(ACCEPT_HEADER),
            value: accept.to_owned(),
            sensitive: false,
        },
        ResolvedHttpHeader {
            name: Cow::Borrowed(USER_AGENT_HEADER),
            value: PROVIDER_USER_AGENT.to_owned(),
            sensitive: false,
        },
    ];
    if let Some(organization) = config.organization() {
        headers.push(ResolvedHttpHeader {
            name: Cow::Borrowed(OPENAI_ORGANIZATION_HEADER),
            value: organization.to_owned(),
            sensitive: false,
        });
    }
    if let Some(project) = config.project() {
        headers.push(ResolvedHttpHeader {
            name: Cow::Borrowed(OPENAI_PROJECT_HEADER),
            value: project.to_owned(),
            sensitive: false,
        });
    }
    // OpenAI's Responses API requires `OpenAI-Service-Tier`, when present, to
    // match the JSON body `service_tier` field (both standard Responses and
    // ChatGPT Plan). Chat Completions does not use this header.
    if include_service_tier
        && config.protocol() == OpenAiProtocol::Responses
        && let Some(service_tier) = config.service_tier().map(OpenAiServiceTier::as_str)
    {
        headers.push(ResolvedHttpHeader {
            name: Cow::Borrowed(OPENAI_SERVICE_TIER_HEADER),
            value: service_tier.to_owned(),
            sensitive: false,
        });
    }

    config.headers().apply_to(&mut headers, session_id);
    headers
}

pub(super) fn request_headers(
    config: &OpenAiProviderConfig,
    bearer_token: &str,
    session_id: Option<&SessionId>,
) -> Vec<ResolvedHttpHeader> {
    openai_headers(
        config,
        bearer_token,
        SSE_ACCEPT_HEADER_VALUE,
        true,
        session_id,
    )
}

pub(super) fn build_openai_http_request(
    config: &OpenAiProviderConfig,
    bearer_token: &str,
    request: &ModelRequest,
    context: &ModelStreamContext,
) -> Result<OpenAiHttpRequest, ModelError> {
    let wire_mode = if config.is_chatgpt_plan() {
        ResponsesWireMode::ChatGptPlan
    } else {
        ResponsesWireMode::Standard
    };
    let (endpoint, body) = match config.protocol() {
        OpenAiProtocol::Responses => (
            responses_endpoint(config.base_url())?,
            crate::render::render_responses_request_bytes(
                request,
                context
                    .prompt_cache_key()
                    .map(merry_core::SessionId::as_str),
                config.service_tier(),
                wire_mode,
                config.extra_body(),
            )?,
        ),
        OpenAiProtocol::ChatCompletions => (
            chat_completions_endpoint(config.base_url())?,
            crate::chat_completions::render::render_chat_request_bytes(
                request,
                crate::chat_completions::render::ReasoningReplay::from_capabilities(
                    config.capabilities(),
                ),
                config.service_tier(),
                config.extra_body(),
            )?,
        ),
    };
    Ok(OpenAiHttpRequest {
        endpoint,
        headers: request_headers(config, bearer_token, context.session_id()),
        body,
    })
}

pub(super) fn build_and_trace_openai_http_request(
    config: &OpenAiProviderConfig,
    bearer_token: &str,
    request: &ModelRequest,
    context: &ModelStreamContext,
    span: &tracing::Span,
) -> Result<OpenAiHttpRequest, ModelError> {
    let http_request = build_openai_http_request(config, bearer_token, request, context)?;
    span.record("endpoint_path", http_request.endpoint.path());
    trace_openai_request_metadata(config, request, http_request.endpoint.path());
    Ok(http_request)
}

pub(super) fn trace_openai_request_metadata(
    config: &OpenAiProviderConfig,
    request: &ModelRequest,
    endpoint_path: &str,
) {
    tracing::debug!(
        event = "runtime.provider.request",
        provider_name = config.provider_name().as_str(),
        model = request.model().as_str(),
        message_count = request.messages().len(),
        tool_count = request.tools().len(),
        continuation_count = request.continuations().len(),
        max_output_tokens = request.generation().max_output_tokens(),
        allow_parallel_tool_calls = request.generation().allow_parallel_tool_calls(),
        endpoint_path,
        "runtime provider request metadata"
    );
}

fn responses_endpoint(base_url: &str) -> Result<reqwest::Url, ModelError> {
    let endpoint = format!("{}/responses", base_url.trim_end_matches('/'));
    reqwest::Url::parse(&endpoint).map_err(|error| {
        OpenAiProviderError::invalid_config(format!(
            "base_url does not form a valid Responses endpoint: {error}"
        ))
        .into()
    })
}

fn chat_completions_endpoint(base_url: &str) -> Result<reqwest::Url, ModelError> {
    let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    reqwest::Url::parse(&endpoint).map_err(|error| {
        OpenAiProviderError::invalid_config(format!(
            "base_url does not form a valid Chat Completions endpoint: {error}"
        ))
        .into()
    })
}
