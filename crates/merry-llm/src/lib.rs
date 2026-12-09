//! Provider-facing traits and normalized model events for Merry.

pub mod auth;
pub mod capability;
pub mod content;
pub mod error;
pub mod event;
pub mod model_catalog;
pub mod output_progress;
pub mod provider;
pub mod provider_support;
pub mod receive_stream;
pub mod request;
pub mod response;
pub mod retry;
#[cfg(any(test, feature = "test-utils"))]
pub mod testing;
pub mod tool;
pub mod usage;

pub use auth::{AuthTokenError, BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh};
pub use capability::ModelCapabilities;
pub use content::{ModelContent, ModelContentPart, ModelImage};
pub use error::{ModelError, ProviderErrorKind};
pub use event::ModelEvent;
pub use merry_core::{HttpProxyPolicy, ProxyUrl, ProxyUrlError};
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
    ReasoningEffort, RequestContentHash, ToolProfileHash,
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
