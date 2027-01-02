use crate::{StoredMediaRef, UserMediaInput, tool::proposal::ActionExecutionEvidence};
use merry_core::{ArtifactId, ErrorInfo, ToolCallResultStatus, ToolOutput};

/// Domain-level result from a tool execution.
///
/// Executors supply full output and may omit its presentation-only envelope
/// from a separate model body. Runtime owns persistence, events, and ledger
/// updates; an absent model body preserves the full result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecutionOutcome {
    status: ToolCallResultStatus,
    content: ToolResultContent,
    diagnostic: Option<ErrorInfo>,
    execution_evidence: Option<ActionExecutionEvidence>,
}

/// Full output, optional model body, media items, and artifact ids kept together through admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolResultContent {
    full: ToolOutput,
    model: Option<Box<ToolOutput>>,
    media: Vec<UserMediaInput>,
    ingested_media: Vec<StoredMediaRef>,
    artifacts: Vec<ArtifactId>,
}

impl From<ToolOutput> for ToolResultContent {
    fn from(full: ToolOutput) -> Self {
        Self {
            full,
            model: None,
            media: Vec::new(),
            ingested_media: Vec::new(),
            artifacts: Vec::new(),
        }
    }
}

impl ToolResultContent {
    pub(crate) fn full(&self) -> &ToolOutput {
        &self.full
    }

    pub(crate) fn model(&self) -> Option<&ToolOutput> {
        self.model.as_deref()
    }

    pub(crate) fn media(&self) -> &[UserMediaInput] {
        &self.media
    }

    pub(crate) fn artifacts(&self) -> &[ArtifactId] {
        &self.artifacts
    }

    pub(crate) fn replace_full(&mut self, output: ToolOutput) {
        self.full = output;
        self.model = None;
    }

    pub(crate) fn set_model(&mut self, model: ToolOutput) {
        self.model = Some(Box::new(model));
    }

    pub(crate) fn set_ingested_media(&mut self, media: Vec<StoredMediaRef>) {
        self.media.clear();
        self.ingested_media = media;
    }

    pub(crate) fn with_model(mut self, model: ToolOutput) -> Self {
        self.model = Some(Box::new(model));
        self
    }

    pub(crate) fn with_media_item(mut self, media: UserMediaInput) -> Self {
        self.media.push(media);
        self
    }

    pub(crate) fn with_media<I: IntoIterator<Item = UserMediaInput>>(mut self, media: I) -> Self {
        self.media.extend(media);
        self
    }

    pub(crate) fn with_artifact(mut self, artifact: ArtifactId) -> Self {
        self.artifacts.push(artifact);
        self
    }

    pub(crate) fn with_artifacts<I: IntoIterator<Item = ArtifactId>>(
        mut self,
        artifacts: I,
    ) -> Self {
        self.artifacts.extend(artifacts);
        self
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        ToolOutput,
        Option<ToolOutput>,
        Vec<UserMediaInput>,
        Vec<StoredMediaRef>,
        Vec<ArtifactId>,
    ) {
        (
            self.full,
            self.model.map(|content| *content),
            self.media,
            self.ingested_media,
            self.artifacts,
        )
    }
}

impl ToolExecutionOutcome {
    /// Creates a successful text result.
    #[must_use]
    pub fn succeeded_text(content: impl Into<String>) -> Self {
        Self::succeeded(ToolOutput::text(content))
    }

    /// Creates a successful JSON result.
    #[must_use]
    pub fn succeeded_json(content: impl Into<String>) -> Self {
        Self::succeeded(ToolOutput::json(content))
    }

    /// Creates a failed text result with a small diagnostic.
    ///
    /// Use this when the tool ran and produced a domain-level failure that
    /// should resolve the pending call durably.
    #[must_use]
    pub fn failed_text(content: impl Into<String>, diagnostic: ErrorInfo) -> Self {
        Self::failed(ToolOutput::text(content), diagnostic)
    }

    /// Creates a failed JSON result with a small diagnostic.
    ///
    /// Use this when the tool ran and produced a domain-level failure that
    /// should resolve the pending call durably.
    #[must_use]
    pub fn failed_json(content: impl Into<String>, diagnostic: ErrorInfo) -> Self {
        Self::failed(ToolOutput::json(content), diagnostic)
    }

    /// Returns the tool execution status.
    #[must_use]
    pub fn status(&self) -> ToolCallResultStatus {
        self.status
    }

    pub(crate) fn content_mut(&mut self) -> &mut ToolResultContent {
        &mut self.content
    }

    pub(crate) fn replace_output(&mut self, output: ToolOutput) {
        self.content.replace_full(output);
    }

