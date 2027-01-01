use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    routing::{get, post},
};
use futures_util::StreamExt;
use merry_core::{MediaKind, MimeType, ToolInputSchema, ToolName, ToolSpec};
use merry_llm::{
    ModelEvent as Ev, ModelInputItem as Item, ModelMessageRole as Role, ProviderErrorKind as Kind,
    *,
};
use merry_provider_gemini::{GeminiProvider, GeminiProviderConfig};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde";
const KEY: &str = "AIza-secret-test-key-9999";
type Cap = Arc<Mutex<Vec<(String, Option<String>, Option<String>, Value)>>>;

async fn spawn(app: Router) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    format!("http://{addr}")
}
fn prov(base: &str) -> GeminiProvider {
    let c = GeminiProviderConfig::new(KEY).unwrap();
    GeminiProvider::new(c.with_base_url(base).unwrap()).unwrap()
}
fn mn(s: &str) -> ModelName {
    ModelName::new(s).unwrap()
}
fn msg(r: Role, c: ModelContent) -> ModelMessage {
    ModelMessage::new(r, c).unwrap()
}
fn txt(s: &str) -> ModelContent {
    ModelContent::text(s).unwrap()
}
fn u_req(model: &str, c: ModelContent) -> ModelRequest {
    let ms = vec![msg(Role::User, c)];
    ModelRequest::new(mn(model), ms, vec![], Default::default()).unwrap()
}
async fn err_of(p: &GeminiProvider, r: ModelRequest) -> ModelError {
    p.stream_model(r, Default::default()).await.err().unwrap()
}
async fn err_kind(p: &GeminiProvider, r: ModelRequest) -> Kind {
    err_of(p, r).await.kind()
}
async fn all_ev(p: &GeminiProvider, r: ModelRequest) -> Vec<Result<Ev, ModelError>> {
    let s = p.stream_model(r, Default::default()).await.unwrap();
    s.collect().await
}

#[test]
fn config_defaults_redaction_and_model_card() {
    let c = GeminiProviderConfig::new("AIza-secret-12345678").unwrap();
    let c = c.with_model("gemini-2.5-pro").unwrap();
    let c = c.with_thinking_budget(Some(2048));
    assert_eq!(c.base_url(), "https://generativelanguage.googleapis.com");
    assert_eq!(c.model().map(ModelName::as_str), Some("gemini-2.5-pro"));
    assert_eq!(c.thinking_budget(), Some(2048));
    assert!(c.capabilities().replays_reasoning_input());
    assert_eq!(
        c.capabilities().reasoning_input_replay(),
        ReasoningInputReplay::ReplayBlocksOnly
    );
    let m = c.capabilities().media();
    let md = m.input_modalities;
    assert!(md.text && md.image && md.audio && md.video && md.pdf);
    assert!(m.supports_files_api && !m.supports_remote_urls && m.supports_tool_result_media);
    assert_eq!(m.max_inline_request_bytes, Some(20 << 20));
    assert_eq!(m.max_inline_part_bytes, Some(20 << 20));
    let dbg = format!("{c:?}");
    assert!(!dbg.contains("AIza-secret") && dbg.contains("<redacted>"));

    let mods = ModelModalities {
        text: true,
        image: true,
        ..Default::default()
    };
    let card = ModelCard {
        max_input_tokens: NonZeroU64::new(1_048_576),
        input_modalities: Some(mods),
        supports_structured_output: Some(false),
        ..Default::default()
    };
    let u = c.with_model_card(&card).with_files_api_enabled(false);
    assert_eq!(u.capabilities().max_input_tokens(), Some(1_048_576));
    assert!(!u.capabilities().supports_structured_output());
    assert!(!u.capabilities().media().supports_files_api);
    assert!(GeminiProvider::new(u).unwrap().file_store().is_none());
    assert!(GeminiProviderConfig::new(" ").is_err());
    let bad = GeminiProviderConfig::new("k").unwrap();
    assert!(bad.with_base_url("https://x.test?k=1").is_err());
}

