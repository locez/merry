//! Pure RFC 3986 form encoding, callback query parsing, token validation, and
//! bounded HTTP response body helpers for [`super::oauth`].

use super::{PLAN_USAGE_SCOPE, SiwcError, oauth::LoopbackCallbackParams};
use aws_lc_rs::rand;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use serde::Deserialize;
use std::{net::Ipv4Addr, time::Duration};
use tokio_util::sync::CancellationToken;

const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const TERMINAL_REFRESH_ERROR_CODES: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// Parses a manually pasted loopback callback URL (e.g. from `--no-browser` or
/// TUI SSH paste) after verifying its origin, port, and path match
/// `expected_redirect_uri`.
pub fn parse_manual_callback_url(
    input: &str,
    expected_redirect_uri: &str,
) -> Result<LoopbackCallbackParams, SiwcError> {
    let expected = validate_loopback_redirect_uri(expected_redirect_uri)?;
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(SiwcError::InvalidCallback {
            reason: "callback URL must not be empty or contain control characters".to_owned(),
        });
    }
    let parsed = Url::parse(trimmed).map_err(|_| SiwcError::InvalidCallback {
        reason: "pasted value is not a valid callback URL".to_owned(),
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err(SiwcError::InvalidCallback {
            reason: "callback URL must not contain userinfo or fragment".to_owned(),
        });
    }
    if parsed.scheme() != expected.scheme()
        || parsed.host_str() != expected.host_str()
        || parsed.port() != expected.port()
        || parsed.path() != expected.path()
    {
        return Err(SiwcError::InvalidCallback {
            reason: "callback URL origin, port, or path does not match the active sign-in session"
                .to_owned(),
        });
    }
    let query = parsed.query().unwrap_or("");
    parse_callback_query(query)
}

/// Strictly percent-encodes a string according to RFC 3986 unreserved characters
/// (`ALPHA / DIGIT / "-" / "." / "_" / "~"`), encoding spaces as `%20` (never `+`).
#[must_use]
pub fn rfc3986_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

pub(super) fn encode_form_pairs(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (index, (key, value)) in pairs.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        out.push_str(&rfc3986_encode(key));
        out.push('=');
        out.push_str(&rfc3986_encode(value));
    }
    out
}

pub(super) fn parse_callback_query(query: &str) -> Result<LoopbackCallbackParams, SiwcError> {
    let mut params = LoopbackCallbackParams::default();
    if query.is_empty() {
        return Ok(params);
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode_query_component(raw_key, true)?;
        let plus_as_space = !matches!(key.as_str(), "code" | "state" | "client_id");
        let value = percent_decode_query_component(raw_value, plus_as_space)?;
        match key.as_str() {
            "code" => assign_once(&mut params.code, value, "code")?,
            "state" => assign_once(&mut params.state, value, "state")?,
            "client_id" => assign_once(&mut params.client_id, value, "client_id")?,
            "scope" => assign_once(&mut params.scope, value, "scope")?,
            "error" => assign_once(&mut params.error, value, "error")?,
            "error_description" => {
                assign_once(&mut params.error_description, value, "error_description")?;
            }
            _ => {}
        }
    }
    Ok(params)
}

fn assign_once(slot: &mut Option<String>, value: String, key: &str) -> Result<(), SiwcError> {
    if slot.is_some() {
        return Err(SiwcError::InvalidCallback {
            reason: format!("duplicate `{key}` query parameter in callback"),
        });
    }
    *slot = Some(value);
    Ok(())
}

fn percent_decode_query_component(input: &str, plus_as_space: bool) -> Result<String, SiwcError> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                decoded.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(SiwcError::InvalidCallback {
                        reason: "truncated percent-encoding in callback query".to_owned(),
                    });
                }
                let hi = hex_nibble(bytes[i + 1])?;
                let lo = hex_nibble(bytes[i + 2])?;
                decoded.push((hi << 4) | lo);
                i += 3;
            }
            byte => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(|_| SiwcError::InvalidCallback {
        reason: "callback query parameter is not valid UTF-8".to_owned(),
    })
}

fn hex_nibble(byte: u8) -> Result<u8, SiwcError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(SiwcError::InvalidCallback {
            reason: "invalid hex digit in callback percent-encoding".to_owned(),
        }),
    }
}

