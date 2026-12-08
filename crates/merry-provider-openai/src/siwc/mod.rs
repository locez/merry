//! Native OpenAI Sign in with ChatGPT (SIWC) OAuth 2.0 + OIDC + PKCE support.

mod id_token;
mod loopback;

pub use id_token::VerifiedIdTokenClaims;
pub use loopback::{SiwcLoopbackServer, parse_manual_callback_url};

use aws_lc_rs::{digest, rand};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use id_token::{JwksDocument, current_unix_secs, verify_id_token};
use loopback::validate_loopback_redirect_uri;
use merry_core::HttpProxyPolicy;
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use std::{
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_ISSUER: &str = "https://auth.openai.com";
pub const DEFAULT_RESOURCE: &str = "https://api.openai.com/v1";
pub const DYNAMIC_AGENT_CLIENT_ID: &str = "dynamic_agent_client";
pub const DEFAULT_AGENT_NAME_HINT: &str = "merry";
pub const PLAN_USAGE_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const PLAN_USAGE_SCOPES: &[&str] = &[
    "openid",
    "profile",
    "email",
    "offline_access",
    "resource.invoke",
    "chatgpt.tokens.use.direct",
];

const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const REQUEST_ID_HEADERS: &[&str] = &[
    "x-request-id",
    "x-oai-request-id",
    "x-openai-request-id",
    "cf-ray",
];
const TERMINAL_REFRESH_CODES: &[&str] = &[
    "invalid_grant",
    "refresh_token_expired",
    "refresh_token_reused",
    "refresh_token_invalidated",
    "invalid_client",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiwcClientMode {
    Dynamic { agent_name_hint: String },
    Static { client_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiwcClientConfig {
    issuer: String,
    resource: String,
    mode: SiwcClientMode,
}

impl SiwcClientConfig {
    #[must_use]
    pub fn default_dynamic() -> Self {
        Self {
            issuer: DEFAULT_ISSUER.to_owned(),
            resource: DEFAULT_RESOURCE.to_owned(),
            mode: SiwcClientMode::Dynamic {
                agent_name_hint: DEFAULT_AGENT_NAME_HINT.to_owned(),
            },
        }
    }

    pub fn new(
        issuer: impl Into<String>,
        resource: impl Into<String>,
        mode: SiwcClientMode,
    ) -> Result<Self, SiwcError> {
        let issuer = validate_url("issuer", &issuer.into(), true, false)?;
        let resource = validate_url(
            "resource",
            &resource.into(),
            is_http_loopback(&issuer),
            false,
        )?;
        match &mode {
            SiwcClientMode::Dynamic { agent_name_hint }
                if agent_name_hint.trim().is_empty()
                    || agent_name_hint.chars().any(char::is_control)
                    || agent_name_hint.len() > 128 =>
            {
                return Err(SiwcError::InvalidConfig("invalid agent_name_hint".into()));
            }
            SiwcClientMode::Static { client_id } => validate_client_id(client_id)?,
            SiwcClientMode::Dynamic { .. } => {}
        }
        Ok(Self {
            issuer,
            resource,
            mode,
        })
    }
}

#[derive(Debug, Error)]
pub enum SiwcError {
    #[error("invalid SIWC configuration: {0}")]
    InvalidConfig(String),
    #[error("OIDC discovery failed: {0}")]
    DiscoveryFailed(String),
    #[error("invalid OAuth callback: {0}")]
    InvalidCallback(String),
    #[error("OAuth callback state mismatch")]
    StateMismatch,
    #[error("authorization denied ({0}): {1}")]
    AuthorizationDenied(String, String),
    #[error("ChatGPT OAuth grant rejected ({0})")]
    InvalidGrant(String),
    #[error(
        "ChatGPT authorization did not grant plan usage scope (`chatgpt.tokens.use.direct`); a ChatGPT Plus, Pro, or Team subscription is required"
    )]
    MissingPlanUsageScope,
    #[error("ID token verification failed: {0}")]
    InvalidIdToken(String),
    #[error("OAuth token endpoint returned a malformed response")]
    MalformedTokenResponse,
    #[error("temporary ChatGPT OAuth error: {0}")]
    Transient(String),
    #[error("failed to bind local OAuth callback server: {0}")]
    LoopbackBind(String),
    #[error("ChatGPT sign-in timed out waiting for browser callback")]
    TimedOut,
    #[error("ChatGPT sign-in was cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OidcDiscovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    revocation_endpoint: Option<String>,
}

#[derive(Default, Clone)]
pub struct ReauthHint {
    pub client_id: Option<String>,
    pub id_token_hint: Option<String>,
    pub login_hint: Option<String>,
    pub prompt_consent: bool,
}

pub struct PendingAuthorization {
    pub authorize_url: String,
    pub redirect_uri: String,
    pub state: String,
    nonce: String,
    code_verifier: String,
    expected_client_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct LoopbackCallbackParams {
    pub code: Option<String>,
    pub state: Option<String>,
    pub client_id: Option<String>,
    pub scope: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

pub struct TokenExchangeOutput {
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub expires_at_unix_secs: u64,
    pub granted_scopes: Vec<String>,
    pub claims: VerifiedIdTokenClaims,
}

pub struct TokenRefreshOutput {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub expires_at_unix_secs: u64,
    pub granted_scopes: Option<Vec<String>>,
    pub claims: Option<VerifiedIdTokenClaims>,
}

#[derive(Deserialize)]
struct RawTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    expires_in: u64,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SiwcOAuthClient {
    config: SiwcClientConfig,
    http: reqwest::Client,
}

impl SiwcOAuthClient {
    pub fn new(config: SiwcClientConfig) -> Result<Self, SiwcError> {
        let http = crate::provider::build_http_client_builder(&HttpProxyPolicy::SystemEnv)
            .map_err(|e| SiwcError::InvalidConfig(e.to_string()))?
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent(format!("merry/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| {
                SiwcError::InvalidConfig(merry_core::redact_url_userinfo_in_text(&e.to_string()))
            })?;
        Ok(Self { config, http })
    }

    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.config.issuer
    }

    pub async fn discover(&self, cancel: &CancellationToken) -> Result<OidcDiscovery, SiwcError> {
        let url = format!("{}/.well-known/openid-configuration", self.config.issuer);
        let body = self
            .get_json(&url, cancel, SiwcError::DiscoveryFailed)
            .await?;
        let mut disc: OidcDiscovery = serde_json::from_slice(&body).map_err(|_| {
            SiwcError::DiscoveryFailed("discovery document is not valid JSON".into())
        })?;
        if disc.issuer != self.config.issuer {
            return Err(SiwcError::DiscoveryFailed(
                "discovery issuer mismatch".into(),
            ));
        }
        let allow_http = is_http_loopback(&self.config.issuer);
        let ep = |l, u: &str| {
            validate_url(l, u, allow_http, true)
                .map_err(|e| SiwcError::DiscoveryFailed(e.to_string()))
        };
        disc.authorization_endpoint = ep("authorization_endpoint", &disc.authorization_endpoint)?;
        disc.token_endpoint = ep("token_endpoint", &disc.token_endpoint)?;
        disc.jwks_uri = ep("jwks_uri", &disc.jwks_uri)?;
        disc.revocation_endpoint = disc
            .revocation_endpoint
            .as_deref()
            .map(|u| ep("revocation_endpoint", u))
            .transpose()?;
        Ok(disc)
    }

    pub fn begin_authorization(
        &self,
        disc: &OidcDiscovery,
        redirect_uri: &str,
        host_id: &str,
        reauth: Option<ReauthHint>,
    ) -> Result<PendingAuthorization, SiwcError> {
        if disc.issuer != self.config.issuer {
            return Err(SiwcError::DiscoveryFailed("issuer mismatch".into()));
        }
        validate_loopback_redirect_uri(redirect_uri)?;
        if host_id.trim().is_empty() || host_id.chars().any(char::is_control) {
            return Err(SiwcError::InvalidConfig("invalid ext_agent_host_id".into()));
        }
        let (code_verifier, state, nonce) =
            (random_b64url(64)?, random_b64url(32)?, random_b64url(32)?);
        let challenge = URL_SAFE_NO_PAD
            .encode(digest::digest(&digest::SHA256, code_verifier.as_bytes()).as_ref());
        let scope = PLAN_USAGE_SCOPES.join(" ");
        let reauth = reauth.unwrap_or_default();

        let (cid, hint, expected_client_id) = match &self.config.mode {
            SiwcClientMode::Static { client_id } => {
                (client_id.as_str(), None, Some(client_id.clone()))
            }
            SiwcClientMode::Dynamic { agent_name_hint } => match reauth.client_id.as_deref() {
                Some(existing) => {
                    validate_client_id(existing)?;
                    (existing, None, Some(existing.to_owned()))
                }
                None => (
                    DYNAMIC_AGENT_CLIENT_ID,
                    Some(agent_name_hint.as_str()),
                    None,
                ),
            },
        };
        let mut params = vec![
            ("response_type", "code"),
            ("client_id", cid),
            ("redirect_uri", redirect_uri),
            ("scope", scope.as_str()),
            ("resource", self.config.resource.as_str()),
            ("state", state.as_str()),
            ("nonce", nonce.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("ext_agent_host_id", host_id),
        ];
        if let Some(h) = hint {
            params.push(("agent_name_hint", h));
        } else {
            if let Some(v) = reauth
                .id_token_hint
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                params.push(("id_token_hint", v));
            }
            if let Some(v) = reauth
                .login_hint
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                params.push(("login_hint", v));
            }
            if reauth.prompt_consent {
                params.push(("prompt", "consent"));
            }
        }
        let query = encode_form(&params).replace('+', "%20");
        let sep = if disc.authorization_endpoint.contains('?') {
            '&'
        } else {
            '?'
        };
        let authorize_url = format!("{}{sep}{query}", disc.authorization_endpoint);
        Ok(PendingAuthorization {
            authorize_url,
            redirect_uri: redirect_uri.to_owned(),
            state,
            nonce,
            code_verifier,
            expected_client_id,
        })
    }

    pub async fn exchange_code(
        &self,
        disc: &OidcDiscovery,
        pending: &PendingAuthorization,
        params: &LoopbackCallbackParams,
        cancel: &CancellationToken,
    ) -> Result<TokenExchangeOutput, SiwcError> {
        if disc.issuer != self.config.issuer {
            return Err(SiwcError::DiscoveryFailed("issuer mismatch".into()));
        }
        let (code, client_id, cb_scopes) = validate_callback(pending, params)?;
        if cb_scopes
            .as_ref()
            .is_some_and(|s| !s.iter().any(|x| x == PLAN_USAGE_SCOPE))
        {
            return Err(SiwcError::MissingPlanUsageScope);
        }
        let form = encode_form(&[
            ("grant_type", "authorization_code"),
            ("client_id", &client_id),
            ("code", &code),
            ("code_verifier", &pending.code_verifier),
            ("redirect_uri", &pending.redirect_uri),
            ("resource", &self.config.resource),
        ]);
        let raw = self
            .post_token(
                &disc.token_endpoint,
                &form,
                false,
                &[&code, &pending.code_verifier],
                cancel,
            )
            .await?;
        let refresh_token = raw.refresh_token.ok_or(SiwcError::MalformedTokenResponse)?;
        let id_token = raw.id_token.ok_or(SiwcError::MalformedTokenResponse)?;
        if refresh_token.trim().is_empty()
            || refresh_token.chars().any(char::is_control)
            || id_token.trim().is_empty()
        {
            return Err(SiwcError::MalformedTokenResponse);
        }
        let granted_scopes = match raw.scope.as_deref() {
            Some(s) => resolve_plan_scopes(s)?,
            None => cb_scopes
                .unwrap_or_else(|| PLAN_USAGE_SCOPES.iter().map(|s| (*s).to_owned()).collect()),
        };
        let jwks = self.fetch_jwks(&disc.jwks_uri, cancel).await?;
        let claims = verify_id_token(
            &id_token,
            &jwks,
            &disc.issuer,
            &client_id,
            Some(&pending.nonce),
        )?;
        let expires_at_unix_secs = current_unix_secs()?
            .checked_add(raw.expires_in)
            .ok_or(SiwcError::MalformedTokenResponse)?;
        Ok(TokenExchangeOutput {
            client_id,
            access_token: raw.access_token,
            refresh_token,
            id_token,
            expires_at_unix_secs,
            granted_scopes,
            claims,
        })
    }

    pub async fn refresh_tokens(
        &self,
        disc: &OidcDiscovery,
        client_id: &str,
        refresh_token: &str,
        expected_sub: &str,
        cancel: &CancellationToken,
    ) -> Result<TokenRefreshOutput, SiwcError> {
        if disc.issuer != self.config.issuer {
            return Err(SiwcError::DiscoveryFailed("issuer mismatch".into()));
        }
        let form = encode_form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("resource", &self.config.resource),
        ]);
        let raw = self
            .post_token(&disc.token_endpoint, &form, true, &[refresh_token], cancel)
            .await?;
        if raw
            .refresh_token
            .as_deref()
            .is_some_and(|rt| rt.trim().is_empty() || rt.chars().any(char::is_control))
        {
            return Err(SiwcError::MalformedTokenResponse);
        }
        let granted_scopes = raw.scope.as_deref().map(resolve_plan_scopes).transpose()?;
        let claims = if let Some(ref id_token) = raw.id_token {
            let jwks = self.fetch_jwks(&disc.jwks_uri, cancel).await?;
            let verified = verify_id_token(id_token, &jwks, &disc.issuer, client_id, None)?;
            if verified.subject != expected_sub {
                return Err(SiwcError::InvalidIdToken(
                    "refreshed JWT subject mismatch".into(),
                ));
            }
            Some(verified)
        } else {
            None
        };
        let expires_at_unix_secs = current_unix_secs()?
            .checked_add(raw.expires_in)
            .ok_or(SiwcError::MalformedTokenResponse)?;
        Ok(TokenRefreshOutput {
            access_token: raw.access_token,
            refresh_token: raw.refresh_token,
            id_token: raw.id_token,
            expires_at_unix_secs,
            granted_scopes,
            claims,
        })
    }

    pub async fn revoke_refresh_token(
        &self,
        disc: &OidcDiscovery,
        client_id: &str,
        refresh_token: &str,
        cancel: &CancellationToken,
    ) -> Result<(), SiwcError> {
        if disc.issuer != self.config.issuer {
            return Err(SiwcError::DiscoveryFailed("issuer mismatch".into()));
        }
        let Some(endpoint) = disc.revocation_endpoint.as_deref() else {
            return Ok(());
        };
        let form = encode_form(&[
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ]);
        for delay in [Some(250), Some(750), None] {
            let req = self
                .http
                .post(endpoint)
                .timeout(Duration::from_secs(10))
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .body(form.clone());
            match send_http(req, cancel).await {
                Ok(r) if r.status().is_success() => return Ok(()),
                Ok(r) if r.status().is_server_error() && delay.is_some() => {}
                Ok(r) => {
                    return Err(SiwcError::Transient(format!(
                        "revocation HTTP {}",
                        r.status().as_u16()
                    )));
                }
                Err((_, SiwcError::Cancelled)) => return Err(SiwcError::Cancelled),
                Err(_) if delay.is_some() => {}
                Err((_, e)) => return Err(e),
            }
            let Some(ms) = delay else {
                break;
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(SiwcError::Cancelled),
                () = tokio::time::sleep(Duration::from_millis(ms)) => {}
            }
        }
        Ok(())
    }

    async fn fetch_jwks(
        &self,
        uri: &str,
        cancel: &CancellationToken,
    ) -> Result<JwksDocument, SiwcError> {
        let body = self
            .get_json(uri, cancel, SiwcError::InvalidIdToken)
            .await?;
        serde_json::from_slice(&body)
            .map_err(|_| SiwcError::InvalidIdToken("JWKS response is not valid JSON".into()))
    }

    async fn post_token(
        &self,
        endpoint: &str,
        form: &str,
        is_refresh: bool,
        secrets: &[&str],
        cancel: &CancellationToken,
    ) -> Result<RawTokenResponse, SiwcError> {
        let build = || {
            self.http
                .post(endpoint)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .header(reqwest::header::ACCEPT, "application/json")
                .body(form.to_owned())
        };
        let resp = match send_http(build(), cancel).await {
            Ok(r) => r,
            Err((true, _)) if !is_refresh => {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(SiwcError::Cancelled),
                    () = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
                send_http(build(), cancel).await.map_err(|(_, e)| e)?
            }
            Err((_, e)) => return Err(e),
        };
        if !resp.status().is_success() {
            return Err(map_token_error(resp, cancel, is_refresh, secrets).await);
        }
        let body = read_body(resp, MAX_BODY_BYTES, cancel, SiwcError::Transient).await?;
        let raw: RawTokenResponse =
            serde_json::from_slice(&body).map_err(|_| SiwcError::MalformedTokenResponse)?;
        if raw.access_token.trim().is_empty()
            || !raw.access_token.is_ascii()
            || raw.access_token.chars().any(char::is_control)
            || reqwest::header::HeaderValue::from_str(&format!("Bearer {}", raw.access_token))
                .is_err()
            || raw.expires_in == 0
        {
            return Err(SiwcError::MalformedTokenResponse);
        }
        Ok(raw)
    }

    async fn get_json(
        &self,
        url: &str,
        cancel: &CancellationToken,
        map: fn(String) -> SiwcError,
    ) -> Result<Vec<u8>, SiwcError> {
        let resp = send_http(self.http.get(url), cancel)
            .await
            .map_err(|(_, e)| match e {
                SiwcError::Cancelled => SiwcError::Cancelled,
                other => map(other.to_string()),
            })?;
        if !resp.status().is_success() {
            return Err(map(format!("HTTP {}", resp.status().as_u16())));
        }
        read_body(resp, MAX_BODY_BYTES, cancel, map).await
    }
}