#[tokio::test]
async fn stream_sse_multimodal_schema_thought_signature_and_tool_media() {
    let seen: Cap = Arc::default();
    let turn = Arc::new(AtomicUsize::new(0));
    let (sh, th) = (Arc::clone(&seen), Arc::clone(&turn));
    let sse_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, PNG);
    let app = Router::new().route("/v1beta/models/{action}", post(move |u: Uri, h: HeaderMap, b: Bytes| {
        let (sh, th, sse_b64) = (Arc::clone(&sh), Arc::clone(&th), sse_b64.clone());
        async move {
            let g = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(str::to_owned);
            sh.lock().unwrap().push((u.to_string(), g("x-goog-api-key"), g("x-custom"), serde_json::from_slice(&b).unwrap()));
            let sse = match th.fetch_add(1, Ordering::SeqCst) {
                0 => concat!(
                    "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"plan\"},{\"text\":\"Hi \"}]}}]}\n\n",
                    "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_1\",\"name\":\"inspect\",\"args\":{\"path\":\"a.png\"}},\"thoughtSignature\":\"sig_xyz\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":100,\"cachedContentTokenCount\":40,\"candidatesTokenCount\":12,\"thoughtsTokenCount\":8,\"totalTokenCount\":120}}\n\n",
                ).into(),
                1 => format!("data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"Done\"}},{{\"inlineData\":{{\"mimeType\":\"image/png\",\"data\":\"{sse_b64}\"}}}}]}},\"finishReason\":\"STOP\"}}],\"usageMetadata\":{{\"promptTokenCount\":150,\"candidatesTokenCount\":5,\"totalTokenCount\":155}}}}\n\n"),
                2 => "data: {\"candidates\":[{\"content\":{\"parts\":[{\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"!!!\"}}]},\"finishReason\":\"STOP\"}]}\n\n".into(),
                _ => format!("data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"inlineData\":{{\"mimeType\":\"image/png\",\"data\":\"{}\"}}}}]}},\"finishReason\":\"STOP\"}}]}}\n\n", "A".repeat(28_000_000)),
            };
            ([("content-type", "text/event-stream")], sse)
        }
    }));
    let base = spawn(app).await;
    let map = BTreeMap::from([("cachedContent".into(), json!("cachedContents/c1"))]);
    let hdrs = ProviderHeaders::new([("X-Custom", "v1")]).unwrap();
    let c = GeminiProviderConfig::new("AIza-hdr").unwrap();
    let c = c.with_base_url(&base).unwrap();
    let c = c.with_thinking_budget(Some(4096)).with_headers(hdrs);
    let p = GeminiProvider::new(c.with_extra_body(ProviderExtraBody::new(map).unwrap())).unwrap();

    let s_raw = r##"{"$schema":"https://json-schema.org/draft/2020-12/schema","$defs":{"Mode":{"const":"fast","title":"M"}},"type":"object","additionalProperties":false,"properties":{"path":{"type":["string","null"],"default":"x"},"mode":{"$ref":"#/$defs/Mode"},"tag":{"anyOf":[{"type":"string"},{"type":"null"}]}}}"##;
    let sc = ToolInputSchema::new(serde_json::from_str(s_raw).unwrap()).unwrap();
    let tool = ToolSpec::new(ToolName::new("inspect").unwrap(), "Inspect", sc).unwrap();
    let os = serde_json::from_str(r#"{"type":"object","properties":{"ok":{"type":"boolean"}}}"#);
    let sf = ModelStructuredOutputFormat::new("r", os.unwrap()).unwrap();
    let fmt = ModelResponseFormat::StructuredOutput(sf);
    let img = ModelMedia::png("a.png", PNG, 1, 1).unwrap();
    let u1 = ModelContent::user_with_media("check", vec![img.clone()]).unwrap();
    let in1 = vec![
        Item::Message(msg(Role::System, txt("Be brief"))),
        Item::Message(msg(Role::User, u1)),
    ];
    let mut om = ModelModalities::default();
    (om.text, om.image) = (true, true);
    let g1 = GenerationConfig::default().with_output_modalities(om);
    let r1 = ModelRequest::new_with_input_and_stable_prefix_and_response_format(
        mn("gemini-2.5-pro"),
        in1,
        vec![tool.clone()],
        g1,
        1,
        Some(fmt),
    )
    .unwrap();
    let evs = all_ev(&p, r1).await;
    let has = |f: fn(&Ev) -> bool| evs.iter().any(|e| e.as_ref().is_ok_and(f));
    assert!(has(
        |e| matches!(e, Ev::ReasoningTextDelta { delta } if delta == "plan")
    ));
    assert!(has(
        |e| matches!(e, Ev::OutputTextDelta { delta } if delta == "Hi ")
    ));
    assert!(has(
        |e| matches!(e, Ev::ToolCallRequested { call } if call.id().as_str() == "fc_1")
    ));
    let Some(Ok(Ev::Completed { response })) = evs.last() else {
        panic!("no completed")
    };
    let u = response.usage().unwrap();
    assert_eq!(response.finish_reason(), FinishReason::ToolCalls);
    assert_eq!(u.input_tokens(), 100);
    assert_eq!(u.cached_input_tokens(), Some(40));
    assert_eq!(u.output_tokens(), 20);
    assert_eq!(u.reasoning_output_tokens(), Some(8));

    let cid = ModelToolCallId::new("fc_1").unwrap();
    let args = ToolArguments::new(Map::from_iter([("path".into(), json!("a.png"))]));
    let call = ModelToolCall::new(cid.clone(), ToolName::new("inspect").unwrap(), args);
    let ok = ModelToolResultContent::text("ok").unwrap();
    let res = ModelToolResult::succeeded(cid, ok).with_media(vec![img]);
    let in2 = vec![
        Item::Message(msg(Role::User, txt("go"))),
        Item::ToolCall(call),
        Item::ToolResult(res),
    ];
    let g2 = GenerationConfig::default().with_tool_choice(ToolChoice::None);
    let m_pro = mn("gemini-2.5-pro");
    let r2 = ModelRequest::new_with_input_and_stable_prefix(m_pro, in2, vec![tool], g2, 0).unwrap();
    let ev2 = all_ev(&p, r2).await;
    let Some(Ok(Ev::Completed { response: resp2 })) = ev2.last() else {
        panic!("turn 2 incomplete")
    };
    let Some(Ok(Ev::OutputMedia { media: m })) =
        ev2.iter().find(|e| matches!(e, Ok(Ev::OutputMedia { .. })))
    else {
        panic!("output media")
    };
    let meta = (m.mime_type.as_str(), m.width, m.height);
    assert_eq!(meta, ("image/png", Some(1), Some(1)));
    assert_eq!(resp2.finish_reason(), FinishReason::Stop);
    assert_eq!(resp2.output_media().count(), 1);
    let am = ModelContent::from_parts(vec![ModelContentPart::Media { media: m.clone() }]).unwrap();
    let ms3 = vec![msg(Role::Assistant, am)];
    let r3 = ModelRequest::new(mn("gemini-2.5-pro"), ms3, vec![], Default::default()).unwrap();
    let ev3 = all_ev(&p, r3).await;
    assert!(
        ev3.iter()
            .any(|e| matches!(e, Err(err) if err.kind() == Kind::Protocol))
    );
    let ev4 = all_ev(&p, u_req("gemini-2.5-pro", txt("oversized"))).await;
    assert!(ev4.iter().any(|e| matches!(e, Err(err) if err.kind() == Kind::Protocol && err.message().contains("20 MiB"))));

    let cap = seen.lock().unwrap().clone();
    let (p0, b0, b1, m2) = (&cap[0], &cap[0].3, &cap[1].3, &cap[2].3["contents"][1]);
    let ep = "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse";
    assert_eq!(p0.0, ep);
    assert_eq!(p0.1.as_deref(), Some("AIza-hdr"));
    assert_eq!(p0.2.as_deref(), Some("v1"));
    assert_eq!(b0["cachedContent"], "cachedContents/c1");
    let gc = &b0["generationConfig"];
    assert_eq!(gc["responseMimeType"], "application/json");
    assert_eq!(gc["responseModalities"], json!(["TEXT", "IMAGE"]));
    assert_eq!(gc["thinkingConfig"]["thinkingBudget"], 4096);
    assert_eq!(m2["role"], "model");
    assert_eq!(m2["parts"][0]["inlineData"]["mimeType"], "image/png");
    let par = &b0["tools"][0]["functionDeclarations"][0]["parameters"];
    assert!(par["$schema"].is_null() && par["additionalProperties"].is_null());
    assert!(par["$defs"].is_null());
    assert_eq!(par["properties"]["path"]["nullable"], true);
    assert_eq!(par["properties"]["mode"]["enum"], json!(["fast"]));
    assert_eq!(par["properties"]["tag"]["nullable"], true);
    assert_eq!(b1["contents"][1]["parts"][0]["thoughtSignature"], "sig_xyz");
    let fr = &b1["contents"][2]["parts"][0]["functionResponse"];
    assert_eq!(fr["parts"][0]["inlineData"]["mimeType"], "image/png");
    assert_eq!(b1["toolConfig"]["functionCallingConfig"]["mode"], "NONE");

    let png = MimeType::new("image/png").unwrap();
    let rem = ModelMedia::remote_url(png, "r.png", "https://example.test/a.png".into()).unwrap();
    let bc = ModelContent::user_with_media("hi", vec![rem]).unwrap();
    let k = err_kind(&p, u_req("gemini-2.5-pro", bc)).await;
    assert_eq!(k, Kind::InvalidRequest);
}

