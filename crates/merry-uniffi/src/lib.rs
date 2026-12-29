//! UniFFI foreign-language bindings for Merry's headless agent facade and
//! interactive virtual-terminal TUI.
//!
//! This crate owns only FFI conversion, Tokio runtime hosting, and lifecycle
//! bridging. Session state, task ledger, artifacts, context compilation,
//! permissions, retries, and policy remain owned by `merry` and `merry-tui`.

mod agent;
mod auth;
mod builder;
mod config;
mod error;
mod logging;
mod media;
mod protocol;
mod run;
mod runtime;
#[cfg(test)]
mod tests;
#[cfg(feature = "tui")]
mod tui;

pub use agent::MerryAgent;
pub use auth::{BearerTokenResponder, HostBearerTokenProvider, HostBearerTokenRequest};
pub use builder::MerryAgentBuilder;
pub use config::{
    CompactionConfigRecord, CompactionPromptRecord, EphemeralContextScopeRecord,
    EphemeralTurnContextRecord, GenerationConfigRecord, HistoryRetentionModeKind,
    HistoryRetentionRecord, HookPointKind, HookSubscriptionsRecord, McpHeaderRecord,
    McpServerConfigRecord, OpenAiProtocolKind, ParallelToolCallsMode, PromptBlockRecord,
    PromptProfileRecord, ProviderConfig, ProxyPolicy, ReasoningVisibilityKind,
    StructuredOutputModeKind, StructuredOutputOptionsRecord, ToolHookFilterRecord,
    WorkspaceConfigRecord, WorkspaceLimitsRecord,
};
pub use error::{MerryErrorDomainKind, MerryFfiError, MerryRetryabilityKind};
pub use logging::{HostLogSink, LogLevel, LogRecord, install_log_sink};
pub use media::{MediaArtifactInfo, MediaAttachmentRecord, MediaKindRecord, MediaSourceRecord};
pub use protocol::{
    AgentRunMessage, CompactionOutcomeInfo, InteractiveInputItemInfo, InteractiveInputSnapshotInfo,
    QueuedInputInfo, ToolInvocationContentRecord, ToolInvocationItem, ToolInvocationResultItem,
    ToolSubmissionStatus,
};
pub use run::MerryAgentRun;
#[cfg(feature = "tui")]
pub use tui::{
    HostProcessOutput, HostProcessOutputStream, HostProcessRequest, HostProcessRunner,
    HostProcessTerminalStatus, MerryTuiSession, ProcessExecutionResponder, TerminalColorSupport,
    TuiAutoFallback, TuiLaunchMode, TuiOutputSink, TuiPermissionMode, TuiProcessMode,
    TuiSessionConfig, TuiThemePreset, VirtualTerminalOptions,
};

uniffi::setup_scaffolding!();

/// Returns the crate version embedded in this native library.
#[uniffi::export]
#[must_use]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}
