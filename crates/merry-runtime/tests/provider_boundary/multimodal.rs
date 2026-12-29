use crate::support::{
    models::{completed_outputs_event, completed_text_event, model_name},
    runtime::session_id,
    tools::test_tool_spec,
};
use futures_util::StreamExt;
use merry_core::{media::probe_image_dimensions, *};
use merry_llm::{
    provider_support::{build_provider_scope, validate_file_id_segment},
    testing::FakeModelProvider,
    *,
};
use merry_runtime::*;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

fn png_32x16() -> Vec<u8> {
    b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x20\x00\x00\x00\x10\x08\x02\x00\x00\x00"
        .to_vec()
}
fn pdf_in() -> UserMediaInput {
    let m = MimeType::new("application/pdf").unwrap();
    UserMediaInput::from_bytes("spec.pdf", m, b"%PDF-1.7\nbody".as_slice()).unwrap()
}
async fn run_step(rt: &Runtime, input: StepInput) -> Vec<RuntimeJournalEvent> {
    rt.step(input, StepContext::default())
        .unwrap()
        .collect()
        .await
}
fn txt(text: &str) -> StepInput {
    StepInput::user_text(text).unwrap()
}
fn msg_in(text: &str, media: Vec<UserMediaInput>) -> StepInput {
    StepInput::from_user_messages([UserMessageInput::new(text, media).unwrap()]).unwrap()
}
fn first_file_id(r: &ModelRequest) -> Option<&str> {
    r.input().iter().find_map(|i| match i {
        ModelInputItem::Message(m) => m.content().media().next().and_then(|mm| match &mm.source {
            ModelMediaSource::ProviderFile { file_id, .. } => Some(file_id.as_str()),
            _ => None,
        }),
        _ => None,
    })
}

#[derive(Debug, Default)]
struct CountingFiles(AtomicUsize);
impl ModelFileStore for CountingFiles {
    fn provider_scope(&self) -> String {
        build_provider_scope("test", "https://api.example.test/", None, Some("s"))
    }
    fn supports_media(&self, _: MediaKind, _: &MimeType) -> bool {
        true
    }
    fn upload_file<'a>(
        &'a self,
        req: ProviderFileUploadRequest,
        _: CancellationToken,
    ) -> ModelProviderFuture<'a, Result<ProviderFileHandle, ModelError>> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        let scope = self.provider_scope();
        Box::pin(async move {
            Ok(ProviderFileHandle {
                provider_scope: scope,
                file_id: format!("file-{n}"),
                file_uri: Some(format!("https://files.example.test/file-{n}")),
                mime_type: req.mime_type,
                byte_len: req.byte_len,
                expires_at_epoch_ms: None,
            })
        })
    }
}

fn files_prov(
    turns: Vec<Vec<Result<ModelEvent, ModelError>>>,
    files: &Arc<CountingFiles>,
    supports_assistant_media: bool,
) -> FakeModelProvider {
    let media_caps = MediaCapabilities {
        input_modalities: ModelModalities {
            text: true,
            image: true,
            pdf: true,
            ..Default::default()
        },
        supports_files_api: true,
        supports_tool_result_media: true,
        supports_assistant_media,
        ..Default::default()
    };
    let caps = ModelCapabilities::new(true, true, false, true, None, None)
        .unwrap()
        .with_media(media_caps);
    FakeModelProvider::with_turns_and_capabilities(turns, caps).with_file_store(files.clone())
}

async fn resume_counting(
    store: Arc<FileSessionStore>,
    sid: SessionId,
    prov: Option<FakeModelProvider>,
) -> (Runtime, Arc<AtomicUsize>) {
    let reads = Arc::new(AtomicUsize::new(0));
    let blobs = Arc::new(CountingBlobs(store.media_blobs().unwrap(), reads.clone()));
    let mut b = Runtime::builder(sid).media_blob_store(blobs);
    if let Some(p) = prov {
        b = b.model_provider(Arc::new(p), model_name());
    }
    (b.resume_from_store(store).await.unwrap(), reads)
}

