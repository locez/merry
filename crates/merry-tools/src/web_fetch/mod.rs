//! Lightweight HTTP fetcher with dual-gate SSRF protection and HTML-to-Markdown conversion.

use crate::{
    errors::{
        network_domain_permission_required, simple_tool_failed, simple_tool_failed_with_diagnostic,
    },
    ssrf::{
        SsrfPolicy, check_ssrf_url, check_ssrf_url_static, effective_allow_local,
        is_explicit_local_host, strip_brackets,
    },
};
use merry_core::PendingToolCall;
use merry_runtime::{
    LivePolicyHandle, NetworkAccessDecision, RegisteredTool, ToolActionKind, ToolBuildError,
    ToolExecutionContext, ToolExecutionError, ToolExecutionOutcome, ToolExecutor,
    ToolExecutorFuture, UntrustedFence, normalize_network_domain,
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use url::Url;

#[cfg(test)]
mod fence_tests;
mod html;

/// Registered tool name for lightweight HTTP/HTML fetching.
pub const WEB_FETCH_TOOL: &str = "web_fetch";

const DEFAULT_TIMEOUT_SECS: u64 = 20;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_MAX_OUTPUT_CHARS: usize = 32_000;
const MAX_REDIRECTS: usize = 10;

/// Configuration for [`WebFetchTool`].
#[derive(Debug, Clone)]
pub struct WebFetchConfig {
    allow_local: bool,
    timeout: Duration,
    max_response_bytes: usize,
    max_output_chars: usize,
    live_network_policy: Option<LivePolicyHandle>,
}

impl Default for WebFetchConfig {
    fn default() -> Self {
        Self {
            allow_local: true,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
            live_network_policy: None,
        }
    }
}

impl WebFetchConfig {
    /// Sets whether explicit loopback targets (`localhost`, `127.0.0.1`, `::1`) are permitted.
    #[must_use]
    pub fn with_allow_local(mut self, allow_local: bool) -> Self {
        self.allow_local = allow_local;
        self
    }

    /// Attaches the live unified [`LivePolicyHandle`] shared with
    /// session permissions, workspace `allowed_domains`, and `network` policy.
    #[must_use]
    pub fn with_live_network_policy(mut self, policy: LivePolicyHandle) -> Self {
        self.live_network_policy = Some(policy);
        self
    }

    /// Overrides the per-request timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the maximum response body size downloaded in bytes.
    #[must_use]
    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
    }

    /// Overrides the maximum model-visible output characters.
    #[must_use]
    pub fn with_max_output_chars(mut self, max_output_chars: usize) -> Self {
        self.max_output_chars = max_output_chars;
        self
    }
}

#[merry_tools_macros::tool(
    crate = "crate",
    name = "web_fetch",
    description = "Fetch a static web page, API JSON endpoint, or plain text document over HTTP/HTTPS and return clean extracted Markdown or text. Use this instead of browser tools when reading documentation or non-interactive URLs. Unauthenticated requests only; external and private-network URLs follow the active network policy. An SSRF refusal is final for that URL. Cross-host redirects stop and return the redirect URL instead of following automatically."
)]
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WebFetchInput {
    #[schemars(
        description = "Target http:// or https:// URL to fetch.",
        length(min = 1)
    )]
    url: String,
    #[serde(default)]
    #[schemars(
        description = "Optional maximum character length for returned extracted content.",
        range(min = 100)
    )]
    max_chars: Option<usize>,
}

/// Built-in SSRF-guarded HTTP/HTML fetch tool.
#[derive(Debug, Clone)]
pub struct WebFetchTool {
    config: Arc<WebFetchConfig>,
}

impl WebFetchTool {
    /// Creates a `web_fetch` tool with the supplied configuration.
    #[must_use]
    pub fn new(config: WebFetchConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }

    /// Converts this tool into a registered runtime tool.
    pub fn into_registered_tool(self) -> Result<RegisteredTool, ToolBuildError> {
        let spec = WebFetchInput::tool_spec()?;
        Ok(
            RegisteredTool::new(spec, Arc::new(self), ToolActionKind::Network)
                .with_permissioned_network_lane()
                .with_parallel_safe_execution(),
        )
    }
}

