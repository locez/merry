//! Dynamic bearer token acquisition contracts for model providers.

use std::{fmt, future::Future, pin::Pin};
use thiserror::Error;

/// Refresh mode passed to [`BearerTokenProvider::bearer_token`].
#[derive(Clone, Default, PartialEq, Eq)]
pub enum BearerTokenRefresh {
    /// Return a valid cached token, proactively refreshing if near expiry.
    #[default]
    IfNeeded,
    /// Recover after an HTTP 401 for the exact `rejected_token` sent on the
    /// failed attempt. Implementations reload/check cache first and skip
    /// calling the identity provider if another task or process already rotated
    /// past it.
    AfterRejection {
        /// Exact access token rejected by the upstream API.
        rejected_token: String,
    },
}

impl fmt::Debug for BearerTokenRefresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IfNeeded => f.write_str("BearerTokenRefresh::IfNeeded"),
            Self::AfterRejection { .. } => f
                .debug_struct("BearerTokenRefresh::AfterRejection")
                .field("rejected_token", &"<redacted>")
                .finish(),
        }
    }
}

/// Failure returned while resolving a dynamic bearer access token.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuthTokenError {
    /// No signed-in session exists for the requested provider.
    #[error("not signed in: {reason}")]
    NotSignedIn { reason: String },
    /// The existing session can no longer be refreshed and requires re-sign-in.
    #[error("re-authentication required: {reason}")]
    ReauthRequired { reason: String },
    /// Token acquisition failed temporarily (for example network or IdP outage).
    #[error("transient token acquisition error: {reason}")]
    Transient { reason: String },
    /// Token acquisition was cancelled cooperatively.
    #[error("token acquisition cancelled")]
    Cancelled,
}

impl AuthTokenError {
    /// Creates a not-signed-in error.
    pub fn not_signed_in(reason: impl Into<String>) -> Self {
        Self::NotSignedIn {
            reason: reason.into(),
        }
    }

    /// Creates a re-authentication-required error.
    pub fn reauth_required(reason: impl Into<String>) -> Self {
        Self::ReauthRequired {
            reason: reason.into(),
        }
    }

    /// Creates a transient token acquisition error.
    pub fn transient(reason: impl Into<String>) -> Self {
        Self::Transient {
            reason: reason.into(),
        }
    }
}

/// Boxed future returned by [`BearerTokenProvider::bearer_token`].
pub type BearerTokenFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, AuthTokenError>> + Send + 'a>>;

/// Dynamic bearer token provider boundary decoupled from HTTP/OAuth transport.
pub trait BearerTokenProvider: Send + Sync {
    /// Resolves a bearer access token for one outbound provider request attempt.
    fn bearer_token<'a>(&'a self, refresh: BearerTokenRefresh) -> BearerTokenFuture<'a>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_token_refresh_debug_redacts_rejected_token() {
        let refresh = BearerTokenRefresh::AfterRejection {
            rejected_token: "eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig".to_owned(),
        };
        let rendered = format!("{refresh:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("super-secret-payload"));
        assert!(!rendered.contains("eyJhbGci"));
    }
}
