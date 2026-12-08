//! UniFFI host bearer-token callback adapter over [`merry::BearerTokenProvider`].
//!
//! Foreign hosts (for example RootShell's Keychain-backed `ChatGPTAuthCoordinator`)
//! implement `start` + `cancel` and settle each request via a one-shot
//! [`BearerTokenResponder`]. Dropping the responder without settling fails closed
//! so outbound model/catalog calls never hang.

use merry::{AuthTokenError, BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh};
use std::{
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::oneshot;

/// Request forwarded to a host [`HostBearerTokenProvider`] to resolve a bearer access token.
///
/// Intentionally omits `#[derive(Debug)]` so raw `rejected_token` values are
/// never logged or formatted in diagnostics.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct HostBearerTokenRequest {
    /// Unique identifier for correlating [`HostBearerTokenProvider::cancel`].
    pub request_id: String,
    /// `None` on initial/proactive fetch; `Some(token)` on HTTP 401 retry.
    pub rejected_token: Option<String>,
}

impl fmt::Debug for HostBearerTokenRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostBearerTokenRequest")
            .field("request_id", &self.request_id)
            .field(
                "rejected_token",
                &self.rejected_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// One-shot completion handle passed to [`HostBearerTokenProvider::start`].
///
/// Dropping the responder without calling `resolve`, `fail_reauth`,
/// `fail_transient`, or `cancel` automatically fails the pending token fetch
/// closed so provider requests never hang.
#[derive(uniffi::Object)]
pub struct BearerTokenResponder {
    sender: Mutex<Option<oneshot::Sender<Result<String, AuthTokenError>>>>,
}

impl BearerTokenResponder {
    fn new(sender: oneshot::Sender<Result<String, AuthTokenError>>) -> Self {
        Self {
            sender: Mutex::new(Some(sender)),
        }
    }

    fn settle(&self, outcome: Result<String, AuthTokenError>) {
        if let Ok(mut guard) = self.sender.lock()
            && let Some(sender) = guard.take()
        {
            let _ = sender.send(outcome);
        }
    }
}

impl Drop for BearerTokenResponder {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.sender.lock()
            && let Some(sender) = guard.take()
        {
            let _ = sender.send(Err(AuthTokenError::transient(
                "host bearer token responder dropped without settling",
            )));
        }
    }
}

#[uniffi::export]
impl BearerTokenResponder {
    /// Settles the token request with a valid bearer access token.
    pub fn resolve(&self, access_token: String) {
        self.settle(Ok(access_token));
    }

    /// Fails the token request indicating the user must sign in again.
    pub fn fail_reauth(&self, reason: String) {
        self.settle(Err(AuthTokenError::reauth_required(reason)));
    }

    /// Fails the token request with a temporary error while preserving credentials.
    pub fn fail_transient(&self, reason: String) {
        self.settle(Err(AuthTokenError::transient(reason)));
    }

    /// Marks the token request as cooperatively cancelled.
    pub fn cancel(&self) {
        self.settle(Err(AuthTokenError::Cancelled));
    }
}

/// Foreign callback interface for resolving dynamic bearer access tokens on the host.
#[uniffi::export(with_foreign)]
pub trait HostBearerTokenProvider: Send + Sync {
    /// Starts resolving a bearer access token asynchronously and settles via `responder`.
    ///
    /// Must return promptly without blocking the calling Tokio worker thread.
    fn start(&self, request: HostBearerTokenRequest, responder: Arc<BearerTokenResponder>);

    /// Requests cooperative cancellation for an in-flight `request_id`.
    fn cancel(&self, request_id: String);
}

struct CancelOnDrop {
    host: Arc<dyn HostBearerTokenProvider>,
    request_id: Option<String>,
}

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.request_id = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(request_id) = self.request_id.take() {
            self.host.cancel(request_id);
        }
    }
}

/// Adapts a foreign [`HostBearerTokenProvider`] into Merry's [`BearerTokenProvider`].
pub(crate) struct HostBearerTokenProviderAdapter {
    host: Arc<dyn HostBearerTokenProvider>,
    next_id: AtomicU64,
}

impl HostBearerTokenProviderAdapter {
    pub(crate) fn new(host: Arc<dyn HostBearerTokenProvider>) -> Self {
        Self {
            host,
            next_id: AtomicU64::new(1),
        }
    }
}

impl BearerTokenProvider for HostBearerTokenProviderAdapter {
    fn bearer_token<'a>(&'a self, refresh: BearerTokenRefresh) -> BearerTokenFuture<'a> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("token-req-{id}");
        let rejected_token = match refresh {
            BearerTokenRefresh::IfNeeded => None,
            BearerTokenRefresh::AfterRejection { rejected_token } => Some(rejected_token),
        };
        let host = Arc::clone(&self.host);

        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            let responder = Arc::new(BearerTokenResponder::new(tx));
            let mut cancel_guard = CancelOnDrop {
                host: Arc::clone(&host),
                request_id: Some(request_id.clone()),
            };
            host.start(
                HostBearerTokenRequest {
                    request_id,
                    rejected_token,
                },
                responder,
            );
            let outcome = match rx.await {
                Ok(result) => result,
                Err(_) => Err(AuthTokenError::transient(
                    "host bearer token responder closed without settling",
                )),
            };
            cancel_guard.disarm();
            outcome
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn host_bearer_token_request_debug_redacts_rejected_token() {
        let req = HostBearerTokenRequest {
            request_id: "token-req-1".to_owned(),
            rejected_token: Some("eyJ.very-secret-token.sig".to_owned()),
        };
        let rendered = format!("{req:?}");
        assert!(rendered.contains("token-req-1"));
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("very-secret-token"));
        assert!(!rendered.contains("eyJ"));
    }

    #[tokio::test]
    async fn dropping_responder_without_settling_fails_closed() {
        struct DropHost;
        impl HostBearerTokenProvider for DropHost {
            fn start(
                &self,
                _request: HostBearerTokenRequest,
                responder: Arc<BearerTokenResponder>,
            ) {
                drop(responder);
            }
            fn cancel(&self, _request_id: String) {}
        }

        let adapter = HostBearerTokenProviderAdapter::new(Arc::new(DropHost));
        let err = adapter
            .bearer_token(BearerTokenRefresh::IfNeeded)
            .await
            .expect_err("dropped responder must fail closed");
        assert!(matches!(err, AuthTokenError::Transient { .. }));
    }

    #[test]
    fn dropping_in_flight_future_invokes_host_cancel() {
        struct HangHost {
            cancelled: Mutex<Vec<String>>,
            retained: Mutex<Vec<Arc<BearerTokenResponder>>>,
        }
        impl HostBearerTokenProvider for HangHost {
            fn start(
                &self,
                _request: HostBearerTokenRequest,
                responder: Arc<BearerTokenResponder>,
            ) {
                self.retained.lock().expect("lock").push(responder);
            }
            fn cancel(&self, request_id: String) {
                self.cancelled.lock().expect("lock").push(request_id);
            }
        }

        let host = Arc::new(HangHost {
            cancelled: Mutex::new(Vec::new()),
            retained: Mutex::new(Vec::new()),
        });
        let adapter = HostBearerTokenProviderAdapter::new(Arc::clone(&host) as _);
        {
            let mut fut = adapter.bearer_token(BearerTokenRefresh::AfterRejection {
                rejected_token: "stale".to_owned(),
            });
            // Deterministically poll once so `start` executes and arms `CancelOnDrop`.
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(fut.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(
            host.cancelled.lock().expect("lock").as_slice(),
            &["token-req-1"]
        );
    }
}