fn validate_callback(
    pending: &PendingAuthorization,
    params: &LoopbackCallbackParams,
) -> Result<(String, String, Option<Vec<String>>), SiwcError> {
    if params.state.as_deref() != Some(pending.state.as_str()) {
        return Err(SiwcError::StateMismatch);
    }
    if let Some(code) = params.error.as_deref() {
        let clean = clean_text(code, 128);
        let desc = params
            .error_description
            .as_deref()
            .map(|s| clean_text(s, 256))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "authorization was not granted".into());
        return Err(SiwcError::AuthorizationDenied(
            if clean.is_empty() {
                "access_denied".into()
            } else {
                clean
            },
            desc,
        ));
    }
    let code = params
        .code
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.chars().any(char::is_control))
        .ok_or_else(|| SiwcError::InvalidCallback("missing authorization code".into()))?
        .to_owned();
    let client_id = match pending.expected_client_id.as_deref() {
        None => {
            let issued = params.client_id.as_deref().map(str::trim).unwrap_or("");
            validate_client_id(issued)
                .map_err(|_| SiwcError::InvalidCallback("missing or invalid client_id".into()))?;
            issued.to_owned()
        }
        Some(exp) => {
            if params.client_id.as_deref().is_some_and(|ret| ret != exp) {
                return Err(SiwcError::InvalidCallback(
                    "callback client_id mismatch".into(),
                ));
            }
            exp.to_owned()
        }
    };
    let cb_scopes = params
        .scope
        .as_deref()
        .map(|s| parse_scopes(s).map_err(|_| SiwcError::InvalidCallback("invalid scope".into())))
        .transpose()?;
    Ok((code, client_id, cb_scopes))
}

