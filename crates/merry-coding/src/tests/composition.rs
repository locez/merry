use crate::{
    CodingModelRoleConfig, CodingModelRoleConfigError, CodingRuntimeBuildError,
    CodingRuntimeBuilder, CodingRuntimeInput, CodingSubagentsConfig,
    DEFAULT_CODING_AGENT_MAX_MODEL_TURNS,
    tests::{completing_provider, process_backend},
};
use merry_core::{SessionId, ToolName};
use merry_llm::{ModelName, ModelProvider, ModelRetryPolicy};
use merry_runtime::{RuntimeModelRole, StepContext, StepInput, SubagentConfig};
use std::sync::Arc;

#[tokio::test(flavor = "current_thread")]
async fn parent_builder_composes_full_coding_runtime_and_loop_policy() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let provider = completing_provider();
    let provider_input: Arc<dyn ModelProvider> = provider.clone();
    let model = ModelName::new("debug-model").expect("model name should be valid");
    let subagents = CodingSubagentsConfig::enabled(
        SubagentConfig::new(2, 1)
            .expect("subagent limits should be valid")
            .with_model_turn_bounds(2048, Some(2048))
            .expect("coding subagent bounds should be valid"),
    );
    let input = CodingRuntimeInput::new(
        SessionId::new("coding-parent-builder").expect("session id should be valid"),
        temp.path(),
        provider_input.clone(),
        model.clone(),
        process_backend(),
    )
    .with_automatic_compaction(merry_runtime::CompactionConfig::disabled())
    .with_retry_policy(ModelRetryPolicy::disabled())
    .with_model_role(
        CodingModelRoleConfig::new(RuntimeModelRole::ContextCompaction, provider_input, model)
            .expect("secondary model role should be valid"),
    )
    .with_subagents(subagents);

    let coding_runtime = CodingRuntimeBuilder::new(input)
        .build()
        .expect("full coding runtime should build");
    assert_eq!(
        coding_runtime.loop_config().max_model_turns(),
        DEFAULT_CODING_AGENT_MAX_MODEL_TURNS
    );
    let tool_names = coding_runtime
        .profile()
        .tool_names()
        .into_iter()
        .map(ToolName::as_str)
        .collect::<Vec<_>>();
    for tool in [
        "run_process",
        "request_permissions",
        "read_background_process",
        "stop_background_process",
        "read_file",
        "apply_patch",
        "web_fetch",
        "browser_tab",
        "browser_network",
        "spawn_subagents",
        "send_subagent_message",
        "wait_subagents",
        "cancel_subagents",
    ] {
        assert!(tool_names.contains(&tool), "missing composed tool {tool}");
    }

    let loop_config = coding_runtime.loop_config();
    let result = super::run_turn(
        coding_runtime.runtime(),
        StepInput::user_text("Inspect the workspace.").expect("input should be valid"),
        StepContext::default(),
        loop_config,
    )
    .await
    .expect("coding loop should complete");
    assert!(matches!(
        result.status(),
        merry_runtime::AgentLoopStatus::Completed
    ));
    assert_eq!(provider.recorded_requests().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn command_generation_builder_is_read_only_even_with_full_policy_inputs() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let provider = completing_provider();
    let model = ModelName::new("debug-model").expect("model name should be valid");
    let input = CodingRuntimeInput::new(
        SessionId::new("coding-command-builder").expect("session id should be valid"),
        temp.path(),
        provider.clone(),
        model,
        process_backend(),
    )
    .with_subagents(CodingSubagentsConfig::enabled(
        SubagentConfig::new(2, 1)
            .expect("subagent limits should be valid")
            .with_model_turn_bounds(2048, Some(2048))
            .expect("coding subagent bounds should be valid"),
    ));

    let coding_runtime = CodingRuntimeBuilder::for_command_generation(input)
        .build()
        .expect("command generation runtime should build");
    let tool_names = coding_runtime
        .profile()
        .tool_names()
        .into_iter()
        .map(ToolName::as_str)
        .collect::<Vec<_>>();
    assert!(tool_names.contains(&"read_file"));
    for tool in [
        "run_process",
        "request_permissions",
        "read_background_process",
        "stop_background_process",
        "apply_patch",
        "web_fetch",
        "browser_tab",
        "browser_network",
        "spawn_subagents",
        "send_subagent_message",
        "wait_subagents",
        "cancel_subagents",
    ] {
        assert!(
            !tool_names.contains(&tool),
            "read-only runtime exposed {tool}"
        );
    }

    let result = super::run_turn(
        coding_runtime.runtime(),
        StepInput::user_text("Describe the workspace.").expect("input should be valid"),
        StepContext::default(),
        coding_runtime.loop_config(),
    )
    .await
    .expect("read-only loop should complete");
    assert!(matches!(
        result.status(),
        merry_runtime::AgentLoopStatus::Completed
    ));

    let prompt_text = provider.recorded_requests()[0]
        .stable_prefix_messages()
        .iter()
        .map(|msg| msg.content().as_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(prompt_text.contains("<merry_command_generation_instructions>"));
    assert!(prompt_text.contains("`read_file`"));
    assert!(prompt_text.contains("`cmd_check_command`"));
    for forbidden in [
        "apply_patch",
        "run_process",
        "browser_tab",
        "spawn_subagents",
        "Plan Mode",
        "merry_reasoning_language",
        "merry_coding_policy",
    ] {
        assert!(
            !prompt_text.contains(forbidden),
            "command generation prompt must not mention {forbidden:?}"
        );
    }
}

#[test]
fn full_builder_rejects_missing_process_backend() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let provider = completing_provider();
    let input = CodingRuntimeInput::read_only(
        SessionId::new("coding-missing-process").expect("session id should be valid"),
        temp.path(),
        provider,
        ModelName::new("debug-model").expect("model name should be valid"),
    );

    let error = match CodingRuntimeBuilder::new(input).build() {
        Ok(_) => panic!("full coding runtime must require a process backend"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        CodingRuntimeBuildError::MissingProcessBackend
    ));
}

