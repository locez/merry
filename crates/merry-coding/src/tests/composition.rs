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

#[cfg(feature = "pdf")]
#[tokio::test(flavor = "current_thread")]
async fn pdf_rasterizing_processor_caches_pages_and_surfaces_truncation_note() {
    use merry_core::{ArtifactId, MediaKind, MediaSummary, MimeType};
    use merry_llm::{MediaCapabilities, ModelModalities};
    use merry_runtime::{
        AdaptedMedia, MediaBytesLoader, MediaProcessor, MediaStoreFuture, RuntimeError,
        StoredMediaRef,
    };
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use tokio_util::sync::CancellationToken;

    type Res<'a, T> = MediaStoreFuture<'a, Result<T, RuntimeError>>;
    struct MemLoader(
        Arc<[u8]>,
        AtomicUsize,
        Mutex<HashMap<String, Vec<u8>>>,
        AtomicBool,
    );
    impl MediaBytesLoader for MemLoader {
        fn load_bytes<'a>(&'a self, _: &'a StoredMediaRef) -> Res<'a, Arc<[u8]>> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Arc::clone(&self.0)) })
        }
        fn local_path(&self, _: &StoredMediaRef) -> Option<PathBuf> {
            None
        }
        fn get_cache_bytes<'a>(&'a self, k: &'a str) -> Res<'a, Option<Vec<u8>>> {
            let v = self.2.lock().unwrap().get(k).cloned();
            Box::pin(async move { Ok(v) })
        }
        fn put_cache_bytes<'a>(&'a self, k: &'a str, b: &'a [u8]) -> Res<'a, ()> {
            if self.3.load(Ordering::SeqCst) && k.ends_with(".png") {
                return Box::pin(async {
                    Err(RuntimeError::InvalidUserImageInput {
                        reason: "cache write failed".into(),
                    })
                });
            }
            self.2.lock().unwrap().insert(k.to_owned(), b.to_vec());
            Box::pin(async { Ok(()) })
        }
    }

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
    let loader = MemLoader(
        pdf.into(),
        AtomicUsize::new(0),
        Mutex::default(),
        AtomicBool::new(false),
    );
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
        loader.1.load(Ordering::SeqCst),
        1,
        "second call must hit page cache"
    );
    let txt_key = loader
        .2
        .lock()
        .unwrap()
        .keys()
        .find(|k| k.starts_with("cache/pdf_pages/") && k.ends_with(".txt"))
        .cloned()
        .expect("cache index written");

    // Corrupt cache index values must not panic/OOM and must fall back to re-rendering.
    for bad in [b"999999999999/999999999999".as_slice(), b"0/22".as_slice()] {
        loader
            .2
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
    assert_eq!(loader.1.load(Ordering::SeqCst), 3);

    // Partial page cache write failure must not publish `{pfx}.txt`.
    loader.2.lock().unwrap().clear();
    loader.3.store(true, Ordering::SeqCst);
    let _ = proc
        .adapt_for_model(&stored, &loader, &caps, CancellationToken::new())
        .await
        .unwrap();
    assert!(!loader.2.lock().unwrap().contains_key(&txt_key));

    // Corrupt PDF bytes demote with artifact_id and rasterize failure reason.
    let bad_loader = MemLoader(
        Arc::from(b"not a pdf".as_slice()),
        AtomicUsize::new(0),
        Mutex::default(),
        AtomicBool::new(false),
    );
    let AdaptedMedia::DemoteToArtifact { note } = proc
        .adapt_for_model(&stored, &bad_loader, &caps, CancellationToken::new())
        .await
        .unwrap()
    else {
        panic!("corrupt PDF must demote");
    };
    assert!(note.contains("artifact_id=") && note.contains("failed to rasterize"));
}