impl Default for WebFetchTool {
    fn default() -> Self {
        Self::new(WebFetchConfig::default())
    }
}

impl ToolExecutor for WebFetchTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            if context.cancellation_token().is_cancelled() {
                return Err(ToolExecutionError::Cancelled);
            }
            let input: WebFetchInput = match call.arguments().deserialize_as() {
                Ok(input) => input,
                Err(error) => {
                    return Ok(simple_tool_failed(
                        WEB_FETCH_TOOL,
                        "web_fetch_invalid_arguments",
                        format!("invalid web_fetch arguments: {error}"),
                        None,
                    ));
                }
            };
            tokio::select! {
                biased;
                () = context.cancellation_token().cancelled() => Err(ToolExecutionError::Cancelled),
                result = execute_fetch(&self.config, input, context.approved_network_domains()) => result,
            }
        })
    }
}

async fn execute_fetch(
    config: &WebFetchConfig,
    input: WebFetchInput,
    approved_once_domains: &[String],
) -> Result<ToolExecutionOutcome, ToolExecutionError> {
    let url = match Url::parse(input.url.trim()) {
        Ok(url) => url,
        Err(error) => {
            return Ok(simple_tool_failed(
                WEB_FETCH_TOOL,
                "web_fetch_invalid_url",
                format!("invalid URL {:?}: {error}", input.url),
                None,
            ));
        }
    };

    let effective_allow_local =
        effective_allow_local(config.allow_local, config.live_network_policy.as_ref());
    // Private/intranet targets are governed by the unified network permission
    // policy when attached; standalone callers without a policy stay fail-closed.
    let ssrf_policy = SsrfPolicy::new(effective_allow_local, config.live_network_policy.is_some());

    // 1. Unbypassable static SSRF checks before any policy prompt or DNS lookup.
    if let Err(reason) = check_ssrf_url_static(&url, ssrf_policy) {
        return Ok(simple_tool_failed(
            WEB_FETCH_TOOL,
            "web_fetch_ssrf_blocked",
            reason,
            Some(url.as_str()),
        ));
    }

    // 2. Unified network & domain admission before issuing DNS or HTTP traffic.
    if let Some(policy) = config.live_network_policy.as_ref()
        && let Some(raw_host) = url.host_str()
    {
        match policy.evaluate_network_host(raw_host, approved_once_domains) {
            NetworkAccessDecision::Allow => {}
            NetworkAccessDecision::Deny => {
                return Ok(simple_tool_failed(
                    WEB_FETCH_TOOL,
                    "web_fetch_network_denied",
                    format!(
                        "outbound network access to {:?} is denied by current network policy",
                        raw_host
                    ),
                    Some(url.as_str()),
                ));
            }
            NetworkAccessDecision::RequireReview => {
                return Err(network_domain_permission_required(
                    WEB_FETCH_TOOL,
                    url.as_str(),
                    raw_host,
                    format!("Fetch {url}"),
                ));
            }
        }
    }

    // 3. Full DNS-resolving SSRF gate and pinned connection.
    let initial_addrs = match check_ssrf_url(&url, ssrf_policy).await {
        Ok(addrs) => addrs,
        Err(reason) => {
            return Ok(simple_tool_failed(
                WEB_FETCH_TOOL,
                "web_fetch_ssrf_blocked",
                reason,
                Some(url.as_str()),
            ));
        }
    };

    let client = match build_pinned_client(config, &url, &initial_addrs) {
        Ok(client) => client,
        Err(error) => {
            return Ok(simple_tool_failed(
                WEB_FETCH_TOOL,
                "web_fetch_client_error",
                error,
                Some(url.as_str()),
            ));
        }
    };

    let mut current_url = url.clone();
    let response = match follow_same_host_redirects(&client, ssrf_policy, &mut current_url).await {
        Ok(RedirectStep::Response(resp)) => resp,
        Ok(RedirectStep::CrossHostRedirect {
            status_code,
            redirect_url,
        }) => {
            let summary = format!(
                "Stopped at cross-host redirect ({status_code}) from {current_url} to {redirect_url}. Inspect the destination URL and fetch it directly if intended."
            );
            return Ok(ToolExecutionOutcome::succeeded_text(summary));
        }
        Err(outcome) => return Ok(*outcome),
    };

    let status_code = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);

    let (raw_bytes, body_truncated) =
        match read_bounded_body(response, config.max_response_bytes).await {
            Ok(data) => data,
            Err(error) => {
                return Ok(simple_tool_failed(
                    WEB_FETCH_TOOL,
                    "web_fetch_read_failed",
                    error,
                    Some(current_url.as_str()),
                ));
            }
        };

    let (title, full_extracted) = format_response_content(&raw_bytes, content_type.as_deref());
    let limit = input
        .max_chars
        .unwrap_or(config.max_output_chars)
        .min(config.max_output_chars);
    let (model_body, text_truncated) = truncate_chars(&full_extracted, limit);
    let truncated = body_truncated || text_truncated;

    if status_code >= 400 {
        let summary = format!("HTTP {status_code} fetching {current_url}");
        let detail = format!("{summary}\n\n{model_body}");
        let model_error = format_fenced_web_fetch_model_text(
            &format!("{summary}\n"),
            title.as_deref(),
            &model_body,
            truncated,
        );
        return Ok(simple_tool_failed_with_diagnostic(
            WEB_FETCH_TOOL,
            "web_fetch_http_error",
            &detail,
            &summary,
            Some(current_url.as_str()),
        )
        .with_model_text(model_error));
    }

    let mut raw_summary = format!("URL: {current_url}\nStatus: {status_code}\n");
    if let Some(title_text) = title.as_deref() {
        raw_summary.push_str(&format!("Title: {title_text}\n"));
    }
    raw_summary.push('\n');
    raw_summary.push_str(&model_body);
    if truncated {
        raw_summary.push_str("\n\n[truncated]");
    }

    let model_summary = format_fenced_web_fetch_model_text(
        &format!("URL: {current_url}\nStatus: {status_code}\n"),
        title.as_deref(),
        &model_body,
        truncated,
    );

    Ok(ToolExecutionOutcome::succeeded_text(raw_summary).with_model_text(model_summary))
}

