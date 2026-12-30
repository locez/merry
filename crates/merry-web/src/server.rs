//! HTTP routing and lifecycle for the local Web service.

use crate::{
    WebBackend, WebBackendError, WebServerConfig, WebSessionSummary, WebToolOutput, assets,
};
use axum::{
    Router,
    extract::{Path, Query, State},
    http::{HeaderName, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Redirect, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::get,
};
use futures_core::stream::Stream;
use futures_util::StreamExt;
use merry_core::{SessionId, ToolCallId, ToolOutputKind, TrajectoryEvent, TrajectorySnapshot};
use serde::{Deserialize, Serialize};
use std::{convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};
use thiserror::Error;
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;

const SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const SSE_RETRY_INTERVAL: Duration = Duration::from_millis(2000);
const MAX_DOWNLOAD_STEM_LEN: usize = 80;

/// Errors raised while binding or owning the local Web server.
#[derive(Debug, Error)]
pub enum WebServerError {
    /// The configured listener could not be bound.
    #[error("could not bind Merry Web service to {address}: {source}")]
    Bind {
        /// Address that was requested.
        address: SocketAddr,
        /// Underlying operating-system error.
        #[source]
        source: std::io::Error,
    },
    /// A non-loopback listener was rejected by the local-only policy.
    #[error("Merry Web service only permits loopback binding: {address}")]
    NonLoopbackBind {
        /// Address that was rejected.
        address: SocketAddr,
    },
    /// The caller requested a URL from a service that has not started.
    #[error("Merry Web service is not running")]
    NotRunning,
    /// The server stopped with an operating-system error.
    #[error("Merry Web service stopped: {source}")]
    Serve {
        /// Underlying server error.
        #[source]
        source: std::io::Error,
    },
    /// The owned server task could not be joined.
    #[error("Merry Web service task failed to join: {source}")]
    Join {
        /// Underlying task join error.
        #[source]
        source: tokio::task::JoinError,
    },
    /// The server did not finish graceful shutdown within the bounded wait.
    #[error("Merry Web service did not shut down within {timeout:?}")]
    ShutdownTimeout {
        /// Maximum time allowed for graceful shutdown.
        timeout: Duration,
    },
}

/// Running local Web service handle.
pub struct WebServerHandle {
    base_url: String,
    shutdown: CancellationToken,
    task: Option<JoinHandle<Result<(), WebServerError>>>,
}

impl WebServerHandle {
    /// Returns the base URL clients can use to reach the service.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Returns whether the owned server task has already stopped.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.task
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished)
    }

    /// Returns the trajectory page URL for a validated session id.
    #[must_use]
    pub fn session_trajectory_url(&self, session_id: &SessionId) -> String {
        format!(
            "{}/app/sessions/{}/trajectory",
            self.base_url,
            session_id.as_str()
        )
    }

    /// Requests graceful shutdown and waits for the server task.
    pub async fn shutdown(mut self) -> Result<(), WebServerError> {
        self.shutdown.cancel();
        let Some(mut task) = self.task.take() else {
            return Ok(());
        };
        match timeout(SERVER_SHUTDOWN_TIMEOUT, &mut task).await {
            Ok(result) => result.map_err(|source| WebServerError::Join { source })?,
            Err(_) => {
                task.abort();
                let _ = task.await;
                Err(WebServerError::ShutdownTimeout {
                    timeout: SERVER_SHUTDOWN_TIMEOUT,
                })
            }
        }
    }
}

impl Drop for WebServerHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Starts the local Web service on the configured address.
pub async fn start<B>(
    backend: B,
    config: WebServerConfig,
) -> Result<WebServerHandle, WebServerError>
where
    B: WebBackend,
{
    let requested_addr = config.socket_addr();
    if !requested_addr.ip().is_loopback() {
        return Err(WebServerError::NonLoopbackBind {
            address: requested_addr,
        });
    }
    let listener =
        TcpListener::bind(requested_addr)
            .await
            .map_err(|source| WebServerError::Bind {
                address: requested_addr,
                source,
            })?;
    let local_addr = listener
        .local_addr()
        .map_err(|source| WebServerError::Bind {
            address: requested_addr,
            source,
        })?;
    let shutdown = CancellationToken::new();
    let server_shutdown = shutdown.clone();
    let app = router(backend, shutdown.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(server_shutdown.cancelled_owned())
            .await
            .map_err(|source| WebServerError::Serve { source })
    });
    Ok(WebServerHandle {
        base_url: format!("http://{local_addr}"),
        shutdown,
        task: Some(task),
    })
}