#[test]
fn parent_builder_rejects_ambiguous_model_roles() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let provider = completing_provider();
    let provider_input: Arc<dyn ModelProvider> = provider.clone();
    let model = ModelName::new("debug-model").expect("model name should be valid");
    let role = CodingModelRoleConfig::new(
        RuntimeModelRole::ContextCompaction,
        provider_input.clone(),
        model.clone(),
    )
    .expect("secondary model role should be valid");
    let duplicate_input = CodingRuntimeInput::read_only(
        SessionId::new("coding-duplicate-role").expect("session id should be valid"),
        temp.path(),
        provider_input.clone(),
        model.clone(),
    )
    .with_model_roles([role.clone(), role]);
    let duplicate_error =
        match CodingRuntimeBuilder::for_command_generation(duplicate_input).build() {
            Ok(_) => panic!("duplicate model roles must be rejected"),
            Err(error) => error,
        };
    assert!(matches!(
        duplicate_error,
        CodingRuntimeBuildError::DuplicateModelRole {
            role: RuntimeModelRole::ContextCompaction
        }
    ));

    let primary_error = match CodingModelRoleConfig::new(RuntimeModelRole::Primary, provider, model)
    {
        Ok(_) => panic!("primary role must be rejected at construction"),
        Err(error) => error,
    };
    assert!(matches!(
        primary_error,
        CodingModelRoleConfigError::PrimaryRole
    ));
}

