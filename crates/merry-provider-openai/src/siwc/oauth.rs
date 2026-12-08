//! SIWC OAuth 2.0 / OIDC HTTP client (discovery, PKCE S256 authorization,
//! authorization-code exchange, rotating refresh, and RFC 7009 revocation).

pub use super::codec::{parse_manual_callback_url, rfc3986_encode};
use super::{
    DYNAMIC_AGENT_CLIENT_ID, PLAN_USAGE_SCOPE, PLAN_USAGE_SCOPES, SiwcClientConfig, SiwcClientMode,
    SiwcError,
    codec::{
        SendFormError, encode_form_pairs, map_token_http_error, parse_scope_list, random_base64url,
        read_bounded_bytes, resolve_granted_scopes, sanitize_diagnostic_text, send_cancellable,
        send_token_form, sleep_cancellable, validate_access_token, validate_loopback_redirect_uri,
        validate_opaque_secret_token,
    },
    id_token::{JwksDocument, VerifiedIdTokenClaims, current_unix_secs, verify_id_token},
    validate_discovery_endpoint_url, validate_registered_client_id,
};
use aws_lc_rs::digest;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};
use tokio_util::sync::CancellationToken;

const MAX_DISCOVERY_BODY_BYTES: usize = 256 * 1024;
const MAX_JWKS_BODY_BYTES: usize = 256 * 1024;
const MAX_TOKEN_SUCCESS_BODY_BYTES: usize = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const REVOCATION_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
struct OidcDiscoveryWire {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    revocation_endpoint: Option<String>,
}

/// Validated OIDC discovery metadata for SIWC endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OidcDiscovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    revocation_endpoint: Option<String>,
}

impl OidcDiscovery {
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    #[must_use]
    pub fn authorization_endpoint(&self) -> &str {
        &self.authorization_endpoint
    }

    #[must_use]
    pub fn token_endpoint(&self) -> &str {
        &self.token_endpoint
    }

    #[must_use]
    pub fn jwks_uri(&self) -> &str {
        &self.jwks_uri
    }

    #[must_use]
    pub fn revocation_endpoint(&self) -> Option<&str> {
        self.revocation_endpoint.as_deref()
    }
}

/// Optional re-authorization hints passed to [`SiwcOAuthClient::begin_authorization`].
#[derive(Clone, Default)]
pub struct ReauthHint {
    pub client_id: Option<String>,
    pub id_token_hint: Option<String>,
    pub login_hint: Option<String>,
    pub prompt_consent: bool,
}

impl fmt::Debug for ReauthHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReauthHint")
            .field("client_id", &self.client_id)
            .field(
                "id_token_hint",
                &self.id_token_hint.as_ref().map(|_| "<redacted>"),
            )
            .field("login_hint", &self.login_hint)
            .field("prompt_consent", &self.prompt_consent)
            .finish()
    }
}

/// Ephemeral PKCE / OIDC authorization state for a single interactive sign-in.
#[derive(Clone)]
pub struct PendingAuthorization {
    authorize_url: String,
    redirect_uri: String,
    state: String,
    nonce: String,
    code_verifier: String,
    expected_client_id: Option<String>,
}

impl PendingAuthorization {
    /// Returns the full browser authorization URL.
    #[must_use]
    pub fn authorize_url(&self) -> &str {
        &self.authorize_url
    }

    /// Returns the exact loopback `redirect_uri` bound for this attempt.
    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Returns the opaque anti-CSRF `state` token.
    #[must_use]
    pub fn state(&self) -> &str {
        &self.state
    }
}

impl fmt::Debug for PendingAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingAuthorization")
            .field("authorize_url", &"<redacted>")
            .field("redirect_uri", &self.redirect_uri)
            .field("state", &"<redacted>")
            .field("nonce", &"<redacted>")
            .field("code_verifier", &"<redacted>")
            .field("expected_client_id", &self.expected_client_id)
            .finish()
    }
}

/// Raw query parameters extracted from a loopback or manually pasted callback.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LoopbackCallbackParams {
    pub code: Option<String>,
    pub state: Option<String>,
    pub client_id: Option<String>,
    pub scope: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