#[tokio::test]
async fn upload_once_dedup_prefix_hash_and_404_recovery() {
    let files = Arc::new(CountingFiles::default());
    let turns = vec![
        vec![Ok(completed_text_event("t1"))],
        vec![Ok(completed_text_event("t2"))],
        vec![Err(ModelError::provider(
            ProviderErrorKind::FileNotFound,
            "404",
        ))],
        vec![Ok(completed_text_event("t3 ok"))],
    ];
    let prov = files_prov(turns, &files, false);
    let rt = Runtime::builder(session_id("mm-up"))
        .model_provider(Arc::new(prov.clone()), model_name())
        .build()
        .unwrap();
    run_step(&rt, msg_in("read", vec![pdf_in()])).await;
    run_step(&rt, txt("next")).await;
    let ev3 = run_step(&rt, txt("after 404")).await;
    assert!(ev3.iter().any(|e| matches!(&e.payload, RuntimeJournalPayload::AssistantOutputRecorded { text } if text == "t3 ok")));
    assert_eq!(files.0.load(Ordering::SeqCst), 2);
    let reqs = prov.recorded_requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[0].stable_prefix_hash(), reqs[1].stable_prefix_hash());
    assert_eq!(
        (
            first_file_id(&reqs[0]),
            first_file_id(&reqs[1]),
            first_file_id(&reqs[3])
        ),
        (Some("file-1"), Some("file-1"), Some("file-2"))
    );
}

#[derive(Debug)]
struct CountingBlobs(Arc<dyn MediaBlobStore>, Arc<AtomicUsize>);
type BFut<'a, T> = MediaStoreFuture<'a, Result<T, SessionStoreError>>;
impl MediaBlobStore for CountingBlobs {
    fn put_bytes<'a>(
        &'a self,
        i: &'a SessionId,
        k: &'a SessionBlobKey,
        b: &'a [u8],
    ) -> BFut<'a, ()> {
        self.0.put_bytes(i, k, b)
    }
    fn get_bytes<'a>(
        &'a self,
        i: &'a SessionId,
        k: &'a SessionBlobKey,
    ) -> BFut<'a, Option<Vec<u8>>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.get_bytes(i, k)
    }
    fn delete<'a>(&'a self, i: &'a SessionId, k: &'a SessionBlobKey) -> BFut<'a, ()> {
        self.0.delete(i, k)
    }
    fn local_path(&self, i: &SessionId, k: &SessionBlobKey) -> Option<PathBuf> {
        self.0.local_path(i, k)
    }
}

#[tokio::test]
async fn lazy_resume_media_handle_file_probe_and_legacy_images() {
    let dir = tempfile::tempdir().unwrap();
    let png = png_32x16();
    let src = dir.path().join("sample.png");
    std::fs::write(&src, &png).unwrap();

    assert_eq!(
        probe_image_dimensions(
            &MimeType::new("image/gif").unwrap(),
            b"GIF89a\x04\x00\x08\x00"
        ),
        Some((4, 8))
    );
    assert!(
        validate_file_id_segment("file_1:a").is_ok() && validate_file_id_segment("../x").is_err()
    );
    let card = ModelCard {
        input_modalities: Some(ModelModalities {
            text: true,
            image: true,
            ..Default::default()
        }),
        supports_structured_output: Some(true),
        ..Default::default()
    };
    let folded = ModelCapabilities::default().with_model_card(&card);
    assert!(folded.supports_structured_output() && folded.media().input_modalities.image);

    let input = UserMediaInput::from_file_path("[Image #1]", &src, None).unwrap();
    assert_eq!((input.width, input.height), (Some(32), Some(16)));

    let store = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let sid = session_id("mm-lazy");
    let rt = Runtime::builder(sid.clone())
        .session_store(store.clone())
        .open()
        .await
        .unwrap();
    let art_id = rt.media().ingest(input).await.unwrap().artifact_id.unwrap();
    assert_eq!(rt.media().list().await.len(), 1);
    assert_eq!(
        rt.media().read_bytes(&art_id).await.unwrap().as_ref(),
        png.as_slice()
    );
    let dest = dir.path().join("out.png");
    rt.media().export(&art_id, &dest).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), png);
    rt.save_session().await.unwrap();
    drop(rt);

    let (resumed, reads) = resume_counting(store.clone(), sid, None).await;
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(
        resumed.media().read_bytes(&art_id).await.unwrap().as_ref(),
        png.as_slice()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    let leg_sid = session_id("mm-legacy");
    let sha = sha256_hex(&png);
    store
        .put_blob(
            &leg_sid,
            &SessionBlobKey::new(format!("images/{sha}.png")).unwrap(),
            &png,
        )
        .await
        .unwrap();
    let j = format!(
        "{{\"type\":\"header\",\"format_version\":1,\"session_id\":\"mm-legacy\"}}\n\
         {{\"type\":\"commit\",\"items\":[{{\"type\":\"user_message\",\"id\":0,\"model_turn_id\":1,\
         \"text\":\"hi [Image #1]\",\"origin\":\"external_user\",\"images\":[{{\"id\":\"{sha}\",\
         \"label\":\"[Image #1]\",\"width\":32,\"height\":16}}]}}],\"state\":{{\"next_sequence\":1,\
         \"session_started\":true,\"next_item_id\":1,\"next_model_turn_id\":2,\
         \"model_turns\":[{{\"id\":1,\"status\":\"completed\"}}]}}}}\n"
    );
    std::fs::write(dir.path().join("sessions/mm-legacy/journal.jsonl"), j).unwrap();
    let lprov = FakeModelProvider::new(vec![Ok(completed_text_event("saw"))]);
    let (lrt, lreads) = resume_counting(store, leg_sid, Some(lprov.clone())).await;
    assert_eq!(lreads.load(Ordering::SeqCst), 0);
    run_step(&lrt, txt("next")).await;
    assert_eq!(lreads.load(Ordering::SeqCst), 1);
    assert!(
        lprov.recorded_requests()[0]
            .input()
            .iter()
            .any(|i| matches!(i, ModelInputItem::Message(m) if m.content().has_media()))
    );
}

