//! Sign in with ChatGPT (SIWC) error classification, body extraction, and
//! secret-safe fallback copy shared across HTTP and streaming Responses paths.

use merry_llm::{
    AuthTokenError, ModelCatalogError, ModelCatalogErrorKind, ModelError, ProviderErrorKind,
    provider_support::{
        ProviderErrorDetails, bounded_provider_error_message, bounded_provider_metadata,
        extract_json_error_details,
    },
};
use serde_json::Value;

pub(crate) const CHATGPT_USAGE_SETTINGS_URL: &str = "https://chatgpt.com/settings/usage";

/// Returns whether a 401 error code indicates a terminal SIWC grant denial
/// where refreshing the access token cannot succeed and must be skipped.
pub(crate) fn is_terminal_siwc_auth_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "subscription_sharing_invalid_user"
                | "chatpass_v2_scope_not_authorized"
                | "chatpass_v2_invalid_authorization_context"
        )
    )
}

/// Maps documented SIWC error codes to their authoritative [`ProviderErrorKind`].
pub(crate) fn siwc_error_kind(code: Option<&str>) -> Option<ProviderErrorKind> {
    match code? {
        "subscription_sharing_usage_limit_exceeded" => Some(ProviderErrorKind::QuotaExceeded),
        "subscription_sharing_user_not_eligible"
        | "subscription_sharing_invalid_user"
        | "chatpass_v2_scope_not_authorized"
        | "chatpass_v2_invalid_authorization_context" => Some(ProviderErrorKind::Authentication),
        "subscription_sharing_unsupported_capability"
        | "subscription_sharing_route_not_supported" => Some(ProviderErrorKind::InvalidRequest),
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => {
            Some(ProviderErrorKind::Unavailable)
        }
        _ => None,
    }
}

/// Static, secret-safe diagnostic copy for documented SIWC error codes.
pub(crate) fn siwc_static_message(code: Option<&str>) -> Option<&'static str> {
    match code? {
        "subscription_sharing_usage_limit_exceeded" => Some(
            "ChatGPT plan usage limit exceeded; check usage at https://chatgpt.com/settings/usage",
        ),
        "subscription_sharing_user_not_eligible" => {
            Some("ChatGPT account is not eligible for ChatGPT plan usage")
        }
        "subscription_sharing_invalid_user" => {
            Some("ChatGPT account authorization is invalid; sign in again")
        }
        "chatpass_v2_scope_not_authorized" => {
            Some("ChatGPT plan usage scope is not authorized; sign in again")
        }
        "chatpass_v2_invalid_authorization_context" => {
            Some("ChatGPT authorization context is invalid; sign in again")
        }
        "subscription_sharing_unsupported_capability" => {
            Some("request capability is not supported by ChatGPT plan usage")
        }
        "subscription_sharing_route_not_supported" => {
            Some("endpoint route is not supported by ChatGPT plan usage")
        }
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => {
            Some("ChatGPT plan usage service is temporarily unavailable")
        }
        _ => None,
    }
}

/// Extracts bounded error details from standard OpenAI `{"error": {...}}`
/// responses as well as SIWC admission `{"detail": "..."}` / `{"detail": {...}}`
/// payloads.
pub(crate) fn extract_openai_error_details(body: &[u8]) -> Option<ProviderErrorDetails> {
    if let Some(mut details) = extract_json_error_details(body) {
        if details.param.is_none()
            && let Ok(v) = serde_json::from_slice::<Value>(body)
            && let Some(p) = v.pointer("/error/param").and_then(Value::as_str)
        {
            details.param = bounded_provider_metadata(&p.replace('[', ".").replace(']', ""));
        }
        return Some(details);
    }
    let value = serde_json::from_slice::<Value>(body).ok()?;
    let top_code = value
        .get("code")
        .and_then(Value::as_str)
        .and_then(bounded_provider_metadata);
    let details = match value.get("detail") {
        Some(Value::String(detail)) => {
            let detail_code = siwc_error_kind(Some(detail.as_str()))
                .and_then(|_| bounded_provider_metadata(detail));
            ProviderErrorDetails {
                error_type: None,
                code: top_code.or(detail_code),
                param: None,
                message: bounded_provider_error_message(detail),
            }
        }
        Some(Value::Object(detail)) => ProviderErrorDetails {
            error_type: detail
                .get("type")
                .and_then(Value::as_str)
                .and_then(bounded_provider_metadata),
            code: detail
                .get("code")
                .and_then(Value::as_str)
                .and_then(bounded_provider_metadata)
                .or(top_code),
            param: detail
                .get("param")
                .and_then(Value::as_str)
                .and_then(bounded_provider_metadata),
            message: detail
                .get("message")
                .and_then(Value::as_str)
                .and_then(bounded_provider_error_message),
        },
        _ => ProviderErrorDetails {
            error_type: None,
            code: top_code,
            param: None,
            message: None,
        },
    };

    (details.error_type.is_some()
        || details.code.is_some()
        || details.param.is_some()
        || details.message.is_some())
    .then_some(details)
}