impl fmt::Debug for LoopbackCallbackParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoopbackCallbackParams")
            .field("code", &self.code.as_ref().map(|_| "<redacted>"))
            .field("state", &self.state.as_ref().map(|_| "<redacted>"))
            .field("client_id", &self.client_id)
            .field("scope", &self.scope)
            .field("error", &self.error)
            .field("error_description", &self.error_description)
            .finish()
    }
}

/// Callback parameters verified against [`PendingAuthorization`].
#[derive(Clone)]
pub struct ValidatedCallback {
    code: String,
    client_id: String,
    callback_scopes: Option<Vec<String>>,
}

impl ValidatedCallback {
    /// Returns the issued or validated OAuth `client_id`.
    #[must_use]
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Returns the scopes echoed by the authorization callback, when present.
    #[must_use]
    pub fn callback_scopes(&self) -> Option<&[String]> {
        self.callback_scopes.as_deref()
    }
}

impl fmt::Debug for ValidatedCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedCallback")
            .field("code", &"<redacted>")
            .field("client_id", &self.client_id)
            .field("callback_scopes", &self.callback_scopes)
            .finish()
    }
}

/// Verified tokens and OIDC claims returned by [`SiwcOAuthClient::exchange_code`].
#[derive(Clone)]
pub struct TokenExchangeOutput {
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub expires_at_unix_secs: u64,
    pub granted_scopes: Vec<String>,
    pub claims: VerifiedIdTokenClaims,
}

impl TokenExchangeOutput {
    /// Returns `true` when the granted scope set authorizes direct ChatGPT plan usage.
    #[must_use]
    pub fn has_plan_usage_scope(&self) -> bool {
        self.granted_scopes
            .iter()
            .any(|scope| scope == PLAN_USAGE_SCOPE)
    }
}

impl fmt::Debug for TokenExchangeOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenExchangeOutput")
            .field("client_id", &self.client_id)
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("id_token", &"<redacted>")
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .field("granted_scopes", &self.granted_scopes)
            .field("claims", &self.claims)
            .finish()
    }
}

/// Rotated tokens returned by [`SiwcOAuthClient::refresh_tokens`].
#[derive(Clone)]
pub struct TokenRefreshOutput {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub expires_at_unix_secs: u64,
    pub granted_scopes: Option<Vec<String>>,
    pub claims: Option<VerifiedIdTokenClaims>,
}

impl fmt::Debug for TokenRefreshOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenRefreshOutput")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("id_token", &self.id_token.as_ref().map(|_| "<redacted>"))
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .field("granted_scopes", &self.granted_scopes)
            .field("claims", &self.claims)
            .finish()
    }
}

/// HTTP client implementing the official SIWC OAuth / OIDC protocol.
#[derive(Debug, Clone)]
pub struct SiwcOAuthClient {
    config: SiwcClientConfig,
    http: reqwest::Client,
}

impl SiwcOAuthClient {
    /// Builds a dedicated non-redirecting OAuth HTTP client honoring
    /// [`SiwcClientConfig::proxy_policy`].
    pub fn new(config: SiwcClientConfig) -> Result<Self, SiwcError> {
        let builder =
            crate::provider::build_http_client_builder(config.proxy_policy()).map_err(|error| {
                SiwcError::InvalidConfig {
                    reason: error.to_string(),
                }
            })?;
        let http = builder
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .user_agent(format!("merry/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| SiwcError::InvalidConfig {
                reason: format!(
                    "failed to build SIWC HTTP client: {}",
                    merry_core::redact_url_userinfo_in_text(&error.to_string())
                ),
            })?;
        Ok(Self { config, http })
    }

    /// Returns the validated client configuration.
    #[must_use]
    pub fn config(&self) -> &SiwcClientConfig {
        &self.config
    }

