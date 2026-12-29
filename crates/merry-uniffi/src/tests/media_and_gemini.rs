//! Focused tests for UniFFI media primitives, multimodal streams/tools, and Gemini provider.

use super::headless_sdk::{mock_provider, sse_text_turn, sse_tool_call_turn};
use crate::*;
use axum::{Router, body::Body, extract::State, http::header, response::Response, routing::post};
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tempfile::TempDir;
use tokio::net::TcpListener;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde";
type ChatState = (Arc<Mutex<VecDeque<String>>>, Arc<Mutex<Vec<Value>>>);

fn bytes_att(data: &[u8], label: Option<&str>) -> MediaAttachmentRecord {
    MediaAttachmentRecord {
        source: MediaSourceRecord::Bytes { data: data.into() },
        media_type: Some("image/png".into()),
        filename: None,
        label: label.map(Into::into),
    }
}
fn sse(body: String) -> Response {
    let builder = Response::builder().header(header::CONTENT_TYPE, "text/event-stream");
    builder.body(Body::from(body)).unwrap()
}
async fn bind(app: Router) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    format!("http://{a}")
}
fn assert_cfg_err<T>(res: Result<T, MerryFfiError>) {
    assert!(matches!(
        res,
        Err(MerryFfiError::Diagnostic {
            domain: MerryErrorDomainKind::Config,
            ..
        })
    ));
}

#[tokio::test]
async fn media_primitives_stream_tool_media_and_session_inputs() {
    let tmp = TempDir::new().unwrap();
    let disk = tmp.path().join("disk.png");
    std::fs::write(&disk, PNG).unwrap();

    let replies = Arc::new(Mutex::new(VecDeque::from([
        sse_tool_call_turn("c1", "snap", "{}"),
        sse_text_turn("Saw media."),
        sse_text_turn("Session done."),
    ])));
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
    let chat = |State((r, b)): State<ChatState>, body: String| async move {
        b.lock().unwrap().push(serde_json::from_str(&body).unwrap());
        let next = r
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| sse_text_turn("ok"));
        sse(next)
    };
    let app = Router::new()
        .route("/chat/completions", post(chat))
        .with_state((replies, Arc::clone(&bodies)));
    let b = MerryAgentBuilder::new("uniffi-mm-all".into()).unwrap();
    b.set_provider(mock_provider(bind(app).await)).unwrap();
    let schema = r#"{"type":"object","properties":{}}"#.into();
    b.register_bridge_tool("snap".into(), "Snap".into(), schema)
        .unwrap();
    let agent = b.build_sync().unwrap();

    // 4 media primitives + fail-closed validation.
    let s1 = agent
        .media_ingest(bytes_att(PNG, Some("inline")))
        .await
        .unwrap();
    let id1 = s1.artifact_id.clone().unwrap();
    assert_eq!(s1.kind, MediaKindRecord::Image);
    assert_eq!(
        (s1.mime_type.as_str(), s1.width, s1.height),
        ("image/png", Some(1), Some(1))
    );
    let path = disk.to_string_lossy().into_owned();
    let f = MediaAttachmentRecord {
        source: MediaSourceRecord::FilePath { path },
        media_type: None,
        filename: None,
        label: None,
    };
    let id2 = agent.media_ingest(f).await.unwrap().artifact_id.unwrap();
    assert_eq!(agent.media_list().await.len(), 2);
    assert_eq!(agent.media_read_bytes(id1.clone()).await.unwrap(), PNG);
    let out = tmp.path().join("out.png");
    agent
        .media_export(id2, out.to_string_lossy().into())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), PNG);
    assert_cfg_err(agent.media_ingest(bytes_att(b"bad", None)).await);
    assert_cfg_err(agent.media_read_bytes("art_missing".into()).await);

    // Multimodal stream + bridge tool media & artifact refs.
    let atts = vec![bytes_att(PNG, None)];
    let run = agent
        .stream("Describe".into(), atts, None, None, None)
        .unwrap();
    while let Some(msg) = run.next_message().await.unwrap() {
        if let AgentRunMessage::ToolInvocations { batch_id, .. } = msg {
            let content = ToolInvocationContentRecord::Text {
                text: "captured".into(),
            };
            let item = ToolInvocationResultItem::Succeeded {
                call_id: "c1".into(),
                content,
                media: vec![bytes_att(PNG, Some("shot"))],
                artifacts: vec![id1.clone()],
            };
            let st = run.submit_tool_results(batch_id, vec![item]).await.unwrap();
            assert_eq!(st, ToolSubmissionStatus::Accepted);
        }
    }
    let res: Value = serde_json::from_str(&run.result().await.unwrap()).unwrap();
    assert_eq!(res["final_output"], "Saw media.");
    let reqs = bodies.lock().unwrap().clone();
    assert!(reqs[0].to_string().contains("data:image/png;base64,"));
    assert!(reqs[1].to_string().contains("captured"));

    // Interactive session input with attachment (blank text allowed).
    let sess = agent.start_session().unwrap();
    let only = vec![bytes_att(PNG, Some("only"))];
    sess.submit_input(String::new(), only, None).await.unwrap();
    while let Some(msg) = sess.next_message().await.unwrap() {
        if let AgentRunMessage::Event { event_json } = msg
            && event_json.contains("Session done.")
        {
            break;
        }
    }
    sess.close().await.unwrap();
    agent.close().await.unwrap();
}

#[cfg(feature = "gemini")]
#[tokio::test]
async fn gemini_provider_streams_multimodal_and_honors_thinking_budget() {
    use axum::http::HeaderMap;

    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let gem = move |h: HeaderMap, body: String| {
        let sink = Arc::clone(&sink);
        async move {
            assert_eq!(
                h.get("x-goog-api-key").and_then(|v| v.to_str().ok()),
                Some("AIza-test")
            );
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(&body).unwrap());
            let reply = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"gemini-ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
            sse(reply.into())
        }
    };
    let url = bind(Router::new().route("/v1beta/models/{action}", post(gem))).await;

    let b = MerryAgentBuilder::new("uniffi-gemini-1".into()).unwrap();
    let cfg = ProviderConfig::Gemini {
        api_key: "AIza-test".into(),
        model: "gemini-2.5-pro".into(),
        base_url: Some(url),
        thinking_budget: Some(1024),
        context_window_tokens: Some(128_000),
        proxy_policy: Some(ProxyPolicy::Disabled),
        headers: None,
        extra_body_json: None,
        files_api_enabled: Some(false),
    };
    b.set_provider(cfg).unwrap();
    let agent = b.build_sync().unwrap();
    let atts = vec![bytes_att(PNG, None)];
    let run = agent
        .stream("Inspect".into(), atts, None, None, None)
        .unwrap();
    while run.next_message().await.unwrap().is_some() {}
    let res: Value = serde_json::from_str(&run.result().await.unwrap()).unwrap();
    assert_eq!(res["final_output"], "gemini-ok");
    agent.close().await.unwrap();

    let req = &seen.lock().unwrap()[0];
    assert_eq!(
        req["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        1024
    );
    assert!(req.to_string().contains("image/png"));
}