struct AppState<B> {
    backend: Arc<B>,
    shutdown: CancellationToken,
}

impl<B> Clone for AppState<B> {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            shutdown: self.shutdown.clone(),
        }
    }
}

pub(crate) fn router<B>(backend: B, shutdown: CancellationToken) -> Router
where
    B: WebBackend,
{
    Router::new()
        .route("/", get(root_redirect))
        .route("/app", get(assets::app_shell))
        .route("/app/", get(assets::app_shell))
        .route(
            "/app/sessions/{session_id}/trajectory",
            get(assets::app_shell),
        )
        .route(
            "/app/sessions/{session_id}/trajectory/",
            get(assets::app_shell),
        )
        .route("/assets/{*path}", get(assets::static_asset))
        .route("/api/v1/healthz", get(healthz))
        .route("/api/v1/capabilities", get(capabilities))
        .route("/api/v1/sessions", get(list_sessions::<B>))
        .route(
            "/api/v1/sessions/{session_id}/trajectory",
            get(trajectory_snapshot::<B>),
        )
        .route(
            "/api/v1/sessions/{session_id}/tool-calls/{tool_call_id}/output",
            get(tool_output::<B>),
        )
        .route(
            "/api/v1/sessions/{session_id}/events",
            get(trajectory_events::<B>),
        )
        .with_state(AppState {
            backend: Arc::new(backend),
            shutdown,
        })
}

async fn root_redirect() -> Redirect {
    Redirect::temporary("/app")
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct HealthResponse {
    status: &'static str,
    service: &'static str,
}

async fn healthz() -> impl IntoResponse {
    axum::Json(HealthResponse {
        status: "ok",
        service: "merry-web",
    })
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct CapabilitiesResponse {
    api_version: &'static str,
    routes: [&'static str; 6],
    session_list: bool,
    tool_output_download: bool,
}

async fn capabilities() -> impl IntoResponse {
    axum::Json(CapabilitiesResponse {
        api_version: "v1",
        routes: [
            "/api/v1/healthz",
            "/api/v1/capabilities",
            "/api/v1/sessions",
            "/api/v1/sessions/:session_id/trajectory",
            "/api/v1/sessions/:session_id/tool-calls/:tool_call_id/output",
            "/api/v1/sessions/:session_id/events",
        ],
        session_list: true,
        tool_output_download: true,
    })
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct SessionsResponse {
    sessions: Vec<WebSessionSummary>,
}

async fn list_sessions<B>(
    State(state): State<AppState<B>>,
) -> Result<axum::Json<SessionsResponse>, ApiError>
where
    B: WebBackend,
{
    let sessions = state
        .backend
        .list_sessions()
        .await
        .map_err(ApiError::from)?;
    Ok(axum::Json(SessionsResponse { sessions }))
}

async fn trajectory_snapshot<B>(
    State(state): State<AppState<B>>,
    Path(raw_session_id): Path<String>,
) -> Result<axum::Json<TrajectorySnapshot>, ApiError>
where
    B: WebBackend,
{
    let session_id = parse_session_id(raw_session_id)?;
    state
        .backend
        .trajectory_snapshot(&session_id)
        .await
        .map(axum::Json)
        .map_err(ApiError::from)
}

async fn trajectory_events<B>(
    State(state): State<AppState<B>>,
    Path(raw_session_id): Path<String>,
) -> Result<Response, ApiError>
where
    B: WebBackend,
{
    let session_id = parse_session_id(raw_session_id)?;
    let stream = state
        .backend
        .trajectory_stream(&session_id)
        .await
        .map_err(ApiError::from)?;
    let stream: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> = Box::pin(
        stream
            .take_until(state.shutdown.cancelled_owned())
            .map(|item| Ok(trajectory_sse_event(item))),
    );
    let sse = Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    );
    Ok((
        [
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache, no-transform"),
            ),
            (
                HeaderName::from_static("x-accel-buffering"),
                HeaderValue::from_static("no"),
            ),
        ],
        sse,
    )
        .into_response())
}

#[derive(Debug, Default, Deserialize)]
struct ToolOutputQuery {
    download: Option<String>,
}

async fn tool_output<B>(
    State(state): State<AppState<B>>,
    Path((raw_session_id, raw_tool_call_id)): Path<(String, String)>,
    Query(query): Query<ToolOutputQuery>,
) -> Result<Response, ApiError>
where
    B: WebBackend,
{
    let session_id = parse_session_id(raw_session_id)?;
    let call_id = ToolCallId::new(&raw_tool_call_id).map_err(|_| ApiError::InvalidToolCallId)?;
    let output = state
        .backend
        .tool_output(&session_id, &call_id)
        .await
        .map_err(ApiError::from)?
        .ok_or(ApiError::ToolOutputNotFound)?;

    if matches!(query.download.as_deref(), Some("1" | "true")) {
        return Ok(tool_output_download_response(&output));
    }
    Ok(axum::Json(output).into_response())
}

fn tool_output_download_response(output: &WebToolOutput) -> Response {
    let content_type = match output.kind() {
        ToolOutputKind::Json => HeaderValue::from_static("application/json; charset=utf-8"),
        ToolOutputKind::Text => HeaderValue::from_static("text/plain; charset=utf-8"),
    };
    let filename = sanitize_download_filename(output.call_id().as_str(), output.kind());
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"tool-output.txt\""));
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, disposition),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        output.content().to_owned(),
    )
        .into_response()
}