#[cfg(feature = "pdf")]
#[tokio::test(flavor = "current_thread")]
async fn coding_runtime_wires_pdf_rasterizing_media_processor() {
    use merry_llm::{testing::FakeModelProvider, *};
    use merry_runtime::{UserMediaInput, UserMessageInput};
    let tmp = tempfile::tempdir().unwrap();
    let pdf = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 20 20]>>endobj\nxref\n0 4\n0000000000 65535 f \n0000000009 00000 n \n0000000052 00000 n \n0000000101 00000 n \ntrailer<</Size 4/Root 1 0 R>>\nstartxref\n162\n%%EOF\n";
    let base = ModelCapabilities::new(true, true, true, true, None, None).unwrap();
    let (sid, mdl) = (SessionId::new("pdf").unwrap(), ModelName::new("m").unwrap());
    let mime = merry_core::MimeType::new("application/pdf").unwrap();
    for (mods, expect) in [
        (&["text", "image"][..], "image/png"),
        (&["text", "image", "pdf"], "application/pdf"),
    ] {
        let mc = MediaCapabilities {
            input_modalities: ModelModalities::from_labels(mods.iter().copied()).unwrap(),
            ..Default::default()
        };
        let resp = ModelResponse::new(vec![ModelOutput::text("ok")], FinishReason::Stop, None);
        let caps = base.clone().with_media(mc);
        let p = Arc::new(FakeModelProvider::with_capabilities(
            vec![Ok(ModelEvent::Completed { response: resp })],
            caps,
        ));
        let inp = CodingRuntimeInput::read_only(sid.clone(), tmp.path(), p.clone(), mdl.clone());
        let rt = CodingRuntimeBuilder::for_command_generation(inp)
            .build()
            .unwrap();
        let m = UserMediaInput::from_bytes("a.pdf", mime.clone(), pdf.to_vec()).unwrap();
        let msg = UserMessageInput::new("hi", vec![m]).unwrap();
        let step = StepInput::from_user_messages([msg]).unwrap();
        super::run_turn(rt.runtime(), step, StepContext::default(), rt.loop_config())
            .await
            .unwrap();
        let reqs = p.recorded_requests();
        let mut media = reqs[0].messages().iter().flat_map(|x| x.content().media());
        assert_eq!(media.next().unwrap().mime_type.as_str(), expect);
    }
}

type MediaRes<'a, T> = merry_runtime::MediaStoreFuture<'a, Result<T, merry_runtime::RuntimeError>>;

struct MemMediaLoader {
    bytes: Arc<[u8]>,
    loads: std::sync::atomic::AtomicUsize,
    cache: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
    fail_png_cache_write: std::sync::atomic::AtomicBool,
}

impl MemMediaLoader {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes: bytes.into(),
            loads: std::sync::atomic::AtomicUsize::new(0),
            cache: std::sync::Mutex::default(),
            fail_png_cache_write: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl merry_runtime::MediaBytesLoader for MemMediaLoader {
    fn load_bytes<'a>(&'a self, _: &'a merry_runtime::StoredMediaRef) -> MediaRes<'a, Arc<[u8]>> {
        self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Ok(Arc::clone(&self.bytes)) })
    }
    fn local_path(&self, _: &merry_runtime::StoredMediaRef) -> Option<std::path::PathBuf> {
        None
    }
    fn get_cache_bytes<'a>(&'a self, k: &'a str) -> MediaRes<'a, Option<Vec<u8>>> {
        let v = self.cache.lock().unwrap().get(k).cloned();
        Box::pin(async move { Ok(v) })
    }
    fn put_cache_bytes<'a>(&'a self, k: &'a str, b: &'a [u8]) -> MediaRes<'a, ()> {
        if self
            .fail_png_cache_write
            .load(std::sync::atomic::Ordering::SeqCst)
            && k.ends_with(".png")
        {
            return Box::pin(async {
                Err(merry_runtime::RuntimeError::InvalidUserImageInput {
                    reason: "cache write failed".into(),
                })
            });
        }
        self.cache.lock().unwrap().insert(k.to_owned(), b.to_vec());
        Box::pin(async { Ok(()) })
    }
}