fn format_fenced_web_fetch_model_text(
    header: &str,
    title: Option<&str>,
    body: &str,
    truncated: bool,
) -> String {
    let fence = UntrustedFence::new();
    let mut out = String::from(header);
    if let Some(title_text) = title {
        out.push_str("Title:\n");
        out.push_str(&fence.wrap("web_fetch:title", title_text));
        out.push('\n');
    }
    out.push('\n');
    out.push_str(&fence.wrap("web_fetch:body", body));
    if truncated {
        out.push_str("\n\n[truncated]");
    }
    out
}

enum RedirectStep {
    Response(reqwest::Response),
    CrossHostRedirect {
        status_code: u16,
        redirect_url: String,
    },
}

async fn follow_same_host_redirects(
    client: &reqwest::Client,
    ssrf_policy: SsrfPolicy,
    current_url: &mut Url,
) -> Result<RedirectStep, Box<ToolExecutionOutcome>> {
    for hop in 0..=MAX_REDIRECTS {
        let response = client
            .get(current_url.clone())
            .send()
            .await
            .map_err(|error| {
                Box::new(simple_tool_failed(
                    WEB_FETCH_TOOL,
                    "web_fetch_request_failed",
                    format!(
                        "HTTP request failed: {}",
                        merry_core::redact_url_userinfo_in_text(&error.to_string())
                    ),
                    Some(current_url.as_str()),
                ))
            })?;
        let status = response.status();
        if !status.is_redirection() {
            return Ok(RedirectStep::Response(response));
        }
        let Some(location) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
        else {
            return Ok(RedirectStep::Response(response));
        };
        let next_url = current_url.join(location).map_err(|error| {
            Box::new(simple_tool_failed(
                WEB_FETCH_TOOL,
                "web_fetch_invalid_redirect",
                format!("invalid redirect location {location:?}: {error}"),
                Some(current_url.as_str()),
            ))
        })?;
        let https_downgrade = current_url.scheme() == "https"
            && next_url.scheme() == "http"
            && !next_url.host_str().is_some_and(is_explicit_local_host);
        if !same_host(current_url, &next_url) || https_downgrade {
            return Ok(RedirectStep::CrossHostRedirect {
                status_code: status.as_u16(),
                redirect_url: next_url.to_string(),
            });
        }
        if hop == MAX_REDIRECTS {
            return Err(Box::new(simple_tool_failed(
                WEB_FETCH_TOOL,
                "web_fetch_too_many_redirects",
                format!("exceeded {MAX_REDIRECTS} same-host redirects"),
                Some(next_url.as_str()),
            )));
        }
        if let Err(reason) = check_ssrf_url(&next_url, ssrf_policy).await {
            return Err(Box::new(simple_tool_failed(
                WEB_FETCH_TOOL,
                "web_fetch_ssrf_blocked",
                reason,
                Some(next_url.as_str()),
            )));
        }
        *current_url = next_url;
    }
    unreachable!("redirect loop returns within bounded hops")
}