fn sanitize_download_filename(call_id: &str, kind: ToolOutputKind) -> String {
    let mut stem: String = call_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    while stem.starts_with('.') {
        stem.remove(0);
    }
    while stem.contains("..") {
        stem = stem.replace("..", "_");
    }
    if stem.len() > MAX_DOWNLOAD_STEM_LEN {
        stem.truncate(MAX_DOWNLOAD_STEM_LEN);
    }
    let stem = stem.trim_end_matches('.');
    let stem = if stem.is_empty() || stem.chars().all(|ch| ch == '_') {
        "tool-output"
    } else {
        stem
    };
    let ext = match kind {
        ToolOutputKind::Json => "json",
        ToolOutputKind::Text => "txt",
    };
    format!("{stem}.{ext}")
}

fn trajectory_sse_event(item: Result<TrajectoryEvent, WebBackendError>) -> Event {
    match item {
        Ok(event) => Event::default()
            .id(event_revision(&event).to_string())
            .retry(SSE_RETRY_INTERVAL)
            .event("trajectory")
            .data(serialize_event(&event)),
        Err(error) => Event::default()
            .retry(SSE_RETRY_INTERVAL)
            .event("error")
            .data(serialize_sse_error(&error)),
    }
}

fn event_revision(event: &TrajectoryEvent) -> u64 {
    match event {
        TrajectoryEvent::Snapshot { snapshot } => snapshot.revision(),
        TrajectoryEvent::RecordUpsert { revision, .. }
        | TrajectoryEvent::PromptUpdated { revision, .. }
        | TrajectoryEvent::SessionClosed { revision, .. } => *revision,
    }
}

fn backend_error_code(error: &WebBackendError) -> &'static str {
    match error {
        WebBackendError::SessionUnavailable => "session_unavailable",
        WebBackendError::Unavailable => "backend_unavailable",
        WebBackendError::ResyncRequired => "resync_required",
    }
}