fn validate_client_id(id: &str) -> Result<(), SiwcError> {
    if id.trim().is_empty()
        || id == DYNAMIC_AGENT_CLIENT_ID
        || id.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        Err(SiwcError::InvalidConfig("invalid client_id".into()))
    } else {
        Ok(())
    }
}

pub(crate) fn is_http_loopback(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|u| {
        u.scheme() == "http"
            && u.port().is_some()
            && u.host_str().and_then(|h| h.parse::<IpAddr>().ok())
                == Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
    })
}

fn validate_url(
    label: &str,
    raw: &str,
    allow_http: bool,
    allow_query: bool,
) -> Result<String, SiwcError> {
    let trimmed = raw.trim();
    let u = Url::parse(trimmed)
        .map_err(|_| SiwcError::InvalidConfig(format!("{label} is not a valid URL")))?;
    if trimmed.chars().any(char::is_control)
        || !u.username().is_empty()
        || u.password().is_some()
        || u.fragment().is_some()
        || (!allow_query && u.query().is_some())
    {
        return Err(SiwcError::InvalidConfig(format!(
            "{label} URL has disallowed components"
        )));
    }
    let ok = match u.scheme() {
        "https" => u.host_str().is_some_and(|h| !h.is_empty()),
        "http" if allow_http => is_http_loopback(trimmed),
        _ => false,
    };
    if !ok {
        return Err(SiwcError::InvalidConfig(format!(
            "{label} URL must use https://"
        )));
    }
    Ok(if allow_query {
        trimmed.to_owned()
    } else {
        trimmed.trim_end_matches('/').to_owned()
    })
}