fn build_pinned_client(
    config: &WebFetchConfig,
    url: &Url,
    addrs: &[SocketAddr],
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(config.timeout)
        .user_agent(concat!("MerryWebFetch/", env!("CARGO_PKG_VERSION")));

    if let Some(host) = url.host_str()
        && !addrs.is_empty()
    {
        builder = builder.resolve_to_addrs(strip_brackets(host), addrs);
    }

    builder.build().map_err(|error| {
        format!(
            "failed to build HTTP client: {}",
            merry_core::redact_url_userinfo_in_text(&error.to_string())
        )
    })
}

fn same_host(a: &Url, b: &Url) -> bool {
    let normalize = |u: &Url| u.host_str().and_then(normalize_network_domain);
    matches!((normalize(a), normalize(b)), (Some(left), Some(right)) if left == right)
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool), String> {
    let mut out = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("error reading response body: {error}"))?
    {
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        if chunk.len() > remaining {
            out.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        out.extend_from_slice(&chunk);
    }
    Ok((out, truncated))
}

fn format_response_content(bytes: &[u8], content_type: Option<&str>) -> (Option<String>, String) {
    let mime = content_type
        .unwrap_or("text/plain")
        .split(';')
        .next()
        .unwrap_or("text/plain")
        .trim()
        .to_ascii_lowercase();

    let text = String::from_utf8_lossy(bytes);
    if mime == "text/html" || mime == "application/xhtml+xml" {
        let title = html::extract_html_title(&text);
        let md = html::html_to_markdown(&text);
        let content = if md.trim().is_empty() {
            "[HTML page had no extractable text content]".to_owned()
        } else {
            md
        };
        return (title, content);
    }
    if mime == "application/json" || mime.ends_with("+json") {
        let formatted = serde_json::from_slice::<serde_json::Value>(bytes)
            .and_then(|v| serde_json::to_string_pretty(&v))
            .unwrap_or_else(|_| text.into_owned());
        return (None, html::strip_base64_data_uris(&formatted));
    }
    if mime.starts_with("text/")
        || mime.contains("xml")
        || mime.contains("javascript")
        || mime.contains("yaml")
    {
        let cleaned = html::strip_base64_data_uris(&text);
        let content = if cleaned.trim().is_empty() {
            "[empty text response]".to_owned()
        } else {
            cleaned
        };
        return (None, content);
    }
    (
        None,
        format!("[non-text content type={mime} bytes={}]", bytes.len()),
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text.to_owned(), false);
    }
    let truncated: String = text.chars().take(max_chars).collect();
    (truncated, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::StatusCode,
        response::{Html, IntoResponse, Redirect},
        routing::get,
    };
    use merry_core::{
        PendingToolCall, ToolCallArguments, ToolCallId, ToolCallResultStatus, ToolName,
    };
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    pub(super) fn test_call(args: serde_json::Value) -> PendingToolCall {
        PendingToolCall::new(
            ToolCallId::new("call-web-fetch").expect("valid id"),
            ToolName::new(WEB_FETCH_TOOL).expect("valid name"),
            ToolCallArguments::try_from(args).expect("object args"),
        )
    }

    #[tokio::test]
    async fn blocks_ssrf_targets_and_fetches_loopback_html_when_allowed() {
        let blocked_tool = WebFetchTool::new(WebFetchConfig::default().with_allow_local(false));
        let blocked = blocked_tool
            .execute(
                test_call(json!({"url": "http://127.0.0.1:8080/"})),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect("returns failed outcome");
        assert_eq!(blocked.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            blocked.diagnostic().expect("diag").code(),
            "web_fetch_ssrf_blocked"
        );

        let app = Router::new()
            .route(
                "/docs",
                get(|| async {
                    Html("<html><head><title>Test Page</title></head><body><h1>Hello</h1><p>World</p><script>bad()</script></body></html>")
                }),
            )
            .route(
                "/bounce",
                get(|| async { Redirect::temporary("https://other.example.com/target").into_response() }),
            )
            .route(
                "/local-redirect",
                get(|| async { (StatusCode::FOUND, [("location", "/docs")]).into_response() }),
            );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let local_tool = WebFetchTool::default();
        let ok = local_tool
            .execute(
                test_call(
                    json!({"url": format!("http://127.0.0.1:{}/local-redirect", addr.port())}),
                ),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect("fetch succeeds");
        assert_eq!(ok.status(), ToolCallResultStatus::Succeeded);
        let text = ok.content().as_str();
        assert!(text.contains("Title: Test Page"));
        assert!(text.contains("# Hello"));
        assert!(!text.contains("bad()"));
        assert!(!text.contains(merry_runtime::UNTRUSTED_DATA_OPEN_PREFIX));
        let model_text = ok
            .model_content()
            .expect("web_fetch attaches fenced model body")
            .as_str();
        assert!(model_text.contains(merry_runtime::UNTRUSTED_DATA_OPEN_PREFIX));
        assert!(model_text.contains(merry_runtime::UNTRUSTED_DATA_CLOSE_PREFIX));
        assert!(model_text.contains("Test Page"));
        assert!(model_text.contains("# Hello"));

        let cross_host = local_tool
            .execute(
                test_call(json!({"url": format!("http://127.0.0.1:{}/bounce", addr.port())})),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect("cross-host redirect returns cleanly");
        assert_eq!(cross_host.status(), ToolCallResultStatus::Succeeded);
        assert!(cross_host.model_content().is_none());
        assert!(
            cross_host
                .content()
                .as_str()
                .contains("https://other.example.com/target")
        );

        server.abort();
    }

    #[tokio::test]
    async fn web_fetch_enforces_live_network_policy_domain_grants_and_ssrf_floor() {
        use merry_core::CapabilityPolicy;
        use merry_runtime::{
            LivePolicyHandle, NetworkAccessPolicy, PermissionedAction, ProcessSessionPermissions,
            RequestedCapability, ToolExecutionError,
        };

        // 1. network = "deny" hard-denies external domains before review (and without DNS).
        let deny_policy =
            LivePolicyHandle::for_network(NetworkAccessPolicy::new(CapabilityPolicy::Deny, true));
        let deny_tool =
            WebFetchTool::new(WebFetchConfig::default().with_live_network_policy(deny_policy));
        let denied = deny_tool
            .execute(
                test_call(json!({"url": "https://docs.rs/serde"})),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect("network deny returns failed outcome without review");
        assert_eq!(denied.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            denied.diagnostic().expect("diag").code(),
            "web_fetch_network_denied"
        );

        // 2. network = "ask" triggers structured domain-level PermissionRequired.
        let session_permissions = ProcessSessionPermissions::new();
        let ask_policy = LivePolicyHandle::for_network(
            NetworkAccessPolicy::new(CapabilityPolicy::Ask, true)
                .with_session_permissions(session_permissions.view()),
        );
        let ask_tool = WebFetchTool::new(
            WebFetchConfig::default().with_live_network_policy(ask_policy.clone()),
        );
        let err = ask_tool
            .execute(
                test_call(json!({"url": "https://Docs.RS/serde"})),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect_err("ask policy should require domain approval");
        match err {
            ToolExecutionError::PermissionRequired(requirement) => {
                assert_eq!(
                    requirement.action(),
                    &PermissionedAction::NetworkUrl {
                        tool: WEB_FETCH_TOOL.to_owned(),
                        url: "https://docs.rs/serde".to_owned(),
                        host: "docs.rs".to_owned(),
                    }
                );
                assert_eq!(
                    requirement.requested(),
                    &[RequestedCapability::NetworkDomain("docs.rs".to_owned())]
                );
            }
            other => panic!("expected PermissionRequired, got {other:?}"),
        }

        // 3. Exact hostname match only: approving docs.rs does NOT approve www.docs.rs.
        session_permissions
            .retain_domain_grants(["docs.rs".to_owned()])
            .expect("domain grant recorded");
        let www_err = ask_tool
            .execute(
                test_call(json!({"url": "https://www.docs.rs/serde"})),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect_err("www.docs.rs must not inherit docs.rs grant");
        assert!(matches!(www_err, ToolExecutionError::PermissionRequired(_)));

        // 3b. Private/intranet targets flow through the same network policy:
        // network = "deny" denies them, network = "ask" prompts per host and preserves http://.
        let private_denied = deny_tool
            .execute(
                test_call(json!({"url": "http://10.0.0.1/secret"})),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect("private IP denied by network=deny");
        assert_eq!(private_denied.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            private_denied.diagnostic().expect("diag").code(),
            "web_fetch_network_denied"
        );
        for (url, expected_host) in [
            ("http://192.168.1.10:8080/api", "192.168.1.10"),
            ("http://100.64.0.5:3000/status", "100.64.0.5"),
            (
                "http://[fd7a:115c:a1e0::1]:8080/status",
                "fd7a:115c:a1e0::1",
            ),
            ("http://example.com:8080/plain", "example.com"),
        ] {
            let private_err = ask_tool
                .execute(
                    test_call(json!({"url": url})),
                    ToolExecutionContext::new(CancellationToken::new()),
                )
                .await
                .expect_err("private IP under network=ask should require domain approval");
            match private_err {
                ToolExecutionError::PermissionRequired(requirement) => {
                    assert_eq!(
                        requirement.action(),
                        &PermissionedAction::NetworkUrl {
                            tool: WEB_FETCH_TOOL.to_owned(),
                            url: url.to_owned(),
                            host: expected_host.to_owned(),
                        }
                    );
                    assert_eq!(
                        requirement.requested(),
                        &[RequestedCapability::NetworkDomain(expected_host.to_owned())]
                    );
                }
                other => panic!("expected PermissionRequired for {url}, got {other:?}"),
            }
        }
        // Without a live network policy attached, private IPs remain fail-closed.
        let standalone_private = WebFetchTool::default()
            .execute(
                test_call(json!({"url": "http://10.0.0.1/secret"})),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect("standalone tool blocks private IP");
        assert_eq!(standalone_private.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            standalone_private.diagnostic().expect("diag").code(),
            "web_fetch_ssrf_blocked"
        );

        // 4. Hard SSRF floor (non-HTTP schemes and cloud metadata) cannot be bypassed even when network = "allow".
        let allow_policy =
            LivePolicyHandle::for_network(NetworkAccessPolicy::new(CapabilityPolicy::Allow, true));
        let allow_tool =
            WebFetchTool::new(WebFetchConfig::default().with_live_network_policy(allow_policy));
        for blocked_url in [
            "file:///etc/passwd",
            "http://169.254.169.254/latest/meta-data",
            "http://100.100.100.200/latest/meta-data",
        ] {
            let outcome = allow_tool
                .execute(
                    test_call(json!({"url": blocked_url})),
                    ToolExecutionContext::new(CancellationToken::new()),
                )
                .await
                .expect("ssrf returns failed outcome");
            assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
            assert!(
                matches!(
                    outcome.diagnostic().expect("diag").code(),
                    "web_fetch_ssrf_blocked" | "web_fetch_invalid_url"
                ),
                "unexpected code for {blocked_url}: {:?}",
                outcome.diagnostic()
            );
        }

        // 5. allow_local = true still permits explicit loopback even when network = "deny".
        let app = Router::new().route("/ping", get(|| async { Html("<h1>pong</h1>") }));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let local_ok = deny_tool
            .execute(
                test_call(json!({"url": format!("http://127.0.0.1:{}/ping", addr.port())})),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect("loopback stays allowed when allow_local=true");
        assert_eq!(local_ok.status(), ToolCallResultStatus::Succeeded);
        assert!(local_ok.content().as_str().contains("pong"));

        // 6. Disabling allow_local in the live network policy blocks loopback.
        let no_local_policy =
            LivePolicyHandle::for_network(NetworkAccessPolicy::new(CapabilityPolicy::Allow, false));
        let no_local_tool =
            WebFetchTool::new(WebFetchConfig::default().with_live_network_policy(no_local_policy));
        let local_blocked = no_local_tool
            .execute(
                test_call(json!({"url": format!("http://127.0.0.1:{}/ping", addr.port())})),
                ToolExecutionContext::new(CancellationToken::new()),
            )
            .await
            .expect("loopback denied when allow_local=false");
        assert_eq!(local_blocked.status(), ToolCallResultStatus::Failed);
        assert_eq!(
            local_blocked.diagnostic().expect("diag").code(),
            "web_fetch_ssrf_blocked"
        );
        server.abort();
    }

    #[tokio::test]
    async fn web_fetch_redacts_proxy_userinfo_in_request_error_diagnostics() {
        const ENV_CHILD: &str = "MERRY_WEB_FETCH_PROXY_REDACT_CHILD";
        const ENV_TARGET_URL: &str = "MERRY_WEB_FETCH_PROXY_REDACT_URL";

        if std::env::var_os(ENV_CHILD).is_some() {
            let target_url = std::env::var(ENV_TARGET_URL).expect("target url");
            let tool = WebFetchTool::new(WebFetchConfig {
                allow_local: true,
                ..WebFetchConfig::default()
            });
            let outcome = tool
                .execute(
                    test_call(json!({"url": target_url})),
                    ToolExecutionContext::new(CancellationToken::new()),
                )
                .await
                .expect("tool returns failure outcome");
            assert_eq!(outcome.status(), ToolCallResultStatus::Failed);
            let diagnostic = outcome.diagnostic().expect("diagnostic");
            assert_eq!(diagnostic.code(), "web_fetch_request_failed");
            let combined = format!("{} {}", outcome.content().as_str(), diagnostic.message());
            assert!(
                !combined.contains("alice") && !combined.contains("p)s,s;x'y"),
                "proxy credentials must be redacted from web_fetch output/diagnostic: {combined}"
            );
            return;
        }

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("ephemeral bind");
        let closed_port = listener.local_addr().expect("ephemeral addr").port();
        drop(listener);

        let exe = std::env::current_exe().expect("current test binary");
        let output = tokio::process::Command::new(exe)
            .arg("--exact")
            .arg("web_fetch::tests::web_fetch_redacts_proxy_userinfo_in_request_error_diagnostics")
            .arg("--nocapture")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env(ENV_CHILD, "1")
            .env(ENV_TARGET_URL, "http://127.0.0.1:9/ping")
            .env(
                "ALL_PROXY",
                format!("socks5h://alice:p)s,s;x'y@127.0.0.1:{closed_port}"),
            )
            .output()
            .await
            .expect("spawn isolated web_fetch proxy child");
        assert!(
            output.status.success(),
            "web_fetch proxy redaction child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