fn solid_png(width: u32, height: u32, fill: u8) -> Vec<u8> {
    fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc = 0xffff_ffff_u32;
        for &b in &out[start..] {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        out.extend_from_slice(&(!crc).to_be_bytes());
    }
    let row_bytes = (width as usize).div_ceil(8);
    let mut raw = Vec::with_capacity(height as usize * (1 + row_bytes));
    for _ in 0..height {
        raw.push(0);
        raw.resize(raw.len() + row_bytes, fill);
    }
    let mut zlib = vec![0x78, 0x01];
    let chunks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (idx, chunk) in chunks.iter().enumerate() {
        zlib.push(u8::from(idx + 1 == chunks.len()));
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    let (mut s1, mut s2) = (1_u32, 0_u32);
    for &b in &raw {
        s1 = (s1 + u32::from(b)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[1, 0, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &zlib);
    push_chunk(&mut png, b"IEND", &[]);
    png
}

fn stored_media(
    mime: &str,
    label: &str,
    bytes: &[u8],
    dims: Option<(u32, u32)>,
) -> merry_runtime::StoredMediaRef {
    let mime_type = merry_core::MimeType::new(mime).unwrap();
    let sha = merry_llm::sha256_hex(bytes);
    merry_runtime::StoredMediaRef {
        summary: merry_core::MediaSummary {
            artifact_id: Some(merry_core::ArtifactId::random()),
            kind: mime_type.media_kind(),
            mime_type: mime_type.clone(),
            label: label.into(),
            byte_len: bytes.len() as u64,
            sha256: sha.clone(),
            filename: Some(label.into()),
            width: dims.map(|d| d.0),
            height: dims.map(|d| d.1),
            duration_ms: None,
            page_count: None,
        },
        blob_key: Some(format!("media/{sha}.{}", mime_type.file_extension())),
        remote_url: None,
        inline_bytes: None,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn image_prep_inline_downscale_cache_passthrough_and_files_api_routing() {
    use merry_core::{MediaKind, MimeType, media::probe_image_dimensions};
    use merry_llm::{testing::FakeModelProvider, *};
    use merry_runtime::{AdaptedMedia, MediaProcessor, UserMediaInput, UserMessageInput};
    use std::sync::{Mutex, atomic::Ordering};
    use tokio_util::sync::CancellationToken;

    let png_mime = MimeType::new("image/png").unwrap();
    let inline_caps = MediaCapabilities {
        input_modalities: ModelModalities {
            text: true,
            image: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let proc = crate::PdfRasterizingMediaProcessor;

    // 1. Inline 3000x2000 downscales to <=2000px / <=3.5 MiB, caches in cache/images/, reuses on 2nd call.
    let img_3k = solid_png(3_000, 2_000, 0xaa);
    let sha_3k = sha256_hex(&img_3k);
    let stored_3k = stored_media("image/png", "wide.png", &img_3k, Some((3_000, 2_000)));
    let loader_3k = MemMediaLoader::new(img_3k);
    let mut delivered_shas = Vec::new();
    let mut shrunk_3k_b64 = 0_u64;
    for _ in 0..2 {
        let AdaptedMedia::Deliver(media) = proc
            .adapt_for_model(
                &stored_3k,
                &loader_3k,
                &inline_caps,
                CancellationToken::new(),
            )
            .await
            .unwrap()
        else {
            panic!("expected delivered image");
        };
        assert_eq!(media.len(), 1);
        let m = &media[0];
        let (w, h) = (m.width.unwrap(), m.height.unwrap());
        assert!(w <= 2_000 && h <= 2_000 && u64::from(w) * u64::from(h) <= 4_000_000);
        assert!(m.byte_len <= 3_500_000);
        assert_eq!(
            (m.label.as_str(), m.filename.as_deref()),
            ("wide.png", Some("wide.png"))
        );
        let ModelMediaSource::InlineBytes { bytes } = &m.source else {
            panic!("expected inline bytes");
        };
        assert_eq!(
            (m.byte_len as usize, m.sha256.as_str()),
            (bytes.len(), sha256_hex(bytes).as_str())
        );
        assert_ne!(m.sha256, sha_3k);
        shrunk_3k_b64 = m.byte_len.div_ceil(3) * 4;
        delivered_shas.push(m.sha256.clone());
    }
    assert_eq!(delivered_shas[0], delivered_shas[1]);
    assert_eq!(
        loader_3k.loads.load(Ordering::SeqCst),
        1,
        "second call must hit image cache"
    );
    let pfx_3k = format!("cache/images/{sha_3k}_inline_2000_3500000");
    assert!(
        loader_3k
            .cache
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.starts_with(&format!("{pfx_3k}.")))
    );

    // 1b. Corrupt/truncated PNG & JPEG cache entries are rejected and re-encoded cleanly.
    let trunc_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x10\x00\x00\x00\x10\x08\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x10IDAT\x01\x02";
    let trunc_jpg = b"\xff\xd8\xff\xc0\x00\x0b\x08\x00\x10\x00\x20\x01\x01\x11\x00\xff\xda\x00\x08";
    for (ext, bad) in [
        ("png", b"garbage".as_slice()),
        ("png", trunc_png.as_slice()),
        ("jpg", trunc_jpg.as_slice()),
    ] {
        {
            let mut cache = loader_3k.cache.lock().unwrap();
            cache.clear();
            cache.insert(format!("{pfx_3k}.{ext}"), bad.to_vec());
        }
        let AdaptedMedia::Deliver(rebuilt) = proc
            .adapt_for_model(
                &stored_3k,
                &loader_3k,
                &inline_caps,
                CancellationToken::new(),
            )
            .await
            .unwrap()
        else {
            panic!("corrupt cache must fall back to re-encoding");
        };
        assert_eq!(rebuilt[0].sha256, delivered_shas[0]);
        let ModelMediaSource::InlineBytes { bytes } = &rebuilt[0].source else {
            panic!("expected inline bytes");
        };
        assert!(
            merry_tools::normalize_image_for_delivery(
                bytes.to_vec(),
                3_500_000,
                2_000,
                4_000_000,
                &|| false
            )
            .is_ok()
        );
    }
    assert_eq!(loader_3k.loads.load(Ordering::SeqCst), 4);

    // 1c. Static GIF caches under cache/images/*.gif and reuses cache on 2nd call.
    let static_gif: Vec<u8> = vec![
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0xff, 0xff,
        0xff, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02,
        0x02, 0x44, 0x01, 0x00, 0x3b,
    ];
    let gif_sha = sha256_hex(&static_gif);
    let stored_gif = stored_media("image/gif", "dot.gif", &static_gif, Some((1, 1)));
    let loader_gif = MemMediaLoader::new(static_gif);
    for _ in 0..2 {
        let AdaptedMedia::Deliver(out) = proc
            .adapt_for_model(
                &stored_gif,
                &loader_gif,
                &inline_caps,
                CancellationToken::new(),
            )
            .await
            .unwrap()
        else {
            panic!("expected delivered static gif");
        };
        assert_eq!(out[0].mime_type.as_str(), "image/gif");
    }
    assert_eq!(loader_gif.loads.load(Ordering::SeqCst), 1);
    assert!(
        loader_gif
            .cache
            .lock()
            .unwrap()
            .contains_key(&format!("cache/images/{gif_sha}_inline_2000_3500000.gif"))
    );

    // 2. Small 64x64 image passes through byte-identically without populating cache/images/.
    let img_small = solid_png(64, 64, 0x55);
    let stored_small = stored_media("image/png", "small.png", &img_small, Some((64, 64)));
    let loader_small = MemMediaLoader::new(img_small.clone());
    let AdaptedMedia::Deliver(small_out) = proc
        .adapt_for_model(
            &stored_small,
            &loader_small,
            &inline_caps,
            CancellationToken::new(),
        )
        .await
        .unwrap()
    else {
        panic!("expected fast-path delivery");
    };
    let ModelMediaSource::InlineBytes { bytes } = &small_out[0].source else {
        panic!("expected inline bytes");
    };
    assert_eq!(bytes.as_ref(), img_small.as_slice());
    assert!(loader_small.cache.lock().unwrap().is_empty());

    // 3. Unshrinkable tiny cap falls back cleanly to DefaultMediaProcessor without panicking.
    let tiny_caps = MediaCapabilities {
        max_inline_image_bytes: Some(128),
        ..inline_caps
    };
    let AdaptedMedia::Deliver(tiny_out) = proc
        .adapt_for_model(
            &stored_small,
            &loader_small,
            &tiny_caps,
            CancellationToken::new(),
        )
        .await
        .unwrap()
    else {
        panic!("expected fallback delivery");
    };
    let ModelMediaSource::InlineBytes { bytes } = &tiny_out[0].source else {
        panic!("expected inline bytes");
    };
    assert_eq!(bytes.as_ref(), img_small.as_slice());

    // 4. Full coding runtime + Files API: 2560x1440 uploads raw original; 5000x3000 downscales <=4096px & uploads via Files API.
    #[derive(Debug, Default)]
    struct RecordingFiles(Mutex<Vec<(MimeType, String, Vec<u8>)>>);
    impl ModelFileStore for RecordingFiles {
        fn provider_scope(&self) -> String {
            "test:files".into()
        }
        fn supports_media(&self, kind: MediaKind, _: &MimeType) -> bool {
            kind == MediaKind::Image
        }
        fn upload_file<'a>(
            &'a self,
            req: ProviderFileUploadRequest,
            _: CancellationToken,
        ) -> ModelProviderFuture<'a, Result<ProviderFileHandle, ModelError>> {
            Box::pin(async move {
                let bytes = match req.source {
                    ProviderFileUploadSource::Bytes(b) => b.to_vec(),
                    ProviderFileUploadSource::FilePath(p) => tokio::fs::read(p).await.unwrap(),
                };
                assert_eq!(req.byte_len as usize, bytes.len());
                assert_eq!(req.sha256, sha256_hex(&bytes));
                let mut log = self.0.lock().unwrap();
                let n = log.len() + 1;
                log.push((req.mime_type.clone(), req.sha256, bytes));
                Ok(ProviderFileHandle {
                    provider_scope: self.provider_scope(),
                    file_id: format!("file-{n}"),
                    file_uri: None,
                    mime_type: req.mime_type,
                    byte_len: req.byte_len,
                    expires_at_epoch_ms: None,
                })
            })
        }
    }

    let files = Arc::new(RecordingFiles::default());
    let mc = MediaCapabilities {
        input_modalities: ModelModalities {
            text: true,
            image: true,
            ..Default::default()
        },
        supports_files_api: true,
        ..Default::default()
    };
    let caps = ModelCapabilities::new(true, true, true, true, None, None)
        .unwrap()
        .with_media(mc);
    let ok_turn = || {
        vec![Ok(ModelEvent::Completed {
            response: ModelResponse::new(vec![ModelOutput::text("ok")], FinishReason::Stop, None),
        })]
    };
    let provider = Arc::new(
        FakeModelProvider::with_turns_and_capabilities(vec![ok_turn(), ok_turn(), ok_turn()], caps)
            .with_file_store(files.clone()),
    );
    let tmp = tempfile::tempdir().unwrap();
    let inp = CodingRuntimeInput::read_only(
        SessionId::new("img-files-api").unwrap(),
        tmp.path(),
        provider.clone(),
        ModelName::new("m").unwrap(),
    );
    let rt = CodingRuntimeBuilder::for_command_generation(inp)
        .build()
        .unwrap();

    let img_2k = solid_png(2_560, 1_440, 0x33);
    let msg_2k = UserMessageInput::new(
        "2k",
        vec![UserMediaInput::from_bytes("2k.png", png_mime.clone(), img_2k.clone()).unwrap()],
    )
    .unwrap();
    super::run_turn(
        rt.runtime(),
        StepInput::from_user_messages([msg_2k]).unwrap(),
        StepContext::default(),
        rt.loop_config(),
    )
    .await
    .unwrap();

    let img_5k = solid_png(5_000, 3_000, 0xcc);
    let msg_5k = UserMessageInput::new(
        "5k",
        vec![UserMediaInput::from_bytes("5k.png", png_mime, img_5k.clone()).unwrap()],
    )
    .unwrap();
    super::run_turn(
        rt.runtime(),
        StepInput::from_user_messages([msg_5k]).unwrap(),
        StepContext::default(),
        rt.loop_config(),
    )
    .await
    .unwrap();

    // Third turn replays both historical images without re-uploading.
    super::run_turn(
        rt.runtime(),
        StepInput::user_text("followup").unwrap(),
        StepContext::default(),
        rt.loop_config(),
    )
    .await
    .unwrap();

    {
        let uploaded = files.0.lock().unwrap();
        assert_eq!(
            uploaded.len(),
            2,
            "2k and 5k each upload once and reuse ProviderFileCache"
        );
        assert_eq!(
            uploaded[0].2, img_2k,
            "2560x1440 must bypass processor and upload raw original"
        );
        assert_ne!(
            uploaded[1].1,
            sha256_hex(&img_5k),
            "5000x3000 must be normalized before upload"
        );
        let (w5, h5) = probe_image_dimensions(&uploaded[1].0, &uploaded[1].2)
            .expect("normalized 5k upload must have valid image dims");
        assert!(w5 <= 4_096 && h5 <= 4_096 && u64::from(w5) * u64::from(h5) <= 16_777_216);
        assert!(uploaded[1].2.len() <= 15 * 1024 * 1024);
    }
    let reqs = provider.recorded_requests();
    let req2_media: Vec<_> = reqs[1]
        .messages()
        .iter()
        .flat_map(|m| m.content().media())
        .collect();
    assert!(
        req2_media
            .iter()
            .all(|m| matches!(m.source, ModelMediaSource::ProviderFile { .. }))
    );

    // 5. Historical multi-image inline budget: newest oversized image shrinks & survives, oldest demotes with rollback.
    let hist_caps = ModelCapabilities::new(true, true, true, true, None, None)
        .unwrap()
        .with_media(MediaCapabilities {
            max_inline_image_bytes: Some(256 * 1024),
            max_inline_request_bytes: Some(shrunk_3k_b64 + shrunk_3k_b64 / 2),
            ..inline_caps
        });
    let hist_prov = Arc::new(FakeModelProvider::with_turns_and_capabilities(
        vec![ok_turn(), ok_turn(), ok_turn()],
        hist_caps,
    ));
    let hist_inp = CodingRuntimeInput::read_only(
        SessionId::new("img-hist-inline").unwrap(),
        tmp.path(),
        hist_prov.clone(),
        ModelName::new("m").unwrap(),
    );
    let hist_rt = CodingRuntimeBuilder::for_command_generation(hist_inp)
        .build()
        .unwrap();
    for (lbl, fill) in [("img1.png", 0xaa), ("img2.png", 0x55)] {
        let raw_big = solid_png(3_000, 2_000, fill);
        assert!(raw_big.len() > 256 * 1024);
        let msg = UserMessageInput::new(
            lbl,
            vec![
                UserMediaInput::from_bytes(lbl, MimeType::new("image/png").unwrap(), raw_big)
                    .unwrap(),
            ],
        )
        .unwrap();
        super::run_turn(
            hist_rt.runtime(),
            StepInput::from_user_messages([msg]).unwrap(),
            StepContext::default(),
            hist_rt.loop_config(),
        )
        .await
        .unwrap();
    }
    super::run_turn(
        hist_rt.runtime(),
        StepInput::user_text("replay").unwrap(),
        StepContext::default(),
        hist_rt.loop_config(),
    )
    .await
    .unwrap();
    let hist_reqs = hist_prov.recorded_requests();
    let turn3_media: Vec<_> = hist_reqs[2]
        .messages()
        .iter()
        .flat_map(|m| m.content().media())
        .collect();
    assert_eq!(turn3_media.len(), 1);
    assert_eq!(turn3_media[0].label, "img2.png");
    assert!(hist_reqs[2].messages().iter().any(|m| {
        let t = m.content().as_text();
        t.contains("img1.png")
            && t.contains("omitted from active request")
            && t.contains("artifact_id=")
    }));
}

#[cfg(not(feature = "pdf"))]
#[tokio::test(flavor = "current_thread")]
async fn pdf_demotes_when_pdf_feature_disabled_while_image_prep_stays_active() {
    use merry_llm::{MediaCapabilities, ModelModalities};
    use merry_runtime::{AdaptedMedia, MediaProcessor};
    use tokio_util::sync::CancellationToken;

    let caps = MediaCapabilities {
        input_modalities: ModelModalities {
            text: true,
            image: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let proc = crate::PdfRasterizingMediaProcessor;
    let pdf_bytes = b"%PDF-1.4\n%%EOF\n".to_vec();
    let pdf_ref = stored_media("application/pdf", "doc.pdf", &pdf_bytes, None);
    let AdaptedMedia::DemoteToArtifact { note } = proc
        .adapt_for_model(
            &pdf_ref,
            &MemMediaLoader::new(pdf_bytes),
            &caps,
            CancellationToken::new(),
        )
        .await
        .unwrap()
    else {
        panic!("PDF must demote cleanly when pdf feature is disabled");
    };
    assert!(note.contains("not directly supported by model"));

    let img = solid_png(3_000, 2_000, 0xaa);
    let img_ref = stored_media("image/png", "big.png", &img, Some((3_000, 2_000)));
    let AdaptedMedia::Deliver(out) = proc
        .adapt_for_model(
            &img_ref,
            &MemMediaLoader::new(img),
            &caps,
            CancellationToken::new(),
        )
        .await
        .unwrap()
    else {
        panic!("image normalization must remain active without pdf feature");
    };
    assert!(out[0].width.unwrap() <= 2_000 && out[0].height.unwrap() <= 2_000);
}

#[cfg(feature = "pdf")]
#[tokio::test(flavor = "current_thread")]
async fn pdf_rasterizing_processor_caches_pages_and_surfaces_truncation_note() {
    use merry_core::{ArtifactId, MediaKind, MediaSummary, MimeType};
    use merry_llm::{MediaCapabilities, ModelModalities};
    use merry_runtime::{AdaptedMedia, MediaProcessor, StoredMediaRef};
    use std::sync::atomic::Ordering;
    use tokio_util::sync::CancellationToken;

    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offs = vec![pdf.len()];
    pdf.extend_from_slice(b"1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n");
    let kids: String = (0..22).map(|i| format!("{} 0 R ", i + 3)).collect();
    offs.push(pdf.len());
    pdf.extend_from_slice(
        format!("2 0 obj<</Type/Pages/Kids[{kids}]/Count 22>>endobj\n").as_bytes(),
    );
    for i in 0..22 {
        offs.push(pdf.len());
        let p = format!(
            "{} 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 20 20]>>endobj\n",
            i + 3
        );
        pdf.extend_from_slice(p.as_bytes());
    }
    let xref = pdf.len();
    let total = offs.len() + 1;
    pdf.extend_from_slice(format!("xref\n0 {total}\n0000000000 65535 f \n").as_bytes());
    for o in &offs {
        pdf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    let tail = format!("trailer<</Size {total}/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF\n");
    pdf.extend_from_slice(tail.as_bytes());

    let summary = MediaSummary {
        artifact_id: Some(ArtifactId::random()),
        kind: MediaKind::Document,
        mime_type: MimeType::new("application/pdf").unwrap(),
        label: "big.pdf".into(),
        byte_len: pdf.len() as u64,
        sha256: "a".repeat(64),
        filename: None,
        width: None,
        height: None,
        duration_ms: None,
        page_count: Some(22),
    };
    let stored = StoredMediaRef {
        summary,
        blob_key: Some("media/a.pdf".into()),
        remote_url: None,
        inline_bytes: None,
    };
    let loader = MemMediaLoader::new(pdf);
    let caps = MediaCapabilities {
        input_modalities: ModelModalities {
            text: true,
            image: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let proc = crate::PdfRasterizingMediaProcessor;
    for _ in 0..2 {
        let adapted = proc
            .adapt_for_model(&stored, &loader, &caps, CancellationToken::new())
            .await
            .unwrap();
        let AdaptedMedia::DeliverWithNote { media, note } = adapted else {
            panic!("{adapted:?}")
        };
        assert_eq!(media.len(), 20);
        assert!(note.contains("rendered pages 1-20 of 22") && note.contains("artifact_id="));
    }
    assert_eq!(
        loader.loads.load(Ordering::SeqCst),
        1,
        "second call must hit page cache"
    );
    let txt_key = loader
        .cache
        .lock()
        .unwrap()
        .keys()
        .find(|k| k.starts_with("cache/pdf_pages/") && k.ends_with(".txt"))
        .cloned()
        .expect("cache index written");

    // Corrupt cache index values must not panic/OOM and must fall back to re-rendering.
    for bad in [b"999999999999/999999999999".as_slice(), b"0/22".as_slice()] {
        loader
            .cache
            .lock()
            .unwrap()
            .insert(txt_key.clone(), bad.to_vec());
        let AdaptedMedia::DeliverWithNote { media, .. } = proc
            .adapt_for_model(&stored, &loader, &caps, CancellationToken::new())
            .await
            .unwrap()
        else {
            panic!("expected re-rendered pages");
        };
        assert_eq!(media.len(), 20);
    }
    assert_eq!(loader.loads.load(Ordering::SeqCst), 3);

    // Partial page cache write failure must not publish `{pfx}.txt`.
    loader.cache.lock().unwrap().clear();
    loader.fail_png_cache_write.store(true, Ordering::SeqCst);
    let _ = proc
        .adapt_for_model(&stored, &loader, &caps, CancellationToken::new())
        .await
        .unwrap();
    assert!(!loader.cache.lock().unwrap().contains_key(&txt_key));

    // Corrupt PDF bytes demote with artifact_id and rasterize failure reason.
    let bad_loader = MemMediaLoader::new(b"not a pdf".to_vec());
    let AdaptedMedia::DemoteToArtifact { note } = proc
        .adapt_for_model(&stored, &bad_loader, &caps, CancellationToken::new())
        .await
        .unwrap()
    else {
        panic!("corrupt PDF must demote");
    };
    assert!(note.contains("artifact_id=") && note.contains("failed to rasterize"));
}
