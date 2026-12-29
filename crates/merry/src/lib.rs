//! Public Rust facade for Merry.
//!
//! This crate is the interface layer for applications embedding Merry. It
//! exposes the high-level semantic agent API plus small components for runtime
//! construction: providers, profiles, tools, lifecycle hooks, events, and
//! stable errors. Lower-level crates still own their domains.
//!
//! # Context Windows And Lifecycle Hooks
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use merry::{
//!     AfterModelDecision, AgentBuilder, BeforeModelDecision, BeforeToolDecision,
//!     CompactionConfig, HookRegistry, SessionId, ToolName, providers::openai_compatible,
//! };
//! use std::num::NonZeroU64;
//!
//! let provider = openai_compatible()
//!     .api_key("sk-...")?
//!     .model_name("gpt-4.1-mini")?
//!     .context_window_tokens(NonZeroU64::new(128_000).expect("non-zero"))
//!     .build()?;
//!
//! let hooks = HookRegistry::new()
//!     .before_model_step(|ctx| async move {
//!         if ctx.session_usage.is_some_and(|u| u.total.total_tokens >= 100_000) {
//!             return BeforeModelDecision::stop_turn("token budget exceeded", None);
//!         }
//!         BeforeModelDecision::continue_normally()
//!     })
//!     .before_tool_call_for([ToolName::new("run_shell")?], |_ctx| async move {
//!         BeforeToolDecision::deny("shell execution disabled")
//!     })
//!     .after_model_step(|_ctx| async move { AfterModelDecision::accept() });
//!
//! let agent = AgentBuilder::new(SessionId::new("demo")?)
//!     .provider(provider)
//!     .compaction(CompactionConfig::default())
//!     .hooks(hooks)
//!     .build()?;
//!
//! let _result = agent.run("Summarize the workspace.").await?;
//! agent.close().await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Unified Sessions, Ephemeral Context & Structured Output
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use merry::{
//!     AgentBuilder, EphemeralContextScope, EphemeralTurnContext, PromptBlock, RuntimeEvent,
//!     SessionId, StructuredOutputConfig, StructuredOutputMode, providers::openai_compatible,
//! };
//! use schemars::JsonSchema;
//! use serde::Deserialize;
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct Summary {
//!     verdict: String,
//! }
//!
//! let provider = openai_compatible()
//!     .api_key("sk-...")?
//!     .model_name("gpt-4.1-mini")?
//!     .build()?;
//!
//! let agent = AgentBuilder::new(SessionId::new("session-demo")?)
//!     .provider(provider)
//!     .build()?;
//!
//! // Long-lived session on the unified AgentRun handle:
//! let run = agent.start_session()?;
//! let (mut events, input, control) = run.split();
//! input.submit("Inspect the workspace.").await?;
//! input.steer("Focus on public API changes.").await?;
//! while let Some(event) = events.next_event().await? {
//!     match event {
//!         RuntimeEvent::AgentRunStateChanged { .. } => {}
//!         RuntimeEvent::AssistantMessage { text, .. } => {
//!             println!("{text}");
//!             break;
//!         }
//!         _ => {}
//!     }
//! }
//! control.close().await?;
//! events.wait_until_closed().await?;
//!
//! // Turn-scoped ephemeral context + configurable structured output transport:
//! let ephemeral = EphemeralTurnContext::new(
//!     vec![PromptBlock::new("ide", "Open file: src/lib.rs")?],
//!     EphemeralContextScope::FirstStep,
//! )?;
//! let _turn = agent
//!     .run_with_ephemeral_context("Explain this file.", ephemeral)
//!     .await?;
//! let _structured = agent
//!     .run_structured_with_config::<Summary>(
//!         "Give a one-line verdict.",
//!         StructuredOutputConfig::new().with_mode(StructuredOutputMode::Auto),
//!     )
//!     .await?;
//!
//! agent.close().await?;
//! # Ok(())
//! # }
//! ```

mod agent;
pub mod binding;
pub mod coding;
mod errors;
pub mod events;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod media {
    //! Multimodal media types, scoped session handle, and pluggable storage/processing traits.

    pub use merry_core::{ArtifactId, MediaKind, MediaSummary, MimeType};
    pub use merry_llm::MediaCapabilities;
    pub use merry_runtime::{
        AdaptedMedia, DefaultMediaProcessor, DefaultProviderFileCache, MediaBlobStore,
        MediaBytesLoader, MediaHandle, MediaProcessor, ProviderFileCache, StoredMediaRef,
        UserMediaInput, UserMediaSource, UserMessageInput,
    };
}
pub mod observability;
pub mod paths;
pub mod permissions;
pub mod process;
mod profile;
pub mod profiles;
pub mod providers;
#[doc(hidden)]
pub mod runtime {
    //! Explicit low-level runtime escape hatch for advanced integrations.

    pub use merry_core::{RuntimeJournalEvent, RuntimeJournalPayload};
    pub use merry_runtime::{
        Agent as RuntimeAgent, AgentConfig, AgentControl, AgentError as RuntimeAgentError,
        AgentEventStream, AgentInput, AgentRun, AgentRunMessage, AgentSubagentSettings,
        AgentTurnResult, CitationCompactionPolicy, DEFAULT_CONTEXT_WINDOW_FALLBACK_TOKENS,
        DEFAULT_FOREGROUND_WAIT_BUDGET_SECS, DurableMemory, FinalOutputContract,
        GlobalInstructionSection, GlobalInstructions, LoadedSession, MAX_GLOBAL_INSTRUCTIONS_BYTES,
        MemoryLayout, ProjectRules, RegisteredTool, Runtime, RuntimeBuilder, RuntimeError,
        RuntimeModelRole, RuntimeProfile, RuntimeProfileBuilder, SessionReservation,
        SessionStoreError, SkillCatalog, SkillError, SkillLoadWarning, StepContext, StepInput,
        StructuredOutputConfig, StructuredOutputMode, SubagentConfig, SubagentLimitBehavior,
        ToolExecutionContext, ToolExecutionError, ToolExecutionOutcome, ToolExecutor,
        ToolExecutorFuture, TurnBudget, TurnRequest,
    };
    pub use merry_runtime::{
        InMemorySessionStore, IntoSessionStore, SessionBlobEntry, SessionBlobKey,
        SessionBlobPrefix, SessionReservationGuard, SessionStore, SessionStoreFuture,
    };
}
/// Rust-only lifetime-bearing adapter types for advanced hosts.
///
/// Foreign-language bindings must use [`binding`], whose owned protocol does
/// not expose Rust lifetimes. This module is intentionally separate from that
/// FFI contract and is hidden from generated API documentation.
#[doc(hidden)]
pub mod rust {
    pub use super::agent::{
        AgentRun, AgentRunMessage, ToolInvocation, ToolInvocationBatch, ToolInvocationContent,
        ToolInvocationContentError, ToolInvocationResult, ToolInvocationSubmission,
    };
    pub use super::stream::StructuredAgentRun;
}
mod run_result;
mod stream;
pub mod tools;

pub use agent::{Agent, AgentBuilder, RunResult, TaskInput};
pub use errors::{AgentBuildError, AgentError, AgentProfileError};
pub use merry_core::{
    ContextWindowSource, HttpProxyPolicy, ProxyUrl, ProxyUrlError, RuntimeEvent, SessionId,
    ToolCallArguments, ToolName, ToolOutput,
};
pub use merry_llm::{
    AuthTokenError, BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh, GenerationConfig,
    ModelName, ModelProvider, ModelRetryPolicy, ParallelToolCalls, ProviderTierSpec,
    ReasoningEffort, ToolChoice,
};
pub use merry_runtime::{
    AUTO_COMPACT_THRESHOLD_PERCENT, AfterModelDecision, AfterModelStepContext,
    AfterToolCallContext, AfterToolDecision, AgentCapabilities, AgentConfig, AgentControl,
    AgentInput, AgentInputItem, AgentInputSnapshot, AgentLoopBlockedReason, AgentLoopConfig,
    AgentLoopConfigError, AgentLoopStatus, AgentModelSelection, AgentProcessExecutionUpdate,
    AgentSettingsUpdate, AgentSubagentSettings, AgentTurnResult, ArchiveConfig,
    BeforeModelDecision, BeforeModelStepContext, BeforeToolCallContext, BeforeToolDecision,
    BridgePolicy, CitationCompactionPolicy, CompactionConfig, CompactionError, CompactionOutcome,
    CompactionPrompt, EphemeralContextScope, EphemeralTurnContext, FINAL_OUTPUT_TOOL_NAME,
    FileSessionStore, FinalOutput, GlobalInstructionSection, GlobalInstructions,
    HandoffDistillOutcome, HistoryRetention, HookDecision, HookError, HookFuture, HookInvocation,
    HookInvocationId, HookPoint, HookRegistry, HookRequest, HookSubscriptions, InputDelivery,
    InterruptReason, MAX_GLOBAL_INSTRUCTIONS_BYTES, PendingSessionHandoff, PromptBlock,
    PromptError, PromptProfile, QueuedInputId, ReasoningVisibility, RuntimeHookHandler,
    RuntimeModelRole, SessionPreview, SessionPreviewMessage, SessionPreviewRole,
    StructuredOutputConfig, StructuredOutputMode, StructuredOutputRetryPolicy, ToolFailurePolicy,
    ToolHookFilter, TurnBudget, TurnRequest,
};
pub use merry_runtime::{
    InMemorySessionStore, IntoSessionStore, SessionBlobEntry, SessionBlobKey, SessionBlobPrefix,
    SessionReservation, SessionReservationGuard, SessionStore, SessionStoreError,
    SessionStoreFuture,
};
pub use profile::{AgentProfile, AgentProfileContext};
pub use stream::{AgentEventStream, StructuredAgentEventStream, StructuredRunResult};
pub use tools::{Tool, ToolBuildError, ToolSpec, tool};
