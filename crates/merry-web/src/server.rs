//! HTTP routing and lifecycle for the local Web service.

use crate::{
    WebAgentTree, WebBackend, WebBackendError, WebServerConfig, WebSessionSummary, WebToolOutput,
    assets,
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
use futures_util::{StreamExt, stream::BoxStream};
use merry_core::{
    SessionId, SubagentId, ToolCallId, ToolOutputKind, TrajectoryEvent, TrajectorySnapshot,
};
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

    /// Returns the trajectory page URL for a validated subagent within a session.
    #[must_use]
    pub fn agent_trajectory_url(&self, session_id: &SessionId, agent_id: &SubagentId) -> String {
        format!(
            "{}/app/sessions/{}/agents/{}/trajectory",
            self.base_url,
            session_id.as_str(),
            agent_id.as_str()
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
        .route(
            "/app/sessions/{session_id}/agents/{agent_id}/trajectory",
            get(assets::app_shell),
        )
        .route(
            "/app/sessions/{session_id}/agents/{agent_id}/trajectory/",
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
        .route("/api/v1/sessions/{session_id}/agents", get(agent_tree::<B>))
        .route(
            "/api/v1/sessions/{session_id}/agents/{agent_id}/trajectory",
            get(agent_trajectory_snapshot::<B>),
        )
        .route(
            "/api/v1/sessions/{session_id}/agents/{agent_id}/tool-calls/{tool_call_id}/output",
            get(agent_tool_output::<B>),
        )
        .route(
            "/api/v1/sessions/{session_id}/agents/{agent_id}/events",
            get(agent_trajectory_events::<B>),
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
    routes: [&'static str; 10],
    session_list: bool,
    tool_output_download: bool,
    agent_tree: bool,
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
            "/api/v1/sessions/:session_id/agents",
            "/api/v1/sessions/:session_id/agents/:agent_id/trajectory",
            "/api/v1/sessions/:session_id/agents/:agent_id/tool-calls/:tool_call_id/output",
            "/api/v1/sessions/:session_id/agents/:agent_id/events",
        ],
        session_list: true,
        tool_output_download: true,
        agent_tree: true,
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
    Ok(sse_response(stream, state.shutdown))
}

async fn agent_tree<B>(
    State(state): State<AppState<B>>,
    Path(raw_session_id): Path<String>,
) -> Result<axum::Json<WebAgentTree>, ApiError>
where
    B: WebBackend,
{
    let session_id = parse_session_id(raw_session_id)?;
    state
        .backend
        .agent_tree(&session_id)
        .await
        .map(axum::Json)
        .map_err(ApiError::from)
}

async fn agent_trajectory_snapshot<B>(
    State(state): State<AppState<B>>,
    Path((raw_session_id, raw_agent_id)): Path<(String, String)>,
) -> Result<axum::Json<TrajectorySnapshot>, ApiError>
where
    B: WebBackend,
{
    let session_id = parse_session_id(raw_session_id)?;
    let agent_id = parse_agent_id(raw_agent_id)?;
    state
        .backend
        .agent_trajectory_snapshot(&session_id, &agent_id)
        .await
        .map(axum::Json)
        .map_err(ApiError::from)
}

async fn agent_trajectory_events<B>(
    State(state): State<AppState<B>>,
    Path((raw_session_id, raw_agent_id)): Path<(String, String)>,
) -> Result<Response, ApiError>
where
    B: WebBackend,
{
    let session_id = parse_session_id(raw_session_id)?;
    let agent_id = parse_agent_id(raw_agent_id)?;
    let stream = state
        .backend
        .agent_trajectory_stream(&session_id, &agent_id)
        .await
        .map_err(ApiError::from)?;
    Ok(sse_response(stream, state.shutdown))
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
    Ok(tool_output_response(output, &query))
}

async fn agent_tool_output<B>(
    State(state): State<AppState<B>>,
    Path((raw_session_id, raw_agent_id, raw_tool_call_id)): Path<(String, String, String)>,
    Query(query): Query<ToolOutputQuery>,
) -> Result<Response, ApiError>
where
    B: WebBackend,
{
    let session_id = parse_session_id(raw_session_id)?;
    let agent_id = parse_agent_id(raw_agent_id)?;
    let call_id = ToolCallId::new(&raw_tool_call_id).map_err(|_| ApiError::InvalidToolCallId)?;
    let output = state
        .backend
        .agent_tool_output(&session_id, &agent_id, &call_id)
        .await
        .map_err(ApiError::from)?
        .ok_or(ApiError::ToolOutputNotFound)?;
    Ok(tool_output_response(output, &query))
}

fn sse_response(
    stream: BoxStream<'static, Result<TrajectoryEvent, WebBackendError>>,
    shutdown: CancellationToken,
) -> Response {
    let stream: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> = Box::pin(
        stream
            .take_until(shutdown.cancelled_owned())
            .map(|item| Ok(trajectory_sse_event(item))),
    );
    let sse = Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    );
    (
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
        .into_response()
}

fn tool_output_response(output: WebToolOutput, query: &ToolOutputQuery) -> Response {
    if matches!(query.download.as_deref(), Some("1" | "true")) {
        return tool_output_download_response(&output);
    }
    axum::Json(output).into_response()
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
        WebBackendError::AgentUnavailable => "agent_unavailable",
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

fn parse_agent_id(raw: String) -> Result<SubagentId, ApiError> {
    if raw.starts_with('.') || raw.ends_with('.') || raw.contains("..") {
        return Err(ApiError::InvalidAgentId);
    }
    SubagentId::new(&raw).map_err(|_| ApiError::InvalidAgentId)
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
    InvalidAgentId,
    InvalidToolCallId,
    ToolOutputNotFound,
    SessionUnavailable,
    AgentUnavailable,
    BackendUnavailable,
}

impl From<WebBackendError> for ApiError {
    fn from(error: WebBackendError) -> Self {
        match error {
            WebBackendError::SessionUnavailable => Self::SessionUnavailable,
            WebBackendError::AgentUnavailable => Self::AgentUnavailable,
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
            Self::InvalidAgentId => (
                StatusCode::BAD_REQUEST,
                ApiErrorBody {
                    code: "invalid_agent_id",
                    message: "subagent id is invalid",
                },
            ),
            Self::SessionUnavailable => (
                StatusCode::NOT_FOUND,
                ApiErrorBody {
                    code: "session_unavailable",
                    message: "session is not available",
                },
            ),
            Self::AgentUnavailable => (
                StatusCode::NOT_FOUND,
                ApiErrorBody {
                    code: "agent_unavailable",
                    message: "subagent is not available",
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
#[path = "server_tests.rs"]
mod tests;
