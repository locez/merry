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

#[tokio::test]
async fn upload_once_dedup_prefix_hash_and_404_recovery() {
    let files = Arc::new(CountingFiles::default());
    let mods = ModelModalities {
        text: true,
        image: true,
        pdf: true,
        ..Default::default()
    };
    let mc = MediaCapabilities {
        input_modalities: mods,
        supports_files_api: true,
        ..Default::default()
    };
    let turns = vec![
        vec![Ok(completed_text_event("t1"))],
        vec![Ok(completed_text_event("t2"))],
        vec![Err(ModelError::provider(
            ProviderErrorKind::FileNotFound,
            "404",
        ))],
        vec![Ok(completed_text_event("t3 ok"))],
    ];
    let prov = FakeModelProvider::with_turns_and_capabilities(
        turns,
        ModelCapabilities::default().with_media(mc),
    )
    .with_file_store(files.clone());
    let rt = Runtime::builder(session_id("mm-up"))
        .model_provider(Arc::new(prov.clone()), model_name())
        .build()
        .unwrap();
    run_step(&rt, msg_in("read", vec![pdf_in()])).await;
    run_step(&rt, StepInput::user_text("next").unwrap()).await;
    let ev3 = run_step(&rt, StepInput::user_text("after 404").unwrap()).await;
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

    let reads = Arc::new(AtomicUsize::new(0));
    let blobs = Arc::new(CountingBlobs(store.media_blobs().unwrap(), reads.clone()));
    let resumed = Runtime::builder(sid)
        .media_blob_store(blobs)
        .resume_from_store(store.clone())
        .await
        .unwrap();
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
    let lreads = Arc::new(AtomicUsize::new(0));
    let lblobs = Arc::new(CountingBlobs(store.media_blobs().unwrap(), lreads.clone()));
    let lprov = FakeModelProvider::new(vec![Ok(completed_text_event("saw"))]);
    let lrt = Runtime::builder(leg_sid)
        .media_blob_store(lblobs)
        .model_provider(Arc::new(lprov.clone()), model_name())
        .resume_from_store(store)
        .await
        .unwrap();
    assert_eq!(lreads.load(Ordering::SeqCst), 0);
    run_step(&lrt, StepInput::user_text("next").unwrap()).await;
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

#[tokio::test]
async fn custom_processor_after_tool_hook_demotion_and_inline_budget() {
    for tool_media in [true, false] {
        let args = serde_json::Map::from_iter([("query".into(), serde_json::json!("ok"))]);
        let tc = ModelToolCall::new(
            ModelToolCallId::new("c1").unwrap(),
            ToolName::new("shot").unwrap(),
            ToolArguments::new(args),
        );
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
