//! UniFFI adapter for a built Rust-owned [`merry::Agent`].

use crate::{
    config::{EphemeralTurnContextRecord, StructuredOutputOptionsRecord},
    error::{self, MerryFfiError},
    media::{self, MediaArtifactInfo, MediaAttachmentRecord},
    protocol::CompactionOutcomeInfo,
    run::MerryAgentRun,
    runtime,
};
use merry::{Agent, SessionStore, binding::wire};
use std::{path::Path, sync::Arc};

/// Built Rust-owned agent handle exported over UniFFI.
#[derive(uniffi::Object)]
pub struct MerryAgent {
    inner: Arc<Agent>,
    session_store: Option<Arc<dyn SessionStore>>,
}

impl MerryAgent {
    pub(crate) fn new(agent: Agent, session_store: Option<Arc<dyn SessionStore>>) -> Self {
        Self {
            inner: Arc::new(agent),
            session_store,
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl MerryAgent {
    /// Returns the session identifier owned by this agent.
    pub fn session_id(&self) -> String {
        self.inner.session_id().to_string()
    }

    /// Starts a single-task run with host-tool and hook handoff.
    pub fn stream(
        &self,
        task: String,
        attachments: Vec<MediaAttachmentRecord>,
        final_output_schema_json: Option<String>,
        final_output_options: Option<StructuredOutputOptionsRecord>,
        ephemeral_context: Option<EphemeralTurnContextRecord>,
    ) -> Result<Arc<MerryAgentRun>, MerryFfiError> {
        let input = media::attachments_to_task_input(task, attachments)?;
        let schema = final_output_schema_json
            .as_deref()
            .map(wire::parse_input_schema)
            .transpose()
            .map_err(error::protocol_error)?;
        let final_output = match (schema, final_output_options) {
            (Some(schema), options) => {
                let contract = merry::runtime::FinalOutputContract::with_config(
                    schema,
                    options
                        .map(StructuredOutputOptionsRecord::to_merry)
                        .unwrap_or_default(),
                )
                .map_err(|source| {
                    error::from_agent_error(merry::AgentError::FinalOutputContract { source })
                })?;
                Some(contract)
            }
            (None, Some(_)) => {
                return Err(error::config_error(
                    "final_output_options requires final_output_schema_json",
                ));
            }
            (None, None) => None,
        };
        let ephemeral_context = ephemeral_context
            .map(EphemeralTurnContextRecord::into_merry)
            .transpose()?;
        let _guard = runtime::enter();
        let run = self
            .inner
            .stream_with_owned_tool_handoff(input, final_output, ephemeral_context)
            .map_err(error::from_agent_error)?;
        Ok(Arc::new(MerryAgentRun::new(
            run,
            self.session_store.clone(),
        )))
    }

    /// Starts a long-lived session run supporting queued inputs, steering, and live control.
    pub fn start_session(&self) -> Result<Arc<MerryAgentRun>, MerryFfiError> {
        let _guard = runtime::enter();
        let run = self
            .inner
            .start_session_owned()
            .map_err(error::from_agent_error)?;
        Ok(Arc::new(MerryAgentRun::new(
            run,
            self.session_store.clone(),
        )))
    }

    /// Runs context compaction and returns the checkpoint summary if a compaction occurred.
    pub async fn compact(
        &self,
        focus: Option<String>,
        policy_json: Option<String>,
    ) -> Result<Option<CompactionOutcomeInfo>, MerryFfiError> {
        let policy = policy_json
            .as_deref()
            .map(wire::parse_compaction_policy)
            .transpose()
            .map_err(error::config_error)?;
        let outcome = self
            .inner
            .compact(focus, policy)
            .await
            .map_err(error::from_agent_error)?;
        Ok(outcome.as_ref().map(CompactionOutcomeInfo::from))
    }

    /// Persists the current session state to its configured store.
    pub async fn save_session(&self) -> Result<(), MerryFfiError> {
        self.inner
            .save_session()
            .await
            .map_err(error::from_agent_error)
    }

    /// Returns whether this agent session has been closed.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Ingests one media attachment into this session's durable media store.
    pub async fn media_ingest(
        &self,
        attachment: MediaAttachmentRecord,
    ) -> Result<MediaArtifactInfo, MerryFfiError> {
        let s = self.inner.media().ingest(attachment.into_merry(0)?).await;
        s.map(MediaArtifactInfo::from)
            .map_err(|e| error::from_agent_error(e.into()))
    }

    /// Lists all recorded media artifact summaries in this session.
    pub async fn media_list(&self) -> Vec<MediaArtifactInfo> {
        self.inner
            .media()
            .list()
            .await
            .into_iter()
            .map(MediaArtifactInfo::from)
            .collect()
    }

    /// Reads the raw bytes of a stored session media artifact.
    pub async fn media_read_bytes(&self, artifact_id: String) -> Result<Vec<u8>, MerryFfiError> {
        let id = media::parse_artifact_id(&artifact_id)?;
        let bytes = self
            .inner
            .media()
            .read_bytes(&id)
            .await
            .map_err(|e| error::from_agent_error(e.into()))?;
        Ok(bytes.to_vec())
    }

    /// Exports a stored session media artifact to `dest_path`.
    pub async fn media_export(
        &self,
        artifact_id: String,
        dest_path: String,
    ) -> Result<(), MerryFfiError> {
        if dest_path.trim().is_empty() {
            return Err(error::config_error("dest_path must not be empty"));
        }
        let id = media::parse_artifact_id(&artifact_id)?;
        self.inner
            .media()
            .export(&id, Path::new(&dest_path))
            .await
            .map_err(|e| error::from_agent_error(e.into()))
    }

    /// Closes the agent session and releases its session lock.
    pub async fn close(&self) -> Result<(), MerryFfiError> {
        self.inner.close().await.map_err(error::from_agent_error)
    }
}