#[tokio::test]
async fn http_error_classifications_and_cancellation() {
    let app = Router::new().route("/v1beta/models/{action}", post(|u: Uri| async move {
        let p = u.path();
        if p.contains("m413") {
            (StatusCode::PAYLOAD_TOO_LARGE, r#"{"error":{"code":413,"message":"too big"}}"#).into_response()
        } else if p.contains("m404") {
            (StatusCode::NOT_FOUND, r#"{"error":{"code":404,"message":"File files/abc-123 not found","status":"NOT_FOUND"}}"#).into_response()
        } else if p.contains("m403f") {
            (StatusCode::FORBIDDEN, r#"{"error":{"code":403,"message":"No access to File files/abc-123","status":"PERMISSION_DENIED"}}"#).into_response()
        } else if p.contains("m403k") {
            (StatusCode::FORBIDDEN, r#"{"error":{"code":403,"message":"API key not valid","status":"PERMISSION_DENIED"}}"#).into_response()
        } else if p.contains("m429") {
            (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3")], r#"{"error":{"code":429,"message":"rate limit"}}"#).into_response()
        } else {
            ([("content-type", "text/event-stream")], "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"x\"}]}}]}\n\n").into_response()
        }
    }));
    let base = spawn(app).await;
    let p = prov(&base);
    let pdf = MimeType::new("application/pdf").unwrap();
    let uri = Some(format!("{base}/v1beta/files/abc-123"));
    let (sha, fid, sc) = ("a".repeat(64), "files/abc-123".into(), "s".into());
    let mf = ModelMedia::provider_file(pdf, "d.pdf", sha, 128, fid, uri, sc).unwrap();
    let fc = ModelContent::user_with_media("r", vec![mf]).unwrap();
    assert_eq!(
        err_kind(&p, u_req("m413", txt("x"))).await,
        Kind::PayloadTooLarge
    );
    assert_eq!(
        err_kind(&p, u_req("m404", fc.clone())).await,
        Kind::FileNotFound
    );
    assert_eq!(
        err_kind(&p, u_req("m403f", fc.clone())).await,
        Kind::FileNotFound
    );
    assert_eq!(err_kind(&p, u_req("m403k", fc)).await, Kind::Authentication);
    let e429 = err_of(&p, u_req("m429", txt("x"))).await;
    assert_eq!(e429.kind(), Kind::RateLimited);
    assert_eq!(e429.retry_after(), Some(Duration::from_secs(3)));
    let eof = all_ev(&p, u_req("meof", txt("x"))).await;
    assert!(
        eof.iter()
            .any(|e| matches!(e, Err(err) if err.kind() == Kind::Unavailable))
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    let ctx = ModelStreamContext::new(cancel);
    let cerr = p.stream_model(u_req("m429", txt("x")), ctx).await.err();
    assert!(matches!(cerr, Some(ModelError::Cancelled)));
}

#[tokio::test]
async fn resumable_file_upload_polls_processing_and_guards_origin() {
    #[derive(Clone, Default)]
    struct St {
        polls: Arc<AtomicUsize>,
        data: Arc<Mutex<Vec<u8>>>,
        mode: Arc<Mutex<&'static str>>,
    }
    let st = St::default();
    let app = Router::new()
        .route("/upload/v1beta/files", post(|State(s): State<St>, h: HeaderMap, u: Uri| async move {
            assert!(u.query().is_none() && h["x-goog-api-key"] == KEY && h["x-goog-upload-command"] == "start");
            let loc = if *s.mode.lock().unwrap() == "xorigin" { "https://evil.example/up" } else { "/upload/s?id=1" };
            (StatusCode::OK, [("x-goog-upload-url", loc)], "")
        }))
        .route("/upload/s", post(|State(s): State<St>, h: HeaderMap, body: Bytes| async move {
            assert_eq!(h["x-goog-upload-command"], "upload, finalize");
            *s.data.lock().unwrap() = body.to_vec();
            let st_s = if *s.mode.lock().unwrap() == "fail" { "FAILED" } else { "PROCESSING" };
            axum::Json(json!({ "file": { "name": "files/vid-42", "uri": "https://ex.test/v1beta/files/vid-42", "mimeType": "video/mp4", "state": st_s, "error": { "message": "corrupt stream" } } }))
        }))
        .route("/v1beta/files/{id}", get(|State(s): State<St>| async move {
            let st_s = if s.polls.fetch_add(1, Ordering::SeqCst) == 0 { "PROCESSING" } else { "ACTIVE" };
            axum::Json(json!({ "name": "files/vid-42", "uri": "https://ex.test/v1beta/files/vid-42", "mimeType": "video/mp4", "state": st_s, "expirationTime": "2026-12-31T06:34:45.250Z" }))
        }))
        .with_state(st.clone());

    let base = spawn(app).await;
    let store = prov(&base).file_store().unwrap();
    let mp4 = MimeType::new("video/mp4").unwrap();
    let bin = MimeType::new("application/octet-stream").unwrap();
    assert!(store.supports_media(MediaKind::Video, &mp4));
    assert!(!store.supports_media(MediaKind::Binary, &bin));

    let tmp = tempfile::NamedTempFile::new().unwrap();
    let payload = b"\x00\x00\x00\x18ftypmp42hello-video";
    std::fs::write(tmp.path(), payload).unwrap();
    let req = ProviderFileUploadRequest {
        mime_type: mp4,
        filename: Some("clip.mp4".into()),
        byte_len: payload.len() as u64,
        sha256: "b".repeat(64),
        source: ProviderFileUploadSource::FilePath(tmp.path().to_path_buf()),
    };
    let tok = CancellationToken::new();
    let h = store.upload_file(req.clone(), tok.clone()).await.unwrap();
    assert_eq!(h.file_id, "vid-42");
    assert_eq!(h.expires_at_epoch_ms, Some(1_798_698_885_250));
    assert!(h.is_expired_at(1_798_698_885_250) && !h.is_expired_at(1_798_698_885_249));
    assert_eq!(st.data.lock().unwrap().as_slice(), payload);
    assert_eq!(st.polls.load(Ordering::SeqCst), 2);

    *st.mode.lock().unwrap() = "xorigin";
    let xe = store
        .upload_file(req.clone(), tok.clone())
        .await
        .unwrap_err();
    assert_eq!(xe.kind(), Kind::Protocol);
    *st.mode.lock().unwrap() = "fail";
    let src = ProviderFileUploadSource::Bytes(Arc::from(&payload[..]));
    let breq = ProviderFileUploadRequest { source: src, ..req };
    let ferr = store.upload_file(breq, tok).await.unwrap_err();
    assert_eq!(ferr.kind(), Kind::InvalidRequest);
    assert!(ferr.message().contains("corrupt stream"));
}

#[tokio::test]
async fn model_catalog_paginates_filters_and_uses_header_auth() {
    let app = Router::new().route("/v1beta/models", get(|h: HeaderMap, u: Uri| async move {
        let q = u.query().unwrap_or("");
        assert!(h["x-goog-api-key"] == KEY && !q.contains("key="));
        if q.contains("pageToken=p2") {
            axum::Json(json!({ "models": [{ "name": "models/gemini-2.5-flash", "displayName": "Gemini 2.5 Flash", "inputTokenLimit": 1048576, "outputTokenLimit": 65536, "thinking": true, "supportedGenerationMethods": ["generateContent"] }] }))
        } else {
            axum::Json(json!({ "models": [{ "name": "models/gemini-2.5-pro", "inputTokenLimit": 2097152, "supportedGenerationMethods": ["generateContent"] }, { "name": "models/text-embedding-004", "supportedGenerationMethods": ["embedContent"] }], "nextPageToken": "p2" }))
        }
    }));
    let base = spawn(app).await;
    let tok = CancellationToken::new();
    let cat = prov(&base).list_models(tok).await.unwrap();
    let ids: Vec<_> = cat.models().iter().map(|m| m.id().as_str()).collect();
    assert_eq!(ids, vec!["gemini-2.5-flash", "gemini-2.5-pro"]);
    let card = cat.models()[0].card().unwrap();
    assert_eq!(card.display_name.as_deref(), Some("Gemini 2.5 Flash"));
    assert_eq!(card.max_input_tokens.map(NonZeroU64::get), Some(1_048_576));
    assert!(card.reasoning.as_ref().is_some_and(|r| r.supported));
}

#[tokio::test]
async fn gemini_labels_multi_image_user_messages_and_tool_results_without_text_inside_fn_resp_parts()
 {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sh = Arc::clone(&seen);
    let ok_sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let app = Router::new().route(
        "/v1beta/models/{action}",
        post(move |b: Bytes| {
            let sh = Arc::clone(&sh);
            async move {
                sh.lock().unwrap().push(serde_json::from_slice(&b).unwrap());
                ([("content-type", "text/event-stream")], ok_sse)
            }
        }),
    );
    let p = prov(&spawn(app).await);
    let img_a = ModelMedia::png("a.png", PNG, 1, 1).unwrap();
    let img_b = ModelMedia::png("b.png", PNG, 1, 1).unwrap();

    // 1. Raw `from_parts` user message + assistant media replay: user parts get `<image name=...>`,
    //    `model` role replay does NOT get a prepended label.
    let raw_user = ModelContent::from_parts(vec![
        ModelContentPart::Media {
            media: img_a.clone(),
        },
        ModelContentPart::Media {
            media: img_b.clone(),
        },
        ModelContentPart::Text {
            text: "compare".into(),
        },
    ])
    .unwrap();
    let asst_media = ModelContent::from_parts(vec![ModelContentPart::Media {
        media: img_a.clone(),
    }])
    .unwrap();
    let r_raw = ModelRequest::new(
        mn("gemini-2.5-pro"),
        vec![msg(Role::User, raw_user), msg(Role::Assistant, asst_media)],
        vec![],
        Default::default(),
    )
    .unwrap();
    let _ = all_ev(&p, r_raw).await;

    // 2. `user_with_media` already carries `<image name=...>`: must not duplicate labels.
    let framed =
        ModelContent::user_with_media("check", vec![img_a.clone(), img_b.clone()]).unwrap();
    let _ = all_ev(&p, u_req("gemini-2.5-pro", framed)).await;

    // 3. Tool result with 2 images + tool result without media.
    let c1 = ModelToolCall::new(
        ModelToolCallId::new("fc_multi").unwrap(),
        ToolName::new("shot").unwrap(),
        ToolArguments::new(Map::new()),
    );
    let c2 = ModelToolCall::new(
        ModelToolCallId::new("fc_text").unwrap(),
        ToolName::new("stat").unwrap(),
        ToolArguments::new(Map::new()),
    );
    let tr1 = ModelToolResult::succeeded(
        c1.id().clone(),
        ModelToolResultContent::text("captured").unwrap(),
    )
    .with_media(vec![img_a, img_b]);
    let tr2 =
        ModelToolResult::succeeded(c2.id().clone(), ModelToolResultContent::text("ok").unwrap());
    let r_tool = ModelRequest::new_with_input_and_stable_prefix(
        mn("gemini-2.5-pro"),
        vec![
            Item::Message(msg(Role::User, txt("run"))),
            Item::ToolCall(c1),
            Item::ToolCall(c2),
            Item::ToolResult(tr1),
            Item::ToolResult(tr2),
        ],
        vec![],
        Default::default(),
        0,
    )
    .unwrap();
    let _ = all_ev(&p, r_tool).await;

    let cap = seen.lock().unwrap().clone();
    let raw_parts = cap[0]["contents"][0]["parts"].as_array().unwrap();
    assert_eq!(raw_parts.len(), 5);
    assert_eq!(raw_parts[0]["text"], "<image name=a.png>");
    assert_eq!(raw_parts[1]["inlineData"]["mimeType"], "image/png");
    assert_eq!(raw_parts[2]["text"], "<image name=b.png>");
    assert_eq!(raw_parts[3]["inlineData"]["mimeType"], "image/png");
    assert_eq!(raw_parts[4]["text"], "compare");
    let asst_parts = cap[0]["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(asst_parts.len(), 1);
    assert_eq!(asst_parts[0]["inlineData"]["mimeType"], "image/png");

    let framed_parts = cap[1]["contents"][0]["parts"].as_array().unwrap();
    assert_eq!(
        framed_parts
            .iter()
            .filter(|pt| pt["text"] == "<image name=a.png>")
            .count(),
        1
    );
    assert_eq!(
        framed_parts
            .iter()
            .filter(|pt| pt["text"] == "<image name=b.png>")
            .count(),
        1
    );

    let tool_user_parts = cap[2]["contents"][2]["parts"].as_array().unwrap();
    assert_eq!(tool_user_parts.len(), 3);
    let fr_parts = tool_user_parts[0]["functionResponse"]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(fr_parts.len(), 2);
    assert!(fr_parts.iter().all(|pt| pt.get("text").is_none()));
    assert_eq!(fr_parts[0]["inlineData"]["mimeType"], "image/png");
    assert_eq!(fr_parts[1]["inlineData"]["mimeType"], "image/png");
    assert_eq!(
        tool_user_parts[1]["text"],
        "Attached media for fc_multi: <image name=a.png>, <image name=b.png>"
    );
    assert_eq!(tool_user_parts[2]["functionResponse"]["id"], "fc_text");
}

async fn spawn_capture(sse: &'static str) -> (String, Arc<Mutex<Vec<Value>>>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sh = Arc::clone(&seen);
    let app = Router::new().route(
        "/v1beta/models/{action}",
        post(move |b: Bytes| {
            let sh = Arc::clone(&sh);
            async move {
                sh.lock().unwrap().push(serde_json::from_slice(&b).unwrap());
                ([("content-type", "text/event-stream")], sse)
            }
        }),
    );
    (spawn(app).await, seen)
}

fn call_and_result(id: &str, name: &str, out: &str) -> (ModelToolCall, ModelToolResult) {
    let cid = ModelToolCallId::new(id).unwrap();
    let c = ModelToolCall::new(
        cid.clone(),
        ToolName::new(name).unwrap(),
        ToolArguments::new(Map::new()),
    );
    let r = ModelToolResult::succeeded(cid, ModelToolResultContent::text(out).unwrap());
    (c, r)
}

#[tokio::test]
async fn gemini_replays_persisted_thought_signature_without_in_memory_cache_and_maps_gemini3_thinking_level()
 {
    let fc_sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_persist\",\"name\":\"lookup\",\"args\":{}},\"thoughtSignature\":\"sig_durable_1\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let ok_sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let (b1, _) = spawn_capture(fc_sse).await;
    let ev1 = all_ev(&prov(&b1), u_req("gemini-3-pro", txt("find"))).await;
    let Some(Ok(Ev::Completed { response })) = ev1.last() else {
        panic!("turn 1 incomplete")
    };
    assert_eq!(
        response.reasoning_replay(),
        &[ReasoningReplayBlock::ToolCallSignature {
            call_id: ModelToolCallId::new("fc_persist").unwrap(),
            signature: "sig_durable_1".into(),
        }]
    );

    // Fresh provider simulates cold restart (empty ThoughtSignatureCache).
    let (b2, seen) = spawn_capture(ok_sse).await;
    let cold = prov(&b2);
    let (call, tr) = call_and_result("fc_persist", "lookup", "found");
    let replay =
        ModelReasoning::with_replay_blocks("", response.reasoning_replay().to_vec()).unwrap();
    let req = ModelRequest::new_with_input_and_stable_prefix(
        mn("gemini-3-pro"),
        vec![
            Item::Message(msg(Role::User, txt("find"))),
            Item::Reasoning(replay),
            Item::ToolCall(call),
            Item::ToolResult(tr),
        ],
        vec![],
        Default::default(),
        0,
    )
    .unwrap();
    let _ = all_ev(&cold, req).await;

    let cases = [
        (
            "gemini-3-flash",
            "minimal",
            json!({ "includeThoughts": true, "thinkingLevel": "MINIMAL" }),
        ),
        (
            "gemini-3-pro",
            "low",
            json!({ "includeThoughts": true, "thinkingLevel": "LOW" }),
        ),
        (
            "gemini-3.1-pro-preview",
            "medium",
            json!({ "includeThoughts": true, "thinkingLevel": "MEDIUM" }),
        ),
        (
            "models/gemini-3-pro",
            "xhigh",
            json!({ "includeThoughts": true, "thinkingLevel": "HIGH" }),
        ),
        (
            "gemini-2.5-pro",
            "medium",
            json!({ "includeThoughts": true, "thinkingBudget": 8192 }),
        ),
    ];
    for (model, effort, _) in &cases {
        let g = GenerationConfig::default()
            .with_reasoning_effort(Some(ReasoningEffort::new(effort).unwrap()));
        let r = ModelRequest::new(mn(model), vec![msg(Role::User, txt("hi"))], vec![], g).unwrap();
        let _ = all_ev(&cold, r).await;
    }
    let cfg = GeminiProviderConfig::new(KEY)
        .unwrap()
        .with_base_url(&b2)
        .unwrap()
        .with_thinking_budget(Some(2048));
    let g = GenerationConfig::default()
        .with_reasoning_effort(Some(ReasoningEffort::new("high").unwrap()));
    let r = ModelRequest::new(
        mn("gemini-3-pro"),
        vec![msg(Role::User, txt("hi"))],
        vec![],
        g,
    )
    .unwrap();
    let _ = all_ev(&GeminiProvider::new(cfg).unwrap(), r).await;

    let cap = seen.lock().unwrap().clone();
    assert_eq!(
        cap[0]["contents"][1]["parts"][0]["thoughtSignature"],
        "sig_durable_1"
    );
    for (i, (_, _, expected)) in cases.iter().enumerate() {
        assert_eq!(&cap[i + 1]["generationConfig"]["thinkingConfig"], expected);
    }
    assert_eq!(
        cap[6]["generationConfig"]["thinkingConfig"],
        json!({ "includeThoughts": true, "thinkingBudget": 2048 })
    );
}

#[tokio::test]
async fn cross_provider_replay_ignores_foreign_reasoning_blocks() {
    let ok_sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let (base, seen) = spawn_capture(ok_sse).await;
    let (c_foreign, r_foreign) = call_and_result("fc_foreign", "read", "r1");
    let (c_gem, r_gem) = call_and_result("fc_gem", "write", "r2");
    let foreign_only = ModelReasoning::with_replay_blocks(
        "foreign reasoning text",
        vec![
            ReasoningReplayBlock::SignedThinking {
                text: "anth".into(),
                signature: "sig_anth".into(),
            },
            ReasoningReplayBlock::RedactedThinking {
                data: "redacted_payload".into(),
            },
            ReasoningReplayBlock::EncryptedReasoning {
                id: Some("rs_1".into()),
                summary: vec!["oai".into()],
                encrypted_content: "enc_oai".into(),
            },
        ],
    )
    .unwrap();
    let mixed = ModelReasoning::with_replay_blocks(
        "",
        vec![
            ReasoningReplayBlock::EncryptedReasoning {
                id: None,
                summary: vec![],
                encrypted_content: "enc_oai_2".into(),
            },
            ReasoningReplayBlock::ToolCallSignature {
                call_id: c_gem.id().clone(),
                signature: "sig_gem_2".into(),
            },
        ],
    )
    .unwrap();
    let req = ModelRequest::new_with_input_and_stable_prefix(
        mn("gemini-2.5-pro"),
        vec![
            Item::Message(msg(Role::User, txt("start"))),
            Item::Reasoning(foreign_only),
            Item::ToolCall(c_foreign),
            Item::ToolResult(r_foreign),
            Item::Reasoning(mixed),
            Item::ToolCall(c_gem),
            Item::ToolResult(r_gem),
        ],
        vec![],
        Default::default(),
        0,
    )
    .unwrap();
    let evs = all_ev(&prov(&base), req).await;
    assert!(matches!(
        evs.last(),
        Some(Ok(Ev::Completed { response })) if response.finish_reason() == FinishReason::Stop
    ));

    let body = seen.lock().unwrap()[0].clone();
    let raw = body.to_string();
    for leaked in [
        "foreign reasoning text",
        "sig_anth",
        "redacted_payload",
        "enc_oai",
    ] {
        assert!(!raw.contains(leaked), "leaked {leaked}");
    }
    let contents = body["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 5);
    assert!(contents[1]["parts"][0].get("thoughtSignature").is_none());
    assert_eq!(contents[3]["parts"][0]["thoughtSignature"], "sig_gem_2");
}

#[tokio::test]
async fn gemini_classify_context_length_exceeded() {
    for (body, expected) in [
        (
            json!({"error":{"code":400,"status":"INVALID_ARGUMENT","message":"The input token count (1500000) exceeds the maximum number of tokens allowed (1048576)."}}),
            Kind::ContextLengthExceeded,
        ),
        (
            json!({"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Invalid input token count for model."}}),
            Kind::ContextLengthExceeded,
        ),
        (
            json!({"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Invalid JSON payload received."}}),
            Kind::InvalidRequest,
        ),
    ] {
        let payload = body.to_string();
        let app = Router::new().route(
            "/v1beta/models/{m}",
            post(move || {
                let payload = payload.clone();
                async move { (StatusCode::BAD_REQUEST, payload) }
            }),
        );
        let base = spawn(app).await;
        let kind = err_kind(&prov(&base), u_req("gemini-2.5-pro", txt("hi"))).await;
        assert_eq!(kind, expected, "body={body}");
    }
}