struct PdfToPng;
impl MediaProcessor for PdfToPng {
    fn adapt_for_model<'a>(
        &'a self,
        m: &'a StoredMediaRef,
        l: &'a dyn MediaBytesLoader,
        c: &'a MediaCapabilities,
        tok: CancellationToken,
    ) -> MediaStoreFuture<'a, Result<AdaptedMedia, RuntimeError>> {
        Box::pin(async move {
            if m.summary.mime_type.as_str() == "application/pdf"
                && !c.input_modalities.pdf
                && c.input_modalities.image
            {
                return Ok(AdaptedMedia::Deliver(vec![
                    ModelMedia::png("p1.png", png_32x16(), 32, 16).unwrap(),
                ]));
            }
            DefaultMediaProcessor.adapt_for_model(m, l, c, tok).await
        })
    }
}

struct ShotTool;
impl ToolExecutor for ShotTool {
    fn execute<'a>(
        &'a self,
        _: PendingToolCall,
        _: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let img = UserMediaInput::png("shot.png", png_32x16(), 32, 16).unwrap();
            Ok(ToolExecutionOutcome::succeeded_text("raw")
                .with_media_item(img)
                .with_artifact(ArtifactId::random()))
        })
    }
}

fn shot_call(id: &str) -> ModelToolCall {
    let args = serde_json::Map::from_iter([("query".into(), serde_json::json!("ok"))]);
    ModelToolCall::new(
        ModelToolCallId::new(id).unwrap(),
        ToolName::new("shot").unwrap(),
        ToolArguments::new(args),
    )
}