fn serialize_event(event: &TrajectoryEvent) -> String {
    match serde_json::to_string(event) {
        Ok(json) => json,
        Err(_) => "{\"type\":\"serialization_error\"}".to_owned(),
    }
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct SseErrorBody {
    code: &'static str,
    message: String,
}

fn serialize_sse_error(error: &WebBackendError) -> String {
    let body = SseErrorBody {
        code: backend_error_code(error),
        message: error.to_string(),
    };
    match serde_json::to_string(&body) {
        Ok(json) => json,
        Err(_) => "{\"code\":\"serialization_error\",\"message\":\"event serialization failed\"}"
            .to_owned(),
    }
}

fn parse_session_id(raw: String) -> Result<SessionId, ApiError> {
    SessionId::new(&raw).map_err(|_| ApiError::InvalidSessionId)
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct ApiErrorBody {
    code: &'static str,
    message: &'static str,
}

#[derive(Debug)]
enum ApiError {
    InvalidSessionId,
    InvalidToolCallId,
    ToolOutputNotFound,
    SessionUnavailable,
    BackendUnavailable,
}

impl From<WebBackendError> for ApiError {
    fn from(error: WebBackendError) -> Self {
        match error {
            WebBackendError::SessionUnavailable => Self::SessionUnavailable,
            WebBackendError::Unavailable | WebBackendError::ResyncRequired => {
                Self::BackendUnavailable
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::InvalidSessionId => (
                StatusCode::BAD_REQUEST,
                ApiErrorBody {
                    code: "invalid_session_id",
                    message: "session id is invalid",
                },
            ),
            Self::SessionUnavailable => (
                StatusCode::NOT_FOUND,
                ApiErrorBody {
                    code: "session_unavailable",
                    message: "session is not available",
                },
            ),
            Self::InvalidToolCallId => (
                StatusCode::BAD_REQUEST,
                ApiErrorBody {
                    code: "invalid_tool_call_id",
                    message: "tool call id is invalid",
                },
            ),
            Self::ToolOutputNotFound => (
                StatusCode::NOT_FOUND,
                ApiErrorBody {
                    code: "tool_output_not_found",
                    message: "tool output is not available",
                },
            ),
            Self::BackendUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                ApiErrorBody {
                    code: "backend_unavailable",
                    message: "trajectory backend is unavailable",
                },
            ),
        };
        (status, axum::Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, body::to_bytes, http::Request};
    use futures_util::{FutureExt, stream, stream::BoxStream};
    use merry_core::TrajectorySnapshot;
    use tower::ServiceExt;

    struct FakeBackend;

    fn test_router() -> Router {
        router(FakeBackend, CancellationToken::new())
    }

    async fn get_response(app: &Router, uri: &str) -> Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .expect("valid request"),
            )
            .await
            .expect("response")
    }

    async fn response_text(response: Response) -> String {
        let bytes = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body reads");
        String::from_utf8(bytes.to_vec()).expect("utf8 body")
    }

    fn header_str(
        response: &Response,
        name: impl axum::http::header::AsHeaderName,
    ) -> Option<&str> {
        response.headers().get(name).and_then(|v| v.to_str().ok())
    }

    impl WebBackend for FakeBackend {
        fn list_sessions(
            &self,
        ) -> futures_util::future::BoxFuture<'_, Result<Vec<WebSessionSummary>, WebBackendError>>
        {
            async move {
                let mut snapshot =
                    TrajectorySnapshot::new(SessionId::new("session-1").expect("valid id"));
                snapshot.advance_revision();
                Ok(vec![WebSessionSummary::from_snapshot(&snapshot)])
            }
            .boxed()
        }

        fn trajectory_snapshot(
            &self,
            session_id: &SessionId,
        ) -> futures_util::future::BoxFuture<'_, Result<TrajectorySnapshot, WebBackendError>>
        {
            let session_id = session_id.clone();
            async move { Ok(TrajectorySnapshot::new(session_id)) }.boxed()
        }

        fn trajectory_stream(
            &self,
            session_id: &SessionId,
        ) -> futures_util::future::BoxFuture<
            '_,
            Result<BoxStream<'static, Result<TrajectoryEvent, WebBackendError>>, WebBackendError>,
        > {
            let mut snapshot = TrajectorySnapshot::new(session_id.clone());
            snapshot.advance_revision();
            let event = TrajectoryEvent::Snapshot { snapshot };
            async move { Ok(stream::once(async move { Ok(event) }).boxed()) }.boxed()
        }

        fn tool_output(
            &self,
            _session_id: &SessionId,
            call_id: &ToolCallId,
        ) -> futures_util::future::BoxFuture<'_, Result<Option<WebToolOutput>, WebBackendError>>
        {
            let call_id = call_id.clone();
            async move {
                if call_id.as_str() == "missing" {
                    return Ok(None);
                }
                let (kind, content) = if call_id.as_str().contains("json") {
                    (ToolOutputKind::Json, "{\"ok\":true}".to_owned())
                } else {
                    (ToolOutputKind::Text, "fixture".to_owned())
                };
                let byte_length = content.len() as u64;
                Ok(Some(WebToolOutput::new(
                    call_id,
                    kind,
                    content,
                    false,
                    byte_length,
                )))
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn root_redirects_to_app_and_spa_shell_routes_set_security_headers() {
        let app = test_router();
        let redirect = get_response(&app, "/").await;
        assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(header_str(&redirect, header::LOCATION), Some("/app"));

        for uri in [
            "/app",
            "/app/",
            "/app/sessions/session-1/trajectory",
            "/app/sessions/session-1/trajectory/",
        ] {
            let response = get_response(&app, uri).await;
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                header_str(&response, header::X_CONTENT_TYPE_OPTIONS),
                Some("nosniff"),
                "{uri}"
            );
            assert_eq!(
                header_str(&response, header::CACHE_CONTROL),
                Some("no-store"),
                "{uri}"
            );
            let csp =
                header_str(&response, header::CONTENT_SECURITY_POLICY).expect("CSP header present");
            assert!(
                csp.contains("script-src 'self'") && csp.contains("connect-src 'self'"),
                "{csp}"
            );
        }
    }

    #[tokio::test]
    async fn dynamic_assets_serve_allowlisted_files_and_reject_traversal_or_unknown() {
        let app = test_router();
        for (uri, expected_mime) in [
            ("/assets/app.js", "text/javascript; charset=utf-8"),
            ("/assets/app.css", "text/css; charset=utf-8"),
        ] {
            let response = get_response(&app, uri).await;
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                header_str(&response, header::CONTENT_TYPE),
                Some(expected_mime),
                "{uri}"
            );
            assert_eq!(
                header_str(&response, header::X_CONTENT_TYPE_OPTIONS),
                Some("nosniff"),
                "{uri}"
            );
            assert_eq!(
                header_str(&response, header::CACHE_CONTROL),
                Some("no-store"),
                "{uri}"
            );
        }

        for rejected in [
            "/assets/index.html",
            "/assets/does-not-exist.js",
            "/assets/%2E%2E/index.html",
            "/assets/nested/%2E%2E/app.js",
        ] {
            let response = get_response(&app, rejected).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{rejected}");
        }
    }

    #[tokio::test]
    async fn capabilities_and_sessions_endpoints_expose_discovery_metadata() {
        let app = test_router();
        let caps_resp = get_response(&app, "/api/v1/capabilities").await;
        assert_eq!(caps_resp.status(), StatusCode::OK);
        let caps: serde_json::Value =
            serde_json::from_str(&response_text(caps_resp).await).expect("valid capabilities json");
        assert_eq!(caps["api_version"], "v1");
        assert_eq!(caps["session_list"], true);
        assert_eq!(caps["tool_output_download"], true);
        let routes = caps["routes"].as_array().expect("routes array");
        assert!(routes.iter().any(|r| r == "/api/v1/sessions"));
        assert!(routes.iter().any(|r| r == "/api/v1/healthz"));

        let sessions_resp = get_response(&app, "/api/v1/sessions").await;
        assert_eq!(sessions_resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_str(&response_text(sessions_resp).await).expect("valid sessions json");
        let sessions = body["sessions"].as_array().expect("sessions array");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["session_id"], "session-1");
        assert_eq!(sessions[0]["revision"], "1");
    }

    #[tokio::test]
    async fn tool_output_supports_json_default_and_sanitized_raw_download() {
        let app = test_router();

        let json_resp =
            get_response(&app, "/api/v1/sessions/session-1/tool-calls/call-1/output").await;
        assert_eq!(json_resp.status(), StatusCode::OK);
        let payload: serde_json::Value =
            serde_json::from_str(&response_text(json_resp).await).expect("valid json");
        assert_eq!(payload["call_id"], "call-1");
        assert_eq!(payload["content"], "fixture");

        let dl_text = get_response(
            &app,
            "/api/v1/sessions/session-1/tool-calls/call:weird%20id/output?download=1",
        )
        .await;
        assert_eq!(dl_text.status(), StatusCode::OK);
        assert_eq!(
            header_str(&dl_text, header::CONTENT_TYPE),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            header_str(&dl_text, header::CONTENT_DISPOSITION),
            Some("attachment; filename=\"call_weird_id.txt\"")
        );
        assert_eq!(
            header_str(&dl_text, header::X_CONTENT_TYPE_OPTIONS),
            Some("nosniff")
        );
        assert_eq!(response_text(dl_text).await, "fixture");

        let dl_json = get_response(
            &app,
            "/api/v1/sessions/session-1/tool-calls/call-json/output?download=true",
        )
        .await;
        assert_eq!(dl_json.status(), StatusCode::OK);
        assert_eq!(
            header_str(&dl_json, header::CONTENT_TYPE),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(
            header_str(&dl_json, header::CONTENT_DISPOSITION),
            Some("attachment; filename=\"call-json.json\"")
        );
        assert_eq!(response_text(dl_json).await, "{\"ok\":true}");
    }

    #[tokio::test]
    async fn sse_events_include_headers_id_and_retry_directive() {
        let app = test_router();
        let response = get_response(&app, "/api/v1/sessions/session-1/events").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_str(&response, header::CONTENT_TYPE),
            Some("text/event-stream")
        );
        assert_eq!(
            header_str(&response, header::CACHE_CONTROL),
            Some("no-cache, no-transform")
        );
        assert_eq!(header_str(&response, "x-accel-buffering"), Some("no"));
        let body = response_text(response).await;
        assert!(body.contains("event: trajectory\n"), "{body}");
        assert!(body.contains("id: 1\n"), "{body}");
        assert!(body.contains("retry: 2000\n"), "{body}");
    }

    #[tokio::test]
    async fn invalid_session_ids_and_missing_tool_output_return_expected_errors() {
        let app = test_router();
        assert_eq!(
            get_response(&app, "/api/v1/sessions/%2E%2E/trajectory")
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get_response(&app, "/api/v1/sessions/session-1/tool-calls/missing/output")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get_response(&app, "/api/v1/healthz").await.status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn session_trajectory_url_contains_no_credentials_and_rejects_non_loopback() {
        let server = start(
            FakeBackend,
            WebServerConfig::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0),
        )
        .await
        .expect("local Web server starts");
        let session_id = SessionId::new("session-1").expect("valid session id");
        let url = server.session_trajectory_url(&session_id);
        assert_eq!(
            url,
            format!("{}/app/sessions/session-1/trajectory", server.base_url())
        );
        assert!(!url.contains('?'));
        server.shutdown().await.expect("local Web server stops");

        let remote = start(
            FakeBackend,
            WebServerConfig::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0),
        )
        .await;
        assert!(matches!(
            remote,
            Err(WebServerError::NonLoopbackBind { .. })
        ));
    }

    #[test]
    fn sanitize_download_filename_prevents_traversal_and_special_chars() {
        assert_eq!(
            sanitize_download_filename("..//evil\"name;rm", ToolOutputKind::Text),
            "__evil_name_rm.txt"
        );
        assert_eq!(
            sanitize_download_filename("...", ToolOutputKind::Json),
            "tool-output.json"
        );
        assert_eq!(
            sanitize_download_filename("call_42-ok", ToolOutputKind::Json),
            "call_42-ok.json"
        );
    }

    #[test]
    fn tool_output_byte_lengths_use_lossless_wire_strings() {
        let output = WebToolOutput::new(
            ToolCallId::new("call-1").expect("valid call id"),
            ToolOutputKind::Json,
            "{}".to_owned(),
            false,
            9_007_199_254_740_993,
        );
        let value = serde_json::to_value(output).expect("tool output serializes");
        assert_eq!(value["byte_length"], "9007199254740993");
        assert_eq!(WebServerConfig::default().port(), crate::DEFAULT_PORT);
    }
}
