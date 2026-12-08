//! Native OpenAI Sign in with ChatGPT (SIWC) OAuth 2.0 + OIDC + PKCE support.
//!
//! Isolated behind the additive `chatgpt-siwc-oauth` Cargo feature so embedding
//! hosts that manage their own Keychain/OAuth flow (such as `merry-uniffi`) do
//! not compile any OAuth, JWKS, or loopback server code.

mod codec;
pub mod id_token;
pub mod loopback;
pub mod oauth;

pub use id_token::{JwksDocument, VerifiedIdTokenClaims, verify_id_token};
pub use loopback::SiwcLoopbackServer;
pub use oauth::{
    LoopbackCallbackParams, OidcDiscovery, PendingAuthorization, ReauthHint, SiwcOAuthClient,
    TokenExchangeOutput, TokenRefreshOutput, ValidatedCallback, parse_manual_callback_url,
    rfc3986_encode,
};

use merry_core::HttpProxyPolicy;
use reqwest::Url;
use std::net::IpAddr;
use thiserror::Error;

/// Default OpenAI SIWC OIDC issuer.
pub const DEFAULT_ISSUER: &str = "https://auth.openai.com";
/// Default OpenAI Responses API resource audience for SIWC tokens.
pub const DEFAULT_RESOURCE: &str = "https://api.openai.com/v1";
/// Open-source dynamic client registration sentinel `client_id`.
pub const DYNAMIC_AGENT_CLIENT_ID: &str = "dynamic_agent_client";
/// Default agent display name hint sent during first dynamic registration.
pub const DEFAULT_AGENT_NAME_HINT: &str = "merry";
/// Required OAuth scope authorizing direct ChatGPT plan usage.
pub const PLAN_USAGE_SCOPE: &str = "chatgpt.tokens.use.direct";
/// Full OAuth scope list requested during SIWC authorization.
pub const PLAN_USAGE_SCOPES: &[&str] = &[
    "openid",
    "profile",
    "email",
    "offline_access",
    "resource.invoke",
    "chatgpt.tokens.use.direct",
];

/// Client registration track used by [`SiwcOAuthClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiwcClientMode {
    /// Open-source local native app dynamic registration (`dynamic_agent_client`).
    Dynamic { agent_name_hint: String },
    /// Pre-registered static `oaiapp_...` client ID.
    Static { client_id: String },
}

/// Validated configuration for [`SiwcOAuthClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcClientConfig {
    issuer: String,
    resource: String,
    mode: SiwcClientMode,
    proxy_policy: HttpProxyPolicy,
}

impl SiwcClientConfig {
    /// Constructs the default dynamic open-source SIWC client config targeting
    /// OpenAI's production issuer and Responses resource with system proxy support.
    #[must_use]
    pub fn default_dynamic() -> Self {
        Self {
            issuer: DEFAULT_ISSUER.to_owned(),
            resource: DEFAULT_RESOURCE.to_owned(),
            mode: SiwcClientMode::Dynamic {
                agent_name_hint: DEFAULT_AGENT_NAME_HINT.to_owned(),
            },
            proxy_policy: HttpProxyPolicy::SystemEnv,
        }
    }

    /// Constructs a validated SIWC client configuration.
    pub fn new(
        issuer: impl Into<String>,
        resource: impl Into<String>,
        mode: SiwcClientMode,
    ) -> Result<Self, SiwcError> {
        let issuer = normalize_and_validate_url("issuer", &issuer.into(), true)?;
        let allow_http_loopback = is_http_loopback_url(&issuer);
        let resource =
            normalize_and_validate_url("resource", &resource.into(), allow_http_loopback)?;
        validate_client_mode(&mode)?;
        Ok(Self {
            issuer,
            resource,
            mode,
            proxy_policy: HttpProxyPolicy::SystemEnv,
        })
    }

    /// Overrides the HTTP proxy policy used for SIWC OAuth HTTP calls.
    #[must_use]
    pub fn with_proxy_policy(mut self, proxy_policy: HttpProxyPolicy) -> Self {
        self.proxy_policy = proxy_policy;
        self
    }

    /// Returns the configured OIDC issuer URL.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Returns the configured OAuth `resource` URI.
    #[must_use]
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// Returns the configured client registration mode.
    #[must_use]
    pub fn mode(&self) -> &SiwcClientMode {
        &self.mode
    }

    /// Returns the configured HTTP proxy policy.
    #[must_use]
    pub fn proxy_policy(&self) -> &HttpProxyPolicy {
        &self.proxy_policy
    }

    pub(crate) fn allows_http_loopback(&self) -> bool {
        is_http_loopback_url(&self.issuer)
    }
}