/// Maps documented OpenAI/compatible error codes or types for quota exhaustion
/// and transient capacity failures into [`ProviderErrorKind`].
pub(crate) fn openai_error_kind_from_metadata(
    code: Option<&str>,
    error_type: Option<&str>,
    message: Option<&str>,
) -> Option<ProviderErrorKind> {
    if let Some(kind) = siwc_error_kind(code) {
        return Some(kind);
    }
    if is_openai_context_length_exceeded(code, None, message) {
        return Some(ProviderErrorKind::ContextLengthExceeded);
    }
    for token in [code, error_type].into_iter().flatten() {
        match token {
            "insufficient_quota"
            | "usage_limit_reached"
            | "usage_limit_exceeded"
            | "quota_exceeded" => return Some(ProviderErrorKind::QuotaExceeded),
            "request_too_large" | "payload_too_large" => {
                return Some(ProviderErrorKind::PayloadTooLarge);
            }
            "file_not_found" | "no_such_file" => return Some(ProviderErrorKind::FileNotFound),
            "rate_limit_exceeded" | "rate_limit_error" => {
                return Some(ProviderErrorKind::RateLimited);
            }
            "server_error"
            | "overloaded"
            | "overloaded_error"
            | "service_unavailable"
            | "internal_error"
            | "engine_overloaded"
            | "model_overloaded"
            | "timeout"
            | "timeout_error" => return Some(ProviderErrorKind::Unavailable),
            _ => {}
        }
    }
    None
}

/// Refines an HTTP error classification and ensures a safe, actionable message
/// survives redaction of secret markers such as `access_token` or `bearer `.
pub(crate) fn refine_http_error(
    status: u16,
    default_kind: ProviderErrorKind,
    mut details: Option<ProviderErrorDetails>,
    is_chatgpt_plan: bool,
) -> (ProviderErrorKind, Option<ProviderErrorDetails>) {
    let (kind, static_message, is_usage_limit) = {
        let code = details.as_ref().and_then(|details| details.code.as_deref());
        let error_type = details
            .as_ref()
            .and_then(|details| details.error_type.as_deref());
        let refined_kind = siwc_error_kind(code)
            .or_else(|| {
                let msg = details.as_ref().and_then(|d| d.message.as_deref());
                let param = details.as_ref().and_then(|d| d.param.as_deref());
                if (status == 400 || code == Some("context_length_exceeded"))
                    && is_openai_context_length_exceeded(code, param, msg)
                {
                    return Some(ProviderErrorKind::ContextLengthExceeded);
                }
                let meta = openai_error_kind_from_metadata(code, error_type, msg);
                if meta == Some(ProviderErrorKind::PayloadTooLarge) {
                    return meta;
                }
                if details
                    .as_ref()
                    .is_some_and(|d| is_openai_file_not_found(status, d))
                {
                    return Some(ProviderErrorKind::FileNotFound);
                }
                (default_kind == ProviderErrorKind::RateLimited)
                    .then_some(meta)
                    .flatten()
            })
            .unwrap_or(default_kind);
        (
            refined_kind,
            siwc_static_message(code),
            code == Some("subscription_sharing_usage_limit_exceeded"),
        )
    };

    if let Some(static_message) = static_message {
        let entry = details.get_or_insert_with(ProviderErrorDetails::default);
        match entry.message.as_mut() {
            Some(existing) if is_usage_limit && !existing.contains(CHATGPT_USAGE_SETTINGS_URL) => {
                existing.push_str(" (check usage at ");
                existing.push_str(CHATGPT_USAGE_SETTINGS_URL);
                existing.push(')');
            }
            Some(_) => {}
            None => {
                entry.message = Some(static_message.to_owned());
            }
        }
    } else if is_chatgpt_plan
        && kind == ProviderErrorKind::Authentication
        && details
            .as_ref()
            .is_none_or(|details| details.message.is_none())
    {
        let entry = details.get_or_insert_with(ProviderErrorDetails::default);
        entry.message = Some("ChatGPT authentication failed; sign in again".to_owned());
    }

    (kind, details)
}