    /// Borrows the exact full execution output.
    ///
    /// Runtime records this output before emitting the resolution event.
    #[must_use]
    pub fn content(&self) -> &ToolOutput {
        self.content.full()
    }

    /// Borrows the optional model-facing body instead of the full output.
    ///
    /// Runtime persists this body for request replay and compaction. Full tool
    /// output reads and presentation retain [`Self::content`].
    #[must_use]
    pub fn model_content(&self) -> Option<&ToolOutput> {
        self.content.model()
    }

    /// Supplies model-facing text without changing the full result output.
    ///
    /// Keep execution status, useful output, and completeness warnings in this
    /// body. Runtime rejects blank bodies before resolving the tool call.
    #[must_use]
    pub fn with_model_text(mut self, content: impl Into<String>) -> Self {
        self.content = self.content.with_model(ToolOutput::text(content));
        self
    }

    /// Supplies untrusted external model-facing text wrapped in a fresh
    /// [`crate::UntrustedFence`] without changing the full result output.
    ///
    /// Unicode bidirectional override and isolate control characters are
    /// stripped from the model-facing body while [`Self::content`] stays raw.
    #[must_use]
    pub fn with_untrusted_model_text(self, source: &str, content: &str) -> Self {
        self.with_model_text(crate::tool::fence_untrusted_text(source, content))
    }

    /// Supplies model-facing JSON without changing the full result output.
    ///
    /// The caller owns the JSON schema and must preserve actionable results.
    /// Runtime rejects blank bodies before resolving the tool call.
    #[must_use]
    pub fn with_model_json(mut self, content: impl Into<String>) -> Self {
        self.content = self.content.with_model(ToolOutput::json(content));
        self
    }

    /// Attaches one multimodal media item observed alongside this tool outcome.
    #[must_use]
    pub fn with_media_item(mut self, media: UserMediaInput) -> Self {
        self.content = self.content.with_media_item(media);
        self
    }

    /// Attaches multimodal media items observed alongside this tool outcome.
    #[must_use]
    pub fn with_media<I: IntoIterator<Item = UserMediaInput>>(mut self, media: I) -> Self {
        self.content = self.content.with_media(media);
        self
    }

    /// Borrows multimodal media items attached to this tool outcome.
    #[must_use]
    pub fn media(&self) -> &[UserMediaInput] {
        self.content.media()
    }

    /// Attaches one session artifact id produced by this tool outcome.
    #[must_use]
    pub fn with_artifact(mut self, artifact: ArtifactId) -> Self {
        self.content = self.content.with_artifact(artifact);
        self
    }

    /// Attaches session artifact ids produced by this tool outcome.
    #[must_use]
    pub fn with_artifacts<I: IntoIterator<Item = ArtifactId>>(mut self, artifacts: I) -> Self {
        self.content = self.content.with_artifacts(artifacts);
        self
    }

    /// Borrows session artifact ids attached to this tool outcome.
    #[must_use]
    pub fn artifacts(&self) -> &[ArtifactId] {
        self.content.artifacts()
    }

    /// Borrows the optional failure diagnostic.
    #[must_use]
    pub fn diagnostic(&self) -> Option<&ErrorInfo> {
        self.diagnostic.as_ref()
    }

    /// Borrows provider-invisible evidence produced by the actual execution.
    ///
    /// Runtime validates this internally against the approved proposal. It must
    /// not be rendered into tool results, provider continuations, or provider
    /// request payloads.
    #[must_use]
    pub fn execution_evidence(&self) -> Option<&ActionExecutionEvidence> {
        self.execution_evidence.as_ref()
    }

    /// Attaches provider-invisible evidence from the actual execution.
    #[must_use]
    pub fn with_execution_evidence(mut self, evidence: ActionExecutionEvidence) -> Self {
        self.execution_evidence = Some(evidence);
        self
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        ToolCallResultStatus,
        ToolResultContent,
        Option<ErrorInfo>,
        Option<ActionExecutionEvidence>,
    ) {
        (
            self.status,
            self.content,
            self.diagnostic,
            self.execution_evidence,
        )
    }

    pub(super) fn succeeded(content: ToolOutput) -> Self {
        Self {
            status: ToolCallResultStatus::Succeeded,
            content: content.into(),
            diagnostic: None,
            execution_evidence: None,
        }
    }

    pub(super) fn failed(content: ToolOutput, diagnostic: ErrorInfo) -> Self {
        Self {
            status: ToolCallResultStatus::Failed,
            content: content.into(),
            diagnostic: Some(diagnostic),
            execution_evidence: None,
        }
    }
}