pub(super) fn validate_loopback_redirect_uri(redirect_uri: &str) -> Result<Url, SiwcError> {
    let parsed = Url::parse(redirect_uri).map_err(|_| SiwcError::InvalidConfig {
        reason: "redirect_uri is not a valid URL".to_owned(),
    })?;
    let is_loopback = parsed.scheme() == "http"
        && parsed
            .host_str()
            .and_then(|host| host.parse::<std::net::IpAddr>().ok())
            == Some(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST))
        && parsed.port().is_some()
        && parsed.path() == "/auth/callback"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none();
    if !is_loopback {
        return Err(SiwcError::InvalidConfig {
            reason: "redirect_uri must be http://127.0.0.1:<port>/auth/callback".to_owned(),
        });
    }
    Ok(parsed)
}

pub(super) fn random_base64url(num_bytes: usize) -> Result<String, SiwcError> {
    let mut buf = vec![0u8; num_bytes];
    rand::fill(&mut buf).map_err(|_| SiwcError::Transient {
        message: "OS cryptographic RNG failed".to_owned(),
    })?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

pub(super) fn validate_access_token(token: &str) -> Result<(), SiwcError> {
    if token.trim().is_empty()
        || !token.is_ascii()
        || token.chars().any(char::is_control)
        || reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).is_err()
    {
        return Err(SiwcError::MalformedTokenResponse);
    }
    Ok(())
}

pub(super) fn validate_opaque_secret_token(token: &str) -> Result<(), SiwcError> {
    if token.trim().is_empty() || token.chars().any(char::is_control) {
        return Err(SiwcError::MalformedTokenResponse);
    }
    Ok(())
}

pub(super) fn parse_scope_list(scope: &str) -> Result<Vec<String>, SiwcError> {
    if scope.chars().any(char::is_control) {
        return Err(SiwcError::MalformedTokenResponse);
    }
    Ok(scope
        .split([' ', '+'])
        .filter(|part| !part.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

pub(super) fn resolve_granted_scopes(scope: &str) -> Result<Vec<String>, SiwcError> {
    let scopes = parse_scope_list(scope)?;
    if !scopes.iter().any(|item| item == PLAN_USAGE_SCOPE) {
        return Err(SiwcError::MissingPlanUsageScope);
    }
    Ok(scopes)
}

pub(super) fn sanitize_diagnostic_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|ch| !ch.is_control())
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[derive(Deserialize)]
struct RawOAuthErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

fn sanitize_oauth_error_description(raw: &str) -> Option<String> {
    let cleaned = sanitize_diagnostic_text(&merry_core::redact_url_userinfo_in_text(raw), 160);
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    let looks_sensitive = cleaned.contains("eyJ")
        || lower.contains("bearer ")
        || lower.contains("refresh_token=")
        || lower.contains("access_token=")
        || lower.contains("code_verifier=");
    if looks_sensitive {
        return None;
    }
    Some(cleaned)
}

pub(super) enum SendFormError {
    Cancelled,
    Connect,
    Transport(String),
}

impl SendFormError {
    pub(super) fn into_siwc_error(self) -> SiwcError {
        match self {
            Self::Cancelled => SiwcError::Cancelled,
            Self::Connect => SiwcError::Transient {
                message: "failed to connect to OAuth token endpoint".to_owned(),
            },
            Self::Transport(message) => SiwcError::Transient { message },
        }
    }
}

pub(super) async fn send_token_form(
    http: &reqwest::Client,
    endpoint: &str,
    form_body: &str,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, SendFormError> {
    if cancel.is_cancelled() {
        return Err(SendFormError::Cancelled);
    }
    let future = http
        .post(endpoint)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .header(reqwest::header::ACCEPT, "application/json")
        .body(form_body.to_owned())
        .send();
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(SendFormError::Cancelled),
        result = future => result.map_err(|error| {
            if error.is_connect() {
                SendFormError::Connect
            } else {
                SendFormError::Transport(sanitize_reqwest_error(&error))
            }
        }),
    }
}

pub(super) async fn map_token_http_error(
    status: reqwest::StatusCode,
    response: reqwest::Response,
    cancel: &CancellationToken,
    classify_terminal_refresh: bool,
) -> SiwcError {
    if status.is_redirection() {
        return SiwcError::Transient {
            message: format!(
                "OAuth token endpoint returned unexpected redirect HTTP {}",
                status.as_u16()
            ),
        };
    }

    let request_id = response
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .map(|value| sanitize_diagnostic_text(value, 64))
        .filter(|value| !value.is_empty());

    // Read at most 8 KiB + 1 byte; drop the entire body if > 8 KiB (never truncate).
    let maybe_body = read_error_body_or_drop(response, cancel).await;
    if let Err(SiwcError::Cancelled) = maybe_body {
        return SiwcError::Cancelled;
    }
    let body_opt = maybe_body.ok().flatten();

    if (status == reqwest::StatusCode::BAD_REQUEST || status == reqwest::StatusCode::UNAUTHORIZED)
        && let Some(body) = body_opt
        && let Ok(parsed) = serde_json::from_slice::<RawOAuthErrorBody>(&body)
        && let Some(code) = parsed.error.as_deref()
    {
        let clean_code = sanitize_diagnostic_text(code, 64);
        let clean_description = parsed
            .error_description
            .as_deref()
            .and_then(sanitize_oauth_error_description)
            .or_else(|| request_id.as_ref().map(|id| format!("request_id {id}")));
        if classify_terminal_refresh && TERMINAL_REFRESH_ERROR_CODES.contains(&clean_code.as_str())
        {
            return SiwcError::InvalidGrant {
                code: clean_code,
                description: clean_description,
            };
        }
        if !classify_terminal_refresh && clean_code == "invalid_grant" {
            return SiwcError::InvalidGrant {
                code: clean_code,
                description: clean_description,
            };
        }
        if !clean_code.is_empty() {
            let detail = match clean_description {
                Some(desc) => format!("{clean_code}: {desc}, HTTP {}", status.as_u16()),
                None => format!("{clean_code}, HTTP {}", status.as_u16()),
            };
            return SiwcError::Transient {
                message: format!("OAuth token endpoint rejected request ({detail})"),
            };
        }
    }

    let suffix = request_id
        .map(|id| format!(" (request_id {id})"))
        .unwrap_or_default();
    SiwcError::Transient {
        message: format!(
            "OAuth token endpoint returned HTTP {}{suffix}",
            status.as_u16()
        ),
    }
}

async fn read_error_body_or_drop(
    mut response: reqwest::Response,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, SiwcError> {
    let mut buf = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Err(SiwcError::Cancelled);
        }
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(SiwcError::Cancelled),
            next = response.chunk() => next.map_err(|error| SiwcError::Transient {
                message: sanitize_reqwest_error(&error),
            })?,
        };
        let Some(chunk) = chunk else {
            return Ok(Some(buf));
        };
        if buf.len().saturating_add(chunk.len()) > MAX_ERROR_BODY_BYTES {
            // Drop entire oversized error body rather than truncating.
            return Ok(None);
        }
        buf.extend_from_slice(&chunk);
    }
}