/// Resolves a sanitized stream error message with safe static SIWC fallbacks.
pub(crate) fn format_stream_error_message(code: Option<&str>, message: Option<&str>) -> String {
    let sanitized = message.and_then(bounded_provider_error_message);
    if let Some(static_message) = siwc_static_message(code) {
        return match sanitized {
            Some(mut text)
                if code == Some("subscription_sharing_usage_limit_exceeded")
                    && !text.contains(CHATGPT_USAGE_SETTINGS_URL) =>
            {
                text.push_str(" (check usage at ");
                text.push_str(CHATGPT_USAGE_SETTINGS_URL);
                text.push(')');
                text
            }
            Some(text) => text,
            None => static_message.to_owned(),
        };
    }

    sanitized.unwrap_or_else(|| "provider returned stream error".to_owned())
}

pub(crate) fn map_auth_token_error_to_model(error: AuthTokenError) -> ModelError {
    match error {
        AuthTokenError::Cancelled => ModelError::Cancelled,
        AuthTokenError::NotSignedIn { reason } => ModelError::provider(
            ProviderErrorKind::Authentication,
            safe_auth_reason("ChatGPT sign-in required", &reason),
        ),
        AuthTokenError::ReauthRequired { reason } => ModelError::provider(
            ProviderErrorKind::Authentication,
            safe_auth_reason("ChatGPT re-authentication required", &reason),
        ),
        AuthTokenError::Transient { reason } => ModelError::provider(
            ProviderErrorKind::Unavailable,
            safe_auth_reason("temporary ChatGPT authentication error", &reason),
        ),
    }
}

pub(crate) fn map_auth_token_error_to_catalog(error: AuthTokenError) -> ModelCatalogError {
    match error {
        AuthTokenError::Cancelled => ModelCatalogError::cancelled(),
        AuthTokenError::NotSignedIn { reason } => ModelCatalogError::new(
            ModelCatalogErrorKind::Authentication,
            &safe_auth_reason("ChatGPT sign-in required", &reason),
        ),
        AuthTokenError::ReauthRequired { reason } => ModelCatalogError::new(
            ModelCatalogErrorKind::Authentication,
            &safe_auth_reason("ChatGPT re-authentication required", &reason),
        ),
        AuthTokenError::Transient { reason } => ModelCatalogError::new(
            ModelCatalogErrorKind::Transport,
            &safe_auth_reason("temporary ChatGPT authentication error", &reason),
        ),
    }
}

fn is_openai_context_length_exceeded(
    code: Option<&str>,
    param: Option<&str>,
    message: Option<&str>,
) -> bool {
    code == Some("context_length_exceeded")
        || (code == Some("string_above_max_length")
            && param.is_some_and(|p| p.contains("input") || p.contains("messages")))
        || message.is_some_and(|m| {
            let l = m.to_ascii_lowercase();
            l.contains("maximum context length") || l.contains("exceeds the context window")
        })
}

fn is_openai_file_not_found(status: u16, d: &ProviderErrorDetails) -> bool {
    if !matches!(status, 400 | 404) {
        return false;
    }
    if matches!(d.code.as_deref(), Some("file_not_found" | "no_such_file")) {
        return true;
    }
    let param = d.param.as_deref().is_some_and(|p| p.contains("file_id"));
    let msg = d
        .message
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let missing = ["not found", "no such file", "does not exist", "expired"]
        .iter()
        .any(|k| msg.contains(k));
    (param && (status == 404 || missing || msg.contains("invalid")))
        || (missing && msg.contains("file"))
}

fn safe_auth_reason(prefix: &str, reason: &str) -> String {
    match bounded_provider_error_message(reason) {
        Some(sanitized) => format!("{prefix}: {sanitized}"),
        None => prefix.to_owned(),
    }
}