/// Errors produced by SIWC OAuth, OIDC ID token verification, and loopback handling.
#[derive(Debug, Error)]
pub enum SiwcError {
    #[error("invalid SIWC configuration: {reason}")]
    InvalidConfig { reason: String },
    #[error("OIDC discovery failed: {reason}")]
    DiscoveryFailed { reason: String },
    #[error("invalid OAuth callback: {reason}")]
    InvalidCallback { reason: String },
    #[error("OAuth callback state mismatch")]
    StateMismatch,
    #[error("authorization denied ({code}): {description}")]
    AuthorizationDenied { code: String, description: String },
    #[error(
        "ChatGPT OAuth grant rejected ({code}{})",
        format_optional_description(description.as_deref())
    )]
    InvalidGrant {
        code: String,
        description: Option<String>,
    },
    #[error("ChatGPT authorization did not grant plan usage scope (`chatgpt.tokens.use.direct`)")]
    MissingPlanUsageScope,
    #[error("ID token verification failed: {reason}")]
    InvalidIdToken { reason: String },
    #[error("OAuth token endpoint returned a malformed response")]
    MalformedTokenResponse,
    #[error("temporary ChatGPT OAuth error: {message}")]
    Transient { message: String },
    #[error("failed to bind local OAuth callback server: {reason}")]
    LoopbackBind { reason: String },
    #[error("ChatGPT sign-in timed out waiting for browser callback")]
    TimedOut,
    #[error("ChatGPT sign-in was cancelled")]
    Cancelled,
}

fn format_optional_description(description: Option<&str>) -> String {
    match description {
        Some(text) if !text.is_empty() => format!(": {text}"),
        _ => String::new(),
    }
}

pub(crate) fn validate_registered_client_id(client_id: &str) -> Result<(), SiwcError> {
    if client_id.trim().is_empty()
        || client_id == DYNAMIC_AGENT_CLIENT_ID
        || client_id
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(SiwcError::InvalidConfig {
            reason: "client_id must be a non-empty, non-dynamic identifier without whitespace or control characters".to_owned(),
        });
    }
    Ok(())
}

fn validate_client_mode(mode: &SiwcClientMode) -> Result<(), SiwcError> {
    match mode {
        SiwcClientMode::Dynamic { agent_name_hint } => {
            if agent_name_hint.trim().is_empty()
                || agent_name_hint.chars().any(char::is_control)
                || agent_name_hint.len() > 128
            {
                return Err(SiwcError::InvalidConfig {
                    reason: "agent_name_hint must be non-empty, <= 128 bytes, and contain no control characters".to_owned(),
                });
            }
        }
        SiwcClientMode::Static { client_id } => {
            validate_registered_client_id(client_id)?;
        }
    }
    Ok(())
}

pub(crate) fn is_http_loopback_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    url.scheme() == "http"
        && url.port().is_some()
        && url.host_str().and_then(|host| host.parse::<IpAddr>().ok())
            == Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
}

pub(crate) fn normalize_and_validate_url(
    label: &str,
    raw: &str,
    allow_http_loopback: bool,
) -> Result<String, SiwcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(SiwcError::InvalidConfig {
            reason: format!("{label} URL must be non-empty and contain no control characters"),
        });
    }
    let parsed = Url::parse(trimmed).map_err(|_| SiwcError::InvalidConfig {
        reason: format!("{label} is not a valid URL"),
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SiwcError::InvalidConfig {
            reason: format!("{label} URL must not contain userinfo"),
        });
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(SiwcError::InvalidConfig {
            reason: format!("{label} URL must not contain query or fragment components"),
        });
    }
    validate_url_scheme_and_host(label, &parsed, allow_http_loopback)?;
    Ok(trimmed.trim_end_matches('/').to_owned())
}

pub(crate) fn validate_discovery_endpoint_url(
    label: &str,
    raw: &str,
    allow_http_loopback: bool,
) -> Result<String, SiwcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(SiwcError::DiscoveryFailed {
            reason: format!("{label} must be non-empty and contain no control characters"),
        });
    }
    let parsed = Url::parse(trimmed).map_err(|_| SiwcError::DiscoveryFailed {
        reason: format!("{label} is not a valid URL"),
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SiwcError::DiscoveryFailed {
            reason: format!("{label} must not contain userinfo"),
        });
    }
    if parsed.fragment().is_some() {
        return Err(SiwcError::DiscoveryFailed {
            reason: format!("{label} must not contain a fragment"),
        });
    }
    validate_url_scheme_and_host(label, &parsed, allow_http_loopback).map_err(|err| {
        SiwcError::DiscoveryFailed {
            reason: err.to_string(),
        }
    })?;
    Ok(trimmed.to_owned())
}

fn validate_url_scheme_and_host(
    label: &str,
    parsed: &Url,
    allow_http_loopback: bool,
) -> Result<(), SiwcError> {
    match parsed.scheme() {
        "https" => {
            if parsed.host_str().is_none_or(str::is_empty) {
                return Err(SiwcError::InvalidConfig {
                    reason: format!("{label} URL must include a host"),
                });
            }
            Ok(())
        }
        "http" if allow_http_loopback => {
            let is_ipv4_loopback = parsed
                .host_str()
                .and_then(|host| host.parse::<IpAddr>().ok())
                .is_some_and(|ip| ip == IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
            if is_ipv4_loopback && parsed.port().is_some() {
                Ok(())
            } else {
                Err(SiwcError::InvalidConfig {
                    reason: format!(
                        "{label} HTTP URL is only permitted for explicit 127.0.0.1:<port> loopback"
                    ),
                })
            }
        }
        _ => Err(SiwcError::InvalidConfig {
            reason: format!("{label} URL must use https://"),
        }),
    }
}

#[cfg(test)]
mod tests;
