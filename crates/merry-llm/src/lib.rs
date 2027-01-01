//! Provider-facing traits and normalized model events for Merry.

pub mod auth;
pub mod capability;
pub mod content;
pub mod error;
pub mod event;
pub mod file_store;
pub mod model_card;
pub mod model_catalog;
pub mod output_progress;
pub mod provider;
pub mod provider_support;
pub mod receive_stream;
pub mod request;
pub mod request_extensions;
pub mod response;
pub mod retry;
#[cfg(any(test, feature = "test-utils"))]
pub mod testing;
pub mod tool;
pub mod usage;

pub use auth::{AuthTokenError, BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh};
pub use capability::{MediaCapabilities, ModelCapabilities, ReasoningInputReplay};
pub use content::{ModelContent, ModelContentPart, ModelMedia, ModelMediaSource, sha256_hex};
pub use error::{ModelError, ProviderErrorKind};
pub use event::ModelEvent;
pub use file_store::{
    ModelFileStore, ProviderFileHandle, ProviderFileUploadRequest, ProviderFileUploadSource,
};
pub use merry_core::{HttpProxyPolicy, ProxyUrl, ProxyUrlError};
pub use model_card::{
    ModelCard, ModelCost, ModelModalities, ModelStatus, ReasoningCapability, TokenCostMicros,
};
pub use model_catalog::{
    ModelCatalog, ModelCatalogEntry, ModelCatalogError, ModelCatalogErrorKind, ModelCatalogFuture,
    ModelCatalogProvider, bundled_model_context_window,
};
pub use output_progress::{ModelOutputProgress, OutputProgressTracker, StreamOutputKind};
pub use provider::{
    ModelEventStream, ModelProvider, ModelProviderFuture, ModelStreamContext, ProviderTierSpec,
};
pub use receive_stream::receive_model_stream;
pub use request::{
    GenerationConfig, ModelInputItem, ModelMessage, ModelMessageRole, ModelName, ModelReasoning,
    ModelRequest, ModelResponseFormat, ModelStructuredOutputFormat, ParallelToolCalls,
    ReasoningEffort, ReasoningReplayBlock, RequestContentHash, ToolChoice, ToolProfileHash,
};
pub use request_extensions::{
    MAX_EXTRA_BODY_DEPTH, ProviderExtraBody, ProviderExtraBodyError, ProviderHeaders,
    ProviderHeadersError, ResolvedHttpHeader,
};
pub use response::{FinishDetail, FinishReason, ModelOutput, ModelResponse};
pub use retry::{
    ModelRetryEvent, ModelRetryEventStream, ModelRetryPolicy, ModelRetryPolicyError,
    RetryModelStreamContext, RetryingModelProvider,
};
pub use tool::{
    ModelToolBatchContinuation, ModelToolCall, ModelToolCallBatch, ModelToolCallId,
    ModelToolContinuation, ModelToolResult, ModelToolResultContent, ToolArguments,
};
pub use usage::Usage;