pub(super) async fn send_cancellable<F>(
    request: reqwest::RequestBuilder,
    cancel: &CancellationToken,
    map_err: F,
) -> Result<reqwest::Response, SiwcError>
where
    F: FnOnce(String) -> SiwcError,
{
    if cancel.is_cancelled() {
        return Err(SiwcError::Cancelled);
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(SiwcError::Cancelled),
        result = request.send() => result.map_err(|error| map_err(sanitize_reqwest_error(&error))),
    }
}

pub(super) async fn read_bounded_bytes<F>(
    mut response: reqwest::Response,
    max_bytes: usize,
    cancel: &CancellationToken,
    map_err: F,
) -> Result<Vec<u8>, SiwcError>
where
    F: Fn(String) -> SiwcError,
{
    let mut buf = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Err(SiwcError::Cancelled);
        }
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(SiwcError::Cancelled),
            next = response.chunk() => next.map_err(|error| map_err(sanitize_reqwest_error(&error)))?,
        };
        let Some(chunk) = chunk else {
            return Ok(buf);
        };
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(map_err(format!("response exceeded {max_bytes} byte limit")));
        }
        buf.extend_from_slice(&chunk);
    }
}

pub(super) async fn sleep_cancellable(
    duration: Duration,
    cancel: &CancellationToken,
) -> Result<(), SiwcError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(SiwcError::Cancelled),
        () = tokio::time::sleep(duration) => Ok(()),
    }
}

fn sanitize_reqwest_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "request timed out".to_owned()
    } else if error.is_connect() {
        "connection failed".to_owned()
    } else if error.is_redirect() {
        "unexpected HTTP redirect".to_owned()
    } else {
        "HTTP transport error".to_owned()
    }
}