pub(crate) fn encode_form(pairs: &[(&str, &str)]) -> String {
    let mut url = Url::parse("http://localhost").expect("static url");
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    url.query().unwrap_or_default().to_owned()
}

fn random_b64url(n: usize) -> Result<String, SiwcError> {
    let mut buf = vec![0u8; n];
    rand::fill(&mut buf).map_err(|_| SiwcError::Transient("OS RNG failed".into()))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn parse_scopes(scope: &str) -> Result<Vec<String>, SiwcError> {
    if scope.chars().any(char::is_control) {
        return Err(SiwcError::MalformedTokenResponse);
    }
    Ok(scope
        .split([' ', '+'])
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn resolve_plan_scopes(scope: &str) -> Result<Vec<String>, SiwcError> {
    let scopes = parse_scopes(scope)?;
    if scopes.iter().any(|s| s == PLAN_USAGE_SCOPE) {
        Ok(scopes)
    } else {
        Err(SiwcError::MissingPlanUsageScope)
    }
}

fn clean_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn redact_secrets(raw: &str, secrets: &[&str]) -> String {
    let mut out = merry_core::redact_url_userinfo_in_text(raw);
    for s in secrets.iter().copied().filter(|s| !s.is_empty()) {
        let enc = encode_form(&[("k", s)]);
        if let Some(v) = enc.strip_prefix("k=") {
            out = out.replace(v, "[REDACTED]");
        }
        if let Ok(j) = serde_json::to_string(s) {
            out = out.replace(&j[1..j.len() - 1], "[REDACTED]");
        }
        out = out.replace(s, "[REDACTED]");
    }
    clean_text(&out, 200)
}

async fn send_http(
    req: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, (bool, SiwcError)> {
    if cancel.is_cancelled() {
        return Err((false, SiwcError::Cancelled));
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err((false, SiwcError::Cancelled)),
        res = req.send() => res.map_err(|e| {
            let msg = if e.is_timeout() { "request timed out" }
                else if e.is_connect() { "connection failed" }
                else if e.is_redirect() { "unexpected HTTP redirect" }
                else { "HTTP transport error" };
            (e.is_connect(), SiwcError::Transient(msg.into()))
        }),
    }
}

async fn read_body(
    mut resp: reqwest::Response,
    max: usize,
    cancel: &CancellationToken,
    map: fn(String) -> SiwcError,
) -> Result<Vec<u8>, SiwcError> {
    let mut buf = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Err(SiwcError::Cancelled);
        }
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(SiwcError::Cancelled),
            next = resp.chunk() => next.map_err(|_| map("HTTP read error".into()))?,
        };
        let Some(chunk) = chunk else {
            return Ok(buf);
        };
        if buf.len().saturating_add(chunk.len()) > max {
            return Err(map(format!("response exceeded {max} bytes")));
        }
        buf.extend_from_slice(&chunk);
    }
}

async fn map_token_error(
    resp: reqwest::Response,
    cancel: &CancellationToken,
    is_refresh: bool,
    secrets: &[&str],
) -> SiwcError {
    let status = resp.status();
    if status.is_redirection() {
        return SiwcError::Transient(format!("unexpected redirect HTTP {}", status.as_u16()));
    }
    let req_id = REQUEST_ID_HEADERS.iter().find_map(|h| {
        resp.headers()
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .map(|v| clean_text(v, 64))
            .filter(|v| !v.is_empty())
    });
    let body = match read_body(resp, MAX_ERROR_BODY_BYTES, cancel, |_| {
        SiwcError::MalformedTokenResponse
    })
    .await
    {
        Ok(b) => Some(b),
        Err(SiwcError::Cancelled) => return SiwcError::Cancelled,
        Err(_) => None,
    };
    let (code, desc) = body
        .as_deref()
        .map(|b| {
            if let Ok(j) = serde_json::from_slice::<serde_json::Value>(b) {
                let c = j
                    .get("error")
                    .and_then(|v| {
                        v.as_str()
                            .or_else(|| v.get("code").and_then(|c| c.as_str()))
                    })
                    .map(|s| clean_text(s, 64))
                    .filter(|s| !s.is_empty());
                let d = j
                    .get("error_description")
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        j.get("error")
                            .and_then(|v| v.get("message"))
                            .and_then(|m| m.as_str())
                    })
                    .or_else(|| j.get("message").and_then(|v| v.as_str()))
                    .map(|s| redact_secrets(s, secrets))
                    .filter(|s| !s.is_empty());
                (c, d)
            } else {
                (
                    None,
                    std::str::from_utf8(b)
                        .ok()
                        .map(|s| redact_secrets(s, secrets))
                        .filter(|s| !s.is_empty()),
                )
            }
        })
        .unwrap_or((None, None));
    let clean_desc = desc.or_else(|| req_id.as_ref().map(|id| format!("request_id {id}")));
    if matches!(status, StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED)
        && let Some(code) = code
    {
        if (is_refresh && TERMINAL_REFRESH_CODES.contains(&code.as_str()))
            || (!is_refresh && code == "invalid_grant")
        {
            let detail = if !is_refresh
                && clean_desc
                    .as_deref()
                    .is_none_or(|d| d.is_empty() || d.starts_with("request_id "))
            {
                let hint = "ChatGPT plan usage requires an eligible Plus/Pro/Team subscription, or the sign-in code expired — retry sign-in if eligible";
                Some(clean_desc.map_or_else(|| hint.to_owned(), |id| format!("{id}; {hint}")))
            } else {
                clean_desc
            };
            let msg = detail.map_or(code.clone(), |d| format!("{code}: {d}"));
            return SiwcError::InvalidGrant(msg);
        }
        let detail = clean_desc.map_or_else(
            || format!("{code}, HTTP {}", status.as_u16()),
            |d| format!("{code}: {d}, HTTP {}", status.as_u16()),
        );
        return SiwcError::Transient(format!("OAuth token endpoint rejected request ({detail})"));
    }
    let suffix = clean_desc.map(|d| format!(" ({d})")).unwrap_or_default();
    SiwcError::Transient(format!(
        "OAuth token endpoint returned HTTP {}{suffix}",
        status.as_u16()
    ))
}

#[cfg(test)]
mod tests;