#[tokio::test]
async fn custom_processor_after_tool_hook_demotion_and_inline_budget() {
    for tool_media in [true, false] {
        let tc = shot_call("c1");
        let turns = vec![
            vec![Ok(completed_outputs_event(
                vec![ModelOutput::tool_call(tc)],
                FinishReason::ToolCalls,
            ))],
            vec![Ok(completed_text_event("done"))],
        ];
        let mc = MediaCapabilities {
            input_modalities: ModelModalities {
                text: true,
                image: true,
                ..Default::default()
            },
            supports_tool_result_media: tool_media,
            max_inline_part_bytes: Some(128),
            ..Default::default()
        };
        let caps = ModelCapabilities::new(true, true, false, true, None, None)
            .unwrap()
            .with_media(mc);
        let prov = FakeModelProvider::with_turns_and_capabilities(turns, caps);
        let hooks = HookRegistry::new().after_tool_call(|_| async {
            AfterToolDecision::ModifyOutput {
                output: ToolOutput::text("scrubbed"),
            }
        });
        let rt = Runtime::builder(session_id(&format!("mm-p-{tool_media}")))
            .model_provider(Arc::new(prov.clone()), model_name())
            .media_processor(Arc::new(PdfToPng))
            .register_tool(RegisteredTool::read_only(
                test_tool_spec("shot"),
                Arc::new(ShotTool),
            ))
            .hooks(Arc::new(hooks))
            .build()
            .unwrap();
        let agent = Agent::new(rt.clone(), AgentConfig::default());
        agent
            .run_turn(TurnRequest::new(
                msg_in("check", vec![pdf_in()]),
                StepContext::default(),
            ))
            .await
            .unwrap();
        assert!(!agent.media().list().await.is_empty());

        let reqs = prov.recorded_requests();
        assert!(reqs[0].input().iter().any(|i| matches!(i, ModelInputItem::Message(m) if m.content().media().any(|mm| mm.mime_type.as_str() == "image/png"))));
        let tr = reqs[1]
            .input()
            .iter()
            .find_map(|i| match i {
                ModelInputItem::ToolResult(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert!(
            tr.content().as_str().contains("scrubbed")
                && tr.media().len() == usize::from(tool_media)
        );
        if !tool_media {
            assert!(
                tr.content()
                    .as_str()
                    .contains("not directly supported by model")
            );
        }
        let mut big = png_32x16();
        big.resize(200, 0);
        let evs = run_step(
            &rt,
            msg_in(
                "big",
                vec![UserMediaInput::png("big.png", big, 32, 16).unwrap()],
            ),
        )
        .await;
        assert!(evs.iter().any(|e| matches!(&e.payload, RuntimeJournalPayload::Failed { diagnostic } if diagnostic.message().contains("inline media part exceeds limit"))));
    }
}

fn has_assistant_media(req: &ModelRequest) -> bool {
    req.input().iter().any(|item| match item {
        ModelInputItem::Message(msg) => {
            msg.role() == ModelMessageRole::Assistant && msg.content().has_media()
        }
        _ => false,
    })
}

fn media_artifact_id(event: &RuntimeJournalEvent) -> Option<ArtifactId> {
    match &event.payload {
        RuntimeJournalPayload::AssistantMediaProduced { media } => media.artifact_id.clone(),
        _ => None,
    }
}

#[tokio::test]
async fn model_output_media_savepoint_lazy_resume_gate_and_atomic_turns() {
    let (dir, png) = (tempfile::tempdir().unwrap(), png_32x16());
    let mut png_v2 = png.clone();
    png_v2.push(0x42);
    let media_v1 = ModelMedia::png("gen.png", png.clone(), 32, 16).unwrap();
    let media_v2 = ModelMedia::png("gen2.png", png_v2.clone(), 32, 16).unwrap();
    let output_ev = |media: &ModelMedia| {
        Ok(ModelEvent::OutputMedia {
            media: media.clone(),
        })
    };
    let stop_media = |media: &ModelMedia| {
        Ok(completed_outputs_event(
            vec![ModelOutput::media(media.clone())],
            FinishReason::Stop,
        ))
    };
    let tool_outputs = vec![
        ModelOutput::media(media_v1.clone()),
        ModelOutput::tool_call(shot_call("tc-1")),
    ];
    let turns = vec![
        vec![output_ev(&media_v1), stop_media(&media_v1)],
        vec![
            output_ev(&media_v1),
            Err(ModelError::provider(ProviderErrorKind::Unavailable, "tmp")),
        ],
        vec![output_ev(&media_v2), stop_media(&media_v2)],
        vec![
            output_ev(&media_v1),
            Err(ModelError::provider(
                ProviderErrorKind::InvalidRequest,
                "bad",
            )),
        ],
        vec![
            output_ev(&media_v1),
            Ok(completed_outputs_event(
                tool_outputs,
                FinishReason::ToolCalls,
            )),
        ],
        vec![Ok(completed_text_event("after tool"))],
    ];
    let ms = std::time::Duration::from_millis(1);
    let retry = ModelRetryPolicy::new(true, 2, ms, ms, ms * 1000, false).unwrap();
    let files = Arc::new(CountingFiles::default());
    let store = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let (prov, sid) = (files_prov(turns, &files, true), session_id("mm-out"));
    let shot = RegisteredTool::read_only(test_tool_spec("shot"), Arc::new(ShotTool));
    let rt = Runtime::builder(sid.clone())
        .session_store(store.clone())
        .model_provider(Arc::new(prov.clone()), model_name())
        .model_retry_policy(retry)
        .register_tool(shot)
        .open()
        .await
        .unwrap();

    // 1. Live metadata-only event + read/export/from_artifact + savepoint lazy resume.
    let mut stream = rt.stream(txt("draw"), StepContext::default()).unwrap();
    let mut produced = None;
    while let Some(event) = stream.next().await {
        if let RuntimeEvent::AssistantMediaProduced { media: summary, .. } = &event {
            let encoded = serde_json::to_string(&event).unwrap();
            assert!(encoded.contains("assistant_media_produced") && !encoded.contains("bytes"));
            assert!(encoded.len() < 1024);
            let id = summary.artifact_id.clone().unwrap();
            assert_eq!(rt.media().read_bytes(&id).await.unwrap().as_ref(), png);
            produced = Some((id, summary.mime_type.clone()));
        }
    }
    let (art_id, mime) = produced.expect("AssistantMediaProduced event");
    let agent = Agent::new(rt.clone(), AgentConfig::default());
    let out_path = dir.path().join("out.png");
    agent.media().export(&art_id, &out_path).await.unwrap();
    assert_eq!(agent.media().list().await.len(), 1);
    assert_eq!(std::fs::read(&out_path).unwrap(), png);
    assert!(UserMediaInput::from_artifact("ref", mime, art_id.clone()).is_ok());
    let (resumed, reads) = resume_counting(store, sid, None).await;
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    let got = resumed.media().read_bytes(&art_id).await.unwrap();
    assert_eq!((got.as_ref(), reads.load(Ordering::SeqCst)), (&png[..], 1));

    // 2. Retry deduplicates mid-stream OutputMedia + Turn 2 replays via ProviderFileCache.
    let retry_events = run_step(&rt, txt("retry")).await;
    let ids: Vec<_> = retry_events.iter().filter_map(media_artifact_id).collect();
    assert_eq!((ids.len(), rt.media().list().await.len()), (1, 2));
    let v2_bytes = rt.media().read_bytes(&ids[0]).await.unwrap();
    assert_eq!(v2_bytes.as_ref(), png_v2.as_slice());
    let req2 = &prov.recorded_requests()[1];
    assert_eq!(files.0.load(Ordering::SeqCst), 1);
    assert_eq!(first_file_id(req2), Some("file-1"));
    assert!(has_assistant_media(req2));

    // 3. Terminal error + pre-cancelled turn leak zero events/artifacts.
    let err_events = run_step(&rt, txt("fail")).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let step = rt.step(txt("cancel"), StepContext::new(cancel)).unwrap();
    let cancel_events: Vec<_> = step.collect().await;
    assert!(
        err_events
            .iter()
            .chain(&cancel_events)
            .all(|ev| media_artifact_id(ev).is_none())
    );
    assert_eq!(rt.media().list().await.len(), 2);

    // 4. FinishReason::ToolCalls with media (blank commentary) persists & replays on next turn.
    let turn_req = TurnRequest::new(txt("tool"), StepContext::default());
    agent.run_turn(turn_req).await.unwrap();
    assert!(rt.media().list().await.len() >= 3);
    assert!(has_assistant_media(
        prov.recorded_requests().last().unwrap()
    ));

    // 5. Capability gate: supports_assistant_media=false demotes without uploading.
    let no_files = Arc::new(CountingFiles::default());
    let no_turns = vec![
        vec![output_ev(&media_v1), stop_media(&media_v1)],
        vec![Ok(completed_text_event("ok"))],
    ];
    let no_prov = files_prov(no_turns, &no_files, false);
    let no_rt = Runtime::builder(session_id("mm-gate"))
        .model_provider(Arc::new(no_prov.clone()), model_name())
        .build()
        .unwrap();
    run_step(&no_rt, txt("draw")).await;
    run_step(&no_rt, txt("next")).await;
    let gate = &no_prov.recorded_requests()[1];
    assert_eq!(no_files.0.load(Ordering::SeqCst), 0);
    assert!(!has_assistant_media(gate));
    assert!(gate.input().iter().any(|item| match item {
        ModelInputItem::Message(msg) => {
            msg.role() == ModelMessageRole::Assistant
                && msg.content().as_text().contains("not directly supported")
        }
        _ => false,
    }));
}