    /// Fetches and validates `{issuer}/.well-known/openid-configuration`.
    pub async fn discover(&self, cancel: &CancellationToken) -> Result<OidcDiscovery, SiwcError> {
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.config.issuer().trim_end_matches('/')
        );
        let response = send_cancellable(self.http.get(&url), cancel, |msg| {
            SiwcError::DiscoveryFailed { reason: msg }
        })
        .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(SiwcError::DiscoveryFailed {
                reason: format!("HTTP {}", status.as_u16()),
            });
        }
        let body = read_bounded_bytes(response, MAX_DISCOVERY_BODY_BYTES, cancel, |msg| {
            SiwcError::DiscoveryFailed { reason: msg }
        })
        .await?;
        let raw: OidcDiscoveryWire =
            serde_json::from_slice(&body).map_err(|_| SiwcError::DiscoveryFailed {
                reason: "discovery document is not valid JSON".to_owned(),
            })?;
        if raw.issuer != self.config.issuer() {
            return Err(SiwcError::DiscoveryFailed {
                reason: "discovery issuer does not match configured issuer".to_owned(),
            });
        }
        let allow_http = self.config.allows_http_loopback();
        let authorization_endpoint = validate_discovery_endpoint_url(
            "authorization_endpoint",
            &raw.authorization_endpoint,
            allow_http,
        )?;
        let token_endpoint =
            validate_discovery_endpoint_url("token_endpoint", &raw.token_endpoint, allow_http)?;
        let jwks_uri = validate_discovery_endpoint_url("jwks_uri", &raw.jwks_uri, allow_http)?;
        let revocation_endpoint = raw
            .revocation_endpoint
            .as_deref()
            .map(|endpoint| {
                validate_discovery_endpoint_url("revocation_endpoint", endpoint, allow_http)
            })
            .transpose()?;

        Ok(OidcDiscovery {
            issuer: raw.issuer,
            authorization_endpoint,
            token_endpoint,
            jwks_uri,
            revocation_endpoint,
        })
    }

    fn ensure_discovery_matches_issuer(&self, discovery: &OidcDiscovery) -> Result<(), SiwcError> {
        if discovery.issuer != self.config.issuer() {
            return Err(SiwcError::DiscoveryFailed {
                reason: "discovery metadata issuer does not match client issuer".to_owned(),
            });
        }
        Ok(())
    }

    /// Generates PKCE S256 verifier/challenge, `state`, `nonce`, and the full
    /// browser authorization URL.
    pub fn begin_authorization(
        &self,
        discovery: &OidcDiscovery,
        redirect_uri: &str,
        host_id: &str,
        reauth: Option<ReauthHint>,
    ) -> Result<PendingAuthorization, SiwcError> {
        self.ensure_discovery_matches_issuer(discovery)?;
        validate_loopback_redirect_uri(redirect_uri)?;
        if host_id.trim().is_empty() || host_id.chars().any(char::is_control) {
            return Err(SiwcError::InvalidConfig {
                reason: "ext_agent_host_id must be non-empty without control characters".to_owned(),
            });
        }

        let code_verifier = random_base64url(64)?;
        let state = random_base64url(32)?;
        let nonce = random_base64url(32)?;
        let challenge_digest = digest::digest(&digest::SHA256, code_verifier.as_bytes());
        let code_challenge = URL_SAFE_NO_PAD.encode(challenge_digest.as_ref());

        let scope = PLAN_USAGE_SCOPES.join(" ");
        let reauth = reauth.unwrap_or_default();

        let (client_id, agent_name_hint, expected_client_id) = match self.config.mode() {
            SiwcClientMode::Static { client_id } => {
                (client_id.as_str(), None, Some(client_id.clone()))
            }
            SiwcClientMode::Dynamic { agent_name_hint } => match reauth.client_id.as_deref() {
                Some(existing) => {
                    validate_registered_client_id(existing)?;
                    (existing, None, Some(existing.to_owned()))
                }
                None => (
                    DYNAMIC_AGENT_CLIENT_ID,
                    Some(agent_name_hint.as_str()),
                    None,
                ),
            },
        };

        let mut params: Vec<(&str, &str)> = vec![
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("scope", &scope),
            ("resource", self.config.resource()),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge", &code_challenge),
            ("code_challenge_method", "S256"),
            ("ext_agent_host_id", host_id),
        ];
        if let Some(hint) = agent_name_hint {
            params.push(("agent_name_hint", hint));
        } else {
            if let Some(id_token_hint) = reauth.id_token_hint.as_deref()
                && !id_token_hint.trim().is_empty()
            {
                params.push(("id_token_hint", id_token_hint));
            }
            if let Some(login_hint) = reauth.login_hint.as_deref()
                && !login_hint.trim().is_empty()
            {
                params.push(("login_hint", login_hint));
            }
            if reauth.prompt_consent {
                params.push(("prompt", "consent"));
            }
        }

        let query = encode_form_pairs(&params);
        let separator = if discovery.authorization_endpoint.contains('?') {
            '&'
        } else {
            '?'
        };
        let authorize_url = format!("{}{separator}{query}", discovery.authorization_endpoint);

        Ok(PendingAuthorization {
            authorize_url,
            redirect_uri: redirect_uri.to_owned(),
            state,
            nonce,
            code_verifier,
            expected_client_id,
        })
    }

    /// Validates callback parameters against [`PendingAuthorization`], checking
    /// `state` strictly before inspecting `error` or `code`.
    pub fn validate_callback(
        &self,
        pending: &PendingAuthorization,
        params: &LoopbackCallbackParams,
    ) -> Result<ValidatedCallback, SiwcError> {
        // Step 1: Verify `state` strictly before inspecting `error` or `code`.
        if params.state.as_deref() != Some(pending.state.as_str()) {
            return Err(SiwcError::StateMismatch);
        }

        // Step 2: Check for OAuth authorization error.
        if let Some(code) = params.error.as_deref() {
            let clean_code = sanitize_diagnostic_text(code, 128);
            let description = params
                .error_description
                .as_deref()
                .map(|text| sanitize_diagnostic_text(text, 256))
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "authorization was not granted".to_owned());
            return Err(SiwcError::AuthorizationDenied {
                code: if clean_code.is_empty() {
                    "access_denied".to_owned()
                } else {
                    clean_code
                },
                description,
            });
        }

        // Step 3: Validate authorization code.
        let code = params
            .code
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
            .ok_or_else(|| SiwcError::InvalidCallback {
                reason: "callback is missing a valid authorization code".to_owned(),
            })?;

        // Step 4: Validate dynamic or expected client_id.
        let client_id = match pending.expected_client_id.as_deref() {
            None => {
                let issued = params
                    .client_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| {
                        !value.is_empty()
                            && !value
                                .chars()
                                .any(|ch| ch.is_control() || ch.is_whitespace())
                    })
                    .ok_or_else(|| SiwcError::InvalidCallback {
                        reason: "dynamic registration callback is missing issued client_id"
                            .to_owned(),
                    })?;
                if issued == DYNAMIC_AGENT_CLIENT_ID {
                    return Err(SiwcError::InvalidCallback {
                        reason: "callback client_id must not equal dynamic_agent_client".to_owned(),
                    });
                }
                issued.to_owned()
            }
            Some(expected) => {
                if let Some(returned) = params.client_id.as_deref()
                    && returned != expected
                {
                    return Err(SiwcError::InvalidCallback {
                        reason: "callback client_id does not match expected client_id".to_owned(),
                    });
                }
                expected.to_owned()
            }
        };

        let callback_scopes = params
            .scope
            .as_deref()
            .map(|raw| {
                parse_scope_list(raw).map_err(|_| SiwcError::InvalidCallback {
                    reason: "callback `scope` parameter contains invalid characters".to_owned(),
                })
            })
            .transpose()?;

        Ok(ValidatedCallback {
            code: code.to_owned(),
            client_id,
            callback_scopes,
        })
    }

    /// Exchanges a validated authorization code for tokens and immediately
    /// verifies the returned `id_token` via RS256 JWKS before returning.
    ///
    /// Identity sign-in succeeds even when ChatGPT plan usage scope
    /// (`chatgpt.tokens.use.direct`) was not granted; callers inspect
    /// [`TokenExchangeOutput::has_plan_usage_scope`] before enabling inference.
    pub async fn exchange_code(
        &self,
        discovery: &OidcDiscovery,
        pending: &PendingAuthorization,
        callback: &ValidatedCallback,
        cancel: &CancellationToken,
    ) -> Result<TokenExchangeOutput, SiwcError> {
        self.ensure_discovery_matches_issuer(discovery)?;
        let include_resource = callback.callback_scopes.as_deref().is_none_or(|scopes| {
            scopes
                .iter()
                .any(|scope| scope == PLAN_USAGE_SCOPE || scope == "resource.invoke")
        });
        let mut pairs: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("client_id", &callback.client_id),
            ("code", &callback.code),
            ("code_verifier", &pending.code_verifier),
            ("redirect_uri", &pending.redirect_uri),
        ];
        if include_resource {
            pairs.push(("resource", self.config.resource()));
        }
        let form = encode_form_pairs(&pairs);

        // One-time `code`: retry at most once ONLY on pre-send `is_connect()` error.
        let response =
            match send_token_form(&self.http, &discovery.token_endpoint, &form, cancel).await {
                Ok(resp) => resp,
                Err(SendFormError::Connect) => {
                    sleep_cancellable(Duration::from_millis(250), cancel).await?;
                    send_token_form(&self.http, &discovery.token_endpoint, &form, cancel)
                        .await
                        .map_err(SendFormError::into_siwc_error)?
                }
                Err(other) => return Err(other.into_siwc_error()),
            };

        let status = response.status();
        if !status.is_success() {
            let mut err = map_token_http_error(status, response, cancel, false).await;
            if let SiwcError::InvalidGrant {
                ref mut description,
                ..
            } = err
            {
                let hint = if include_resource {
                    "ChatGPT plan usage requires an eligible Plus/Pro/Team subscription, or the sign-in code expired — retry sign-in if eligible"
                } else {
                    "the sign-in code expired or was already used — please retry sign-in"
                };
                *description = Some(match description.take() {
                    Some(existing) => format!("{existing}; {hint}"),
                    None => hint.to_owned(),
                });
            }
            return Err(err);
        }

        let body = read_bounded_bytes(response, MAX_TOKEN_SUCCESS_BODY_BYTES, cancel, |msg| {
            SiwcError::Transient { message: msg }
        })
        .await?;
        let parsed: RawTokenExchangeResponse =
            serde_json::from_slice(&body).map_err(|_| SiwcError::MalformedTokenResponse)?;

        validate_access_token(&parsed.access_token)?;
        validate_opaque_secret_token(&parsed.refresh_token)?;
        if parsed.id_token.trim().is_empty() || parsed.expires_in == 0 {
            return Err(SiwcError::MalformedTokenResponse);
        }

        let granted_scopes = match parsed.scope.as_deref() {
            Some(scope_str) => parse_scope_list(scope_str)?,
            None => callback.callback_scopes.clone().unwrap_or_else(|| {
                PLAN_USAGE_SCOPES
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect()
            }),
        };
        let jwks = self.fetch_jwks(&discovery.jwks_uri, cancel).await?;
        let claims = verify_id_token(
            &parsed.id_token,
            &jwks,
            &discovery.issuer,
            &callback.client_id,
            Some(&pending.nonce),
        )?;

        let expires_at_unix_secs = current_unix_secs()?
            .checked_add(parsed.expires_in)
            .ok_or(SiwcError::MalformedTokenResponse)?;
        Ok(TokenExchangeOutput {
            client_id: callback.client_id.clone(),
            access_token: parsed.access_token,
            refresh_token: parsed.refresh_token,
            id_token: parsed.id_token,
            expires_at_unix_secs,
            granted_scopes,
            claims,
        })
    }

    /// Refreshes tokens using a rotating `refresh_token` (strictly omitting `scope`).
    ///
    /// When the IdP returns a refreshed `id_token`, verifies RS256 JWKS claims
    /// and enforces OIDC Core §12.2 subject (`sub`) invariance against
    /// `expected_subject`.
    pub async fn refresh_tokens(
        &self,
        discovery: &OidcDiscovery,
        client_id: &str,
        refresh_token: &str,
        expected_subject: &str,
        cancel: &CancellationToken,
    ) -> Result<TokenRefreshOutput, SiwcError> {
        self.ensure_discovery_matches_issuer(discovery)?;
        let form = encode_form_pairs(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("resource", self.config.resource()),
        ]);

        let response = send_token_form(&self.http, &discovery.token_endpoint, &form, cancel)
            .await
            .map_err(SendFormError::into_siwc_error)?;

        let status = response.status();
        if !status.is_success() {
            return Err(map_token_http_error(status, response, cancel, true).await);
        }

        let body = read_bounded_bytes(response, MAX_TOKEN_SUCCESS_BODY_BYTES, cancel, |msg| {
            SiwcError::Transient { message: msg }
        })
        .await?;
        let parsed: RawTokenRefreshResponse =
            serde_json::from_slice(&body).map_err(|_| SiwcError::MalformedTokenResponse)?;

        validate_access_token(&parsed.access_token)?;
        if parsed.expires_in == 0 {
            return Err(SiwcError::MalformedTokenResponse);
        }
        if let Some(ref next_refresh) = parsed.refresh_token {
            validate_opaque_secret_token(next_refresh)?;
        }

        let granted_scopes = parsed
            .scope
            .as_deref()
            .map(resolve_granted_scopes)
            .transpose()?;

        let claims = if let Some(ref id_token) = parsed.id_token {
            let jwks = self.fetch_jwks(&discovery.jwks_uri, cancel).await?;
            let verified = verify_id_token(id_token, &jwks, &discovery.issuer, client_id, None)?;
            if verified.subject != expected_subject {
                return Err(SiwcError::InvalidIdToken {
                    reason: "refreshed JWT subject (`sub`) does not match existing registration"
                        .to_owned(),
                });
            }
            Some(verified)
        } else {
            None
        };

        let expires_at_unix_secs = current_unix_secs()?
            .checked_add(parsed.expires_in)
            .ok_or(SiwcError::MalformedTokenResponse)?;
        Ok(TokenRefreshOutput {
            access_token: parsed.access_token,
            refresh_token: parsed.refresh_token,
            id_token: parsed.id_token,
            expires_at_unix_secs,
            granted_scopes,
            claims,
        })
    }

    /// Best-effort RFC 7009 refresh token revocation with a 10s timeout per
    /// request and bounded retries (250ms, 750ms) on network or 5xx failures.
    pub async fn revoke_refresh_token(
        &self,
        discovery: &OidcDiscovery,
        client_id: &str,
        refresh_token: &str,
        cancel: &CancellationToken,
    ) -> Result<(), SiwcError> {
        self.ensure_discovery_matches_issuer(discovery)?;
        let Some(endpoint) = discovery.revocation_endpoint.as_deref() else {
            return Ok(());
        };
        let form = encode_form_pairs(&[
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ]);
        let backoffs = [Duration::from_millis(250), Duration::from_millis(750)];
        let mut attempt = 0usize;
        loop {
            let request = self
                .http
                .post(endpoint)
                .timeout(REVOCATION_TIMEOUT)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .body(form.clone());
            match send_cancellable(request, cancel, |message| SiwcError::Transient { message })
                .await
            {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        return Ok(());
                    }
                    if status.is_server_error() && attempt < backoffs.len() {
                        sleep_cancellable(backoffs[attempt], cancel).await?;
                        attempt += 1;
                        continue;
                    }
                    return Err(SiwcError::Transient {
                        message: format!("token revocation returned HTTP {}", status.as_u16()),
                    });
                }
                Err(SiwcError::Cancelled) => return Err(SiwcError::Cancelled),
                Err(error) => {
                    if attempt < backoffs.len() {
                        sleep_cancellable(backoffs[attempt], cancel).await?;
                        attempt += 1;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    async fn fetch_jwks(
        &self,
        jwks_uri: &str,
        cancel: &CancellationToken,
    ) -> Result<JwksDocument, SiwcError> {
        let response = send_cancellable(self.http.get(jwks_uri), cancel, |reason| {
            SiwcError::InvalidIdToken { reason }
        })
        .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(SiwcError::InvalidIdToken {
                reason: format!("JWKS endpoint returned HTTP {}", status.as_u16()),
            });
        }
        let body = read_bounded_bytes(response, MAX_JWKS_BODY_BYTES, cancel, |reason| {
            SiwcError::InvalidIdToken { reason }
        })
        .await?;
        serde_json::from_slice(&body).map_err(|_| SiwcError::InvalidIdToken {
            reason: "JWKS response is not valid JSON".to_owned(),
        })
    }
}

#[derive(Deserialize)]
struct RawTokenExchangeResponse {
    access_token: String,
    refresh_token: String,
    id_token: String,
    expires_in: u64,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
struct RawTokenRefreshResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    expires_in: u64,
    #[serde(default)]
    scope: Option<String>,
}
