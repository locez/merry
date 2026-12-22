use crate::{
    CitationCompactionPolicy, RuntimeBuilder, RuntimeModelRole, UserImageInput,
    memory::{MemoryActivationSource, StoredMemoryActivationSource},
    model_config::RuntimeModelConfigs,
    runtime::{
        Runtime,
        tests::support::{
            common::{
                completed_event_with, model_configs_with_primary, model_name, named_model,
                runtime_inner_with, session_id,
            },
            model_provider::{RecordingModelProvider, ScriptedModelProviderResponse},
        },
    },
};
use merry_core::SessionId;
use merry_llm::{FinishReason, ModelCapabilities, ModelOutput};
use std::{num::NonZeroUsize, sync::Arc};

pub(in crate::runtime::tests) fn runtime_with_provider_and_memory_source<S>(
    session: &str,
    provider: RecordingModelProvider,
    source: S,
) -> Runtime
where
    S: MemoryActivationSource + 'static,
{
    Runtime {
        inner: Arc::new(runtime_inner_with(
            session_id(session),
            NonZeroUsize::new(16).expect("non-zero buffer"),
            model_configs_with_primary(provider),
            Arc::new(source),
        )),
    }
}

pub(in crate::runtime::tests) fn runtime_with_provider(
    session: &str,
    provider: RecordingModelProvider,
) -> Runtime {
    runtime_with_provider_and_memory_source(session, provider, StoredMemoryActivationSource)
}

pub(in crate::runtime::tests) fn runtime_without_provider_with_memory_source<S>(
    session: &str,
    source: S,
) -> Runtime
where
    S: MemoryActivationSource + 'static,
{
    Runtime {
        inner: Arc::new(runtime_inner_with(
            session_id(session),
            NonZeroUsize::new(16).expect("non-zero buffer"),
            RuntimeModelConfigs::default(),
            Arc::new(source),
        )),
    }
}

pub(in crate::runtime::tests) fn test_png(byte: u8) -> UserImageInput {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    bytes.extend_from_slice(&[byte; 56]);
    UserImageInput::png("[Image #1]", bytes, 16, 16).expect("valid test png")
}

pub(in crate::runtime::tests) fn compactor_provider(
    summaries: Vec<&str>,
) -> RecordingModelProvider {
    let responses = summaries
        .into_iter()
        .map(|text| {
            ScriptedModelProviderResponse::Stream(vec![Ok(completed_event_with(
                vec![ModelOutput::text(text)],
                FinishReason::Stop,
            ))])
        })
        .collect();
    RecordingModelProvider::with_script_and_capabilities(
        responses,
        ModelCapabilities::new(true, true, false, true, Some(256_000), None)
            .expect("valid compactor capabilities"),
    )
}

pub(in crate::runtime::tests) fn primary_compaction_provider() -> RecordingModelProvider {
    RecordingModelProvider::with_script_and_capabilities(
        Vec::new(),
        ModelCapabilities::new(true, true, false, true, Some(64_000), None)
            .expect("valid primary capabilities"),
    )
}

pub(in crate::runtime::tests) fn compaction_policy() -> CitationCompactionPolicy {
    CitationCompactionPolicy::new(Some(512), Some(16_384), 1).expect("valid policy")
}

pub(in crate::runtime::tests) fn compacting_builder(
    id: SessionId,
    summaries: Vec<&str>,
) -> RuntimeBuilder {
    Runtime::builder(id)
        .model_provider(Arc::new(primary_compaction_provider()), model_name())
        .model_provider_for_role(
            RuntimeModelRole::ContextCompaction,
            Arc::new(compactor_provider(summaries)),
            named_model("fake/compactor"),
        )
}
