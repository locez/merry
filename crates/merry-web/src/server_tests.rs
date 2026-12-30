use super::*;
use crate::WebAgentNode;
use axum::{body::Body, body::to_bytes, http::Request};
use futures_util::{FutureExt, stream, stream::BoxStream};
use merry_core::{SubagentStatus, TrajectorySnapshot};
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

fn header_str(response: &Response, name: impl axum::http::header::AsHeaderName) -> Option<&str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

fn fake_tool_output(call_id: ToolCallId) -> Option<WebToolOutput> {
    if call_id.as_str() == "missing" {
        return None;
    }
    let (kind, content) = if call_id.as_str().contains("json") {
        (ToolOutputKind::Json, "{\"ok\":true}".to_owned())
    } else {
        (ToolOutputKind::Text, "fixture".to_owned())
    };
    let byte_length = content.len() as u64;
    Some(WebToolOutput::new(
        call_id,
        kind,
        content,
        false,
        byte_length,
    ))
}

fn known_agent(agent_id: &SubagentId) -> bool {
    matches!(agent_id.as_str(), "agent-1" | "agent-1.1")
}

impl WebBackend for FakeBackend {
    fn list_sessions(
        &self,
    ) -> futures_util::future::BoxFuture<'_, Result<Vec<WebSessionSummary>, WebBackendError>> {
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
    ) -> futures_util::future::BoxFuture<'_, Result<TrajectorySnapshot, WebBackendError>> {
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
    ) -> futures_util::future::BoxFuture<'_, Result<Option<WebToolOutput>, WebBackendError>> {
        let call_id = call_id.clone();
        async move { Ok(fake_tool_output(call_id)) }.boxed()
    }

    fn agent_tree(
        &self,
        session_id: &SessionId,
    ) -> futures_util::future::BoxFuture<'_, Result<WebAgentTree, WebBackendError>> {
        let session_id = session_id.clone();
        async move {
            if session_id.as_str() != "session-1" {
                return Err(WebBackendError::SessionUnavailable);
            }
            let root_agent = SubagentId::new("agent-1").expect("valid id");
            let nested = SubagentId::new("agent-1.1").expect("valid id");
            Ok(WebAgentTree::new(
                session_id,
                vec![WebAgentNode {
                    agent_id: root_agent.clone(),
                    parent_agent_id: None,
                    depth: 1,
                    display_name: Some("researcher".to_owned()),
                    role: Some("explore".to_owned()),
                    model: Some("gpt-5.4-mini".to_owned()),
                    status: SubagentStatus::Completed,
                    summary: "delegated audit".to_owned(),
                    turns_used: 3,
                    tool_calls: 4,
                    failed_tool_calls: 0,
                    elapsed_ms: 950,
                    active_children: 0,
                    changed_paths: vec![],
                    usage: None,
                    diagnostic: None,
                    children: vec![WebAgentNode {
                        agent_id: nested,
                        parent_agent_id: Some(root_agent),
                        depth: 2,
                        display_name: Some("auditor".to_owned()),
                        role: Some("review".to_owned()),
                        model: None,
                        status: SubagentStatus::Completed,
                        summary: "verified headers".to_owned(),
                        turns_used: 2,
                        tool_calls: 2,
                        failed_tool_calls: 0,
                        elapsed_ms: 420,
                        active_children: 0,
                        changed_paths: vec![],
                        usage: None,
                        diagnostic: None,
                        children: vec![],
                    }],
                }],
            ))
        }
        .boxed()
    }

    fn agent_trajectory_snapshot(
        &self,
        session_id: &SessionId,
        agent_id: &SubagentId,
    ) -> futures_util::future::BoxFuture<'_, Result<TrajectorySnapshot, WebBackendError>> {
        let session_id = session_id.clone();
        let agent_id = agent_id.clone();
        async move {
            if session_id.as_str() != "session-1" {
                return Err(WebBackendError::SessionUnavailable);
            }
            if !known_agent(&agent_id) {
                return Err(WebBackendError::AgentUnavailable);
            }
            let mut snap =
                TrajectorySnapshot::new(SessionId::new(agent_id.as_str()).expect("valid id"));
            snap.advance_revision();
            snap.mark_closed();
            Ok(snap)
        }
        .boxed()
    }

    fn agent_trajectory_stream(
        &self,
        session_id: &SessionId,
        agent_id: &SubagentId,
    ) -> futures_util::future::BoxFuture<
        '_,
        Result<BoxStream<'static, Result<TrajectoryEvent, WebBackendError>>, WebBackendError>,
    > {
        let session_id = session_id.clone();
        let agent_id = agent_id.clone();
        async move {
            if session_id.as_str() != "session-1" {
                return Err(WebBackendError::SessionUnavailable);
            }
            if !known_agent(&agent_id) {
                return Err(WebBackendError::AgentUnavailable);
            }
            let mut snapshot =
                TrajectorySnapshot::new(SessionId::new(agent_id.as_str()).expect("valid id"));
            snapshot.advance_revision();
            snapshot.mark_closed();
            let event = TrajectoryEvent::Snapshot { snapshot };
            Ok(stream::once(async move { Ok(event) }).boxed())
        }
        .boxed()
    }

    fn agent_tool_output(
        &self,
        session_id: &SessionId,
        agent_id: &SubagentId,
        call_id: &ToolCallId,
    ) -> futures_util::future::BoxFuture<'_, Result<Option<WebToolOutput>, WebBackendError>> {
        let session_id = session_id.clone();
        let agent_id = agent_id.clone();
        let call_id = call_id.clone();
        async move {
            if session_id.as_str() != "session-1" {
                return Err(WebBackendError::SessionUnavailable);
            }
            if !known_agent(&agent_id) {
                return Err(WebBackendError::AgentUnavailable);
            }
            Ok(fake_tool_output(call_id))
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
        "/app/sessions/session-1/agents/agent-1.1/trajectory",
        "/app/sessions/session-1/agents/agent-1.1/trajectory/",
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
    assert_eq!(caps["agent_tree"], true);
    let routes = caps["routes"].as_array().expect("routes array");
    for expected in [
        "/api/v1/sessions",
        "/api/v1/healthz",
        "/api/v1/sessions/:session_id/agents",
        "/api/v1/sessions/:session_id/agents/:agent_id/trajectory",
        "/api/v1/sessions/:session_id/agents/:agent_id/tool-calls/:tool_call_id/output",
        "/api/v1/sessions/:session_id/agents/:agent_id/events",
    ] {
        assert!(routes.iter().any(|r| r == expected), "missing {expected}");
    }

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
async fn agent_tree_and_nested_agent_endpoints_serve_and_validate_ids() {
    let app = test_router();

    let tree_resp = get_response(&app, "/api/v1/sessions/session-1/agents").await;
    assert_eq!(tree_resp.status(), StatusCode::OK);
    let tree: serde_json::Value =
        serde_json::from_str(&response_text(tree_resp).await).expect("valid agent tree json");
    assert_eq!(tree["session_id"], "session-1");
    assert_eq!(tree["total_agents"], 2);
    assert_eq!(tree["active_agents"], 0);
    assert_eq!(tree["agents"][0]["agent_id"], "agent-1");
    assert_eq!(tree["agents"][0]["children"][0]["agent_id"], "agent-1.1");
    assert_eq!(
        tree["agents"][0]["children"][0]["parent_agent_id"],
        "agent-1"
    );

    let snap_resp = get_response(
        &app,
        "/api/v1/sessions/session-1/agents/agent-1.1/trajectory",
    )
    .await;
    assert_eq!(snap_resp.status(), StatusCode::OK);
    let snap: serde_json::Value =
        serde_json::from_str(&response_text(snap_resp).await).expect("valid snapshot json");
    assert_eq!(snap["session_id"], "agent-1.1");
    assert_eq!(snap["closed"], true);

    let sse_resp = get_response(&app, "/api/v1/sessions/session-1/agents/agent-1.1/events").await;
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(&sse_resp, header::CONTENT_TYPE),
        Some("text/event-stream")
    );
    let sse_body = response_text(sse_resp).await;
    assert!(sse_body.contains("event: trajectory\n"), "{sse_body}");
    assert!(sse_body.contains("\"agent-1.1\""), "{sse_body}");

    let out_json = get_response(
        &app,
        "/api/v1/sessions/session-1/agents/agent-1.1/tool-calls/call-json/output",
    )
    .await;
    assert_eq!(out_json.status(), StatusCode::OK);
    let out_payload: serde_json::Value =
        serde_json::from_str(&response_text(out_json).await).expect("valid output json");
    assert_eq!(out_payload["call_id"], "call-json");
    assert_eq!(out_payload["content"], "{\"ok\":true}");

    let out_dl = get_response(
        &app,
        "/api/v1/sessions/session-1/agents/agent-1.1/tool-calls/call-json/output?download=1",
    )
    .await;
    assert_eq!(out_dl.status(), StatusCode::OK);
    assert_eq!(
        header_str(&out_dl, header::CONTENT_DISPOSITION),
        Some("attachment; filename=\"call-json.json\"")
    );
    assert_eq!(response_text(out_dl).await, "{\"ok\":true}");

    // Unknown session & unknown agent -> 404 with typed codes.
    let missing_session = get_response(&app, "/api/v1/sessions/unknown/agents").await;
    assert_eq!(missing_session.status(), StatusCode::NOT_FOUND);
    let err: serde_json::Value =
        serde_json::from_str(&response_text(missing_session).await).expect("json");
    assert_eq!(err["code"], "session_unavailable");

    for missing_uri in [
        "/api/v1/sessions/session-1/agents/agent-99/trajectory",
        "/api/v1/sessions/session-1/agents/agent-99/events",
        "/api/v1/sessions/session-1/agents/agent-99/tool-calls/call-1/output",
    ] {
        let resp = get_response(&app, missing_uri).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{missing_uri}");
        let err: serde_json::Value =
            serde_json::from_str(&response_text(resp).await).expect("json");
        assert_eq!(err["code"], "agent_unavailable", "{missing_uri}");
    }

    let missing_out = get_response(
        &app,
        "/api/v1/sessions/session-1/agents/agent-1.1/tool-calls/missing/output",
    )
    .await;
    assert_eq!(missing_out.status(), StatusCode::NOT_FOUND);
    let err: serde_json::Value =
        serde_json::from_str(&response_text(missing_out).await).expect("json");
    assert_eq!(err["code"], "tool_output_not_found");

    // Invalid / path-traversal agent IDs -> 400 invalid_agent_id.
    for bad_agent in ["%2E%2E", "agent..1", ".agent-1", "agent-1.", "bad%20id"] {
        let uri = format!("/api/v1/sessions/session-1/agents/{bad_agent}/trajectory");
        let resp = get_response(&app, &uri).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
        let err: serde_json::Value =
            serde_json::from_str(&response_text(resp).await).expect("json");
        assert_eq!(err["code"], "invalid_agent_id", "{uri}");
    }
}

#[tokio::test]
async fn tool_output_supports_json_default_and_sanitized_raw_download() {
    let app = test_router();

    let json_resp = get_response(&app, "/api/v1/sessions/session-1/tool-calls/call-1/output").await;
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
    let agent_id = SubagentId::new("agent-1.1").expect("valid agent id");
    let url = server.session_trajectory_url(&session_id);
    assert_eq!(
        url,
        format!("{}/app/sessions/session-1/trajectory", server.base_url())
    );
    assert_eq!(
        server.agent_trajectory_url(&session_id, &agent_id),
        format!(
            "{}/app/sessions/session-1/agents/agent-1.1/trajectory",
            server.base_url()
        )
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
