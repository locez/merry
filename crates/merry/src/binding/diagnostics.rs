//! Language-neutral error classification for foreign-language bindings.
//!
//! Converts typed Rust facade errors into bounded, non-sensitive
//! [`MerryErrorInfo`] diagnostics so Python, UniFFI/Swift, and future SDKs
//! share one authoritative error taxonomy.

use crate::runtime::RuntimeError;
use crate::{AgentBuildError, AgentError, profiles::CodingAgentProfileBuildError};
use merry_core::{MerryErrorDomain, MerryErrorInfo, MerryRetryability};

const MAX_MESSAGE_CHARS: usize = 4096;

/// Classifies an [`AgentBuildError`] into a stable [`MerryErrorInfo`].
#[must_use]
pub fn classify_agent_build_error(error: &AgentBuildError) -> MerryErrorInfo {
    if let AgentBuildError::Runtime { source }
    | AgentBuildError::Profile {
        source: crate::AgentProfileError::Runtime { source },
    } = error
        && let Some(info) = store_info(source, error.diagnostic_code(), &error.to_string(), true)
    {
        return info;
    }

    let domain = match error {
        AgentBuildError::Tool { .. } => MerryErrorDomain::Tool,
        AgentBuildError::Runtime { .. } => MerryErrorDomain::Runtime,
        AgentBuildError::Profile { .. }
        | AgentBuildError::LoopConfig { .. }
        | AgentBuildError::MissingPrimaryProvider => MerryErrorDomain::Config,
    };

    build_error_info(
        error.diagnostic_code(),
        domain,
        MerryRetryability::UserActionRequired,
        &error.to_string(),
        Some("Review the provider, workspace, and tool configuration."),
        None,
    )
}

/// Classifies an [`AgentError`] into a stable [`MerryErrorInfo`].
#[must_use]
pub fn classify_agent_error(error: &AgentError) -> MerryErrorInfo {
    if let AgentError::Runtime {
        source: crate::runtime::RuntimeError::SessionClosed { session_id },
    } = error
    {
        return build_error_info(
            error.diagnostic_code(),
            MerryErrorDomain::Runtime,
            MerryRetryability::NotRetryable,
            &error.to_string(),
            Some("Create a new Agent or resume the session from its store after closing."),
            Some(("session_id", session_id.as_str())),
        );
    }

    if let AgentError::Runtime { source }
    | AgentError::Run {
        source: merry_runtime::AgentError::Runtime { source },
    } = error
    {
        if let Some(info) = store_info(source, error.diagnostic_code(), &error.to_string(), false) {
            return info;
        }
        if matches!(
            source,
            RuntimeError::InvalidUserImageInput { .. }
                | RuntimeError::Core {
                    source: merry_core::CoreError::InvalidMedia { .. },
                }
        ) {
            return build_error_info(
                error.diagnostic_code(),
                MerryErrorDomain::Config,
                MerryRetryability::UserActionRequired,
                &error.to_string(),
                Some("Review the attached media MIME type, dimensions, size, or source."),
                None,
            );
        }
    }

    let (domain, retryability, hint) = match error {
        AgentError::ToolInvocationBatchMismatch { .. }
        | AgentError::ToolInvocationBatchResolved
        | AgentError::ToolInvocationBatchPending
        | AgentError::ToolInvocationBatchNotPending
        | AgentError::Run {
            source:
                merry_runtime::AgentError::ToolInvocationsPending
                | merry_runtime::AgentError::NoPendingToolInvocations,
        } => (
            MerryErrorDomain::Tool,
            MerryRetryability::UserActionRequired,
            "Submit exactly one result for every invocation in the active batch.",
        ),
        AgentError::HookInvocationPending
        | AgentError::HookInvocationNotPending
        | AgentError::Run {
            source:
                merry_runtime::AgentError::HookInvocationPending
                | merry_runtime::AgentError::NoPendingHookInvocation,
        } => (
            MerryErrorDomain::Runtime,
            MerryRetryability::UserActionRequired,
            "Resolve the active hook invocation before advancing the run.",
        ),
        AgentError::AgentRunNotFinished
        | AgentError::AgentRunResultConsumed
        | AgentError::AgentRunResultMissing
        | AgentError::AgentRunProtocol { .. } => (
            MerryErrorDomain::Runtime,
            MerryRetryability::UserActionRequired,
            "Follow the run message and terminal-result lifecycle.",
        ),
        AgentError::FinalOutputContract { .. }
        | AgentError::Runtime {
            source: crate::runtime::RuntimeError::AgentLoopConfig { .. },
        }
        | AgentError::Run {
            source: merry_runtime::AgentError::Config { .. },
        } => (
            MerryErrorDomain::Config,
            MerryRetryability::UserActionRequired,
            "Review the structured output model and its JSON schema.",
        ),
        AgentError::StructuredOutputNotRecorded { .. }
        | AgentError::StructuredOutputDecode { .. } => (
            MerryErrorDomain::Runtime,
            MerryRetryability::NotRetryable,
            "Inspect the terminal run result before retrying structured decoding.",
        ),
        AgentError::Runtime {
            source:
                crate::runtime::RuntimeError::Compaction { .. }
                | crate::runtime::RuntimeError::CompactionModelRequest { .. }
                | crate::runtime::RuntimeError::CompactionModelWindowTooSmall { .. }
                | crate::runtime::RuntimeError::CompactionModelRequestTooLarge { .. }
                | crate::runtime::RuntimeError::CompactionModelSetup { .. }
                | crate::runtime::RuntimeError::CompactionModelStream { .. }
                | crate::runtime::RuntimeError::CompactionModelTruncated { .. },
        } => (
            MerryErrorDomain::Compaction,
            MerryRetryability::Unknown,
            "Inspect the compaction diagnostic and policy limits before retrying.",
        ),
        AgentError::ToolHandoffRequired => (
            MerryErrorDomain::Tool,
            MerryRetryability::UserActionRequired,
            "Use the host-tool handoff API for bridge tools.",
        ),
        AgentError::Run {
            source: merry_runtime::AgentError::ProducerTaskFailed { .. },
        } => (
            MerryErrorDomain::Runtime,
            MerryRetryability::NotRetryable,
            "Inspect the producer task panic diagnostic before starting a new run.",
        ),
        AgentError::Run { .. } => (
            MerryErrorDomain::Runtime,
            MerryRetryability::UserActionRequired,
            "Review the agent run lifecycle and returned diagnostic before retrying.",
        ),
        AgentError::Runtime { .. } => (
            MerryErrorDomain::Runtime,
            MerryRetryability::Unknown,
            "Inspect the returned diagnostic before retrying.",
        ),
    };

    build_error_info(
        error.diagnostic_code(),
        domain,
        retryability,
        &error.to_string(),
        Some(hint),
        None,
    )
}

fn store_info(e: &RuntimeError, code: &str, msg: &str, build: bool) -> Option<MerryErrorInfo> {
    let RuntimeError::SessionStore { source } = e else {
        return None;
    };
    use crate::runtime::SessionStoreError as E;
    use MerryErrorDomain::{Config, Runtime};
    use MerryRetryability::{NotRetryable, Retryable as Ry, Unknown, UserActionRequired as U};
    let unsup = if build { Config } else { Runtime };
    let br = |r| if r { Ry } else { NotRetryable };
    let (d, r, h, c) = match source {
        E::SessionNotFound { session_id: i, .. } => (Runtime, U, "Verify ID or store.", Some(i)),
        E::SessionAlreadyReserved { session_id: i } => (Runtime, Ry, "Close Agent/wait.", Some(i)),
        E::LockUnsupported => (Config, U, "Disable session_lock or add locking.", None),
        E::AsyncLockRequired { session_id: i } => (Config, U, "Use open() or unlock.", Some(i)),
        E::Unsupported { .. } => (unsup, U, "Use a capable store or change retention.", None),
        E::Backend { retryable: r, .. } => (Runtime, br(*r), "Check store backend error.", None),
        E::CommittedButNotSynced { .. } => (Runtime, Unknown, "Committed; dir sync failed.", None),
        E::UnsupportedFormatVersion { .. } => (Runtime, U, "Start new or remove old.", None),
        _ => return None,
    };
    let c = c.map(|i| ("session_id", i.as_str()));
    Some(build_error_info(code, d, r, msg, Some(h), c))
}

/// Classifies a [`CodingAgentProfileBuildError`] into a stable [`MerryErrorInfo`].
#[must_use]
pub fn classify_profile_build_error(error: &CodingAgentProfileBuildError) -> MerryErrorInfo {
    let message = match error {
        CodingAgentProfileBuildError::WorkspaceTools(_) => {
            "workspace tool configuration was rejected"
        }
        CodingAgentProfileBuildError::ProcessTool(_) => "process tool configuration was rejected",
        CodingAgentProfileBuildError::PermissionTool(_) => {
            "permission tool configuration was rejected"
        }
        CodingAgentProfileBuildError::Core(_) => {
            "workspace profile protocol configuration was rejected"
        }
        CodingAgentProfileBuildError::RuntimeProfile(_) => {
            "workspace runtime profile configuration was rejected"
        }
        CodingAgentProfileBuildError::HashSerialization(_) => {
            "workspace profile identity could not be created"
        }
        CodingAgentProfileBuildError::Prompt(_) => {
            "workspace profile prompt configuration was rejected"
        }
        CodingAgentProfileBuildError::WebToolBuild(_) => "web tool configuration was rejected",
    };
    profile_error_info(message)
}

/// Diagnostic for calling a builder method after `build` or `resume` consumed it.
#[must_use]
pub fn builder_consumed_error_info() -> MerryErrorInfo {
    build_error_info(
        "builder_consumed",
        MerryErrorDomain::Config,
        MerryRetryability::UserActionRequired,
        "agent builder has already been consumed",
        Some("Create a new builder after a failed consuming operation."),
        None,
    )
}

/// Diagnostic for an operation interrupted by cooperative cancellation.
#[must_use]
pub fn cancelled_operation_error_info() -> MerryErrorInfo {
    build_error_info(
        "operation_cancelled",
        MerryErrorDomain::Runtime,
        MerryRetryability::Cancelled,
        "the agent run was cancelled before the requested operation completed",
        Some("Inspect the terminal run result after cancellation."),
        None,
    )
}

/// Diagnostic for concurrent or invalid single-consumer run-state usage.
#[must_use]
pub fn run_state_error_info(message: &str) -> MerryErrorInfo {
    build_error_info(
        "runtime.run_state",
        MerryErrorDomain::Runtime,
        MerryRetryability::NotRetryable,
        message,
        Some("Do not use the same AgentRun concurrently; await the active operation first."),
        None,
    )
}

/// Diagnostic for provider configuration construction errors.
#[must_use]
pub fn provider_config_error_info(message: &str) -> MerryErrorInfo {
    build_error_info(
        "provider.config",
        MerryErrorDomain::Provider,
        MerryRetryability::UserActionRequired,
        message,
        Some("Review the provider configuration without exposing credentials."),
        None,
    )
}

/// Diagnostic for workspace profile configuration errors.
#[must_use]
fn profile_error_info(message: &str) -> MerryErrorInfo {
    build_error_info(
        "profile.config",
        MerryErrorDomain::Config,
        MerryRetryability::UserActionRequired,
        message,
        Some("Review the workspace profile and its path scopes."),
        None,
    )
}

/// Diagnostic for general configuration validation errors.
#[must_use]
pub fn config_error_info(message: &str) -> MerryErrorInfo {
    build_error_info(
        "config.invalid",
        MerryErrorDomain::Config,
        MerryRetryability::UserActionRequired,
        message,
        Some("Review the supplied configuration value."),
        None,
    )
}

/// Diagnostic for attempting to use a Cargo feature that was disabled at build time.
#[must_use]
pub fn feature_disabled_error_info(feature: &str, capability: &str) -> MerryErrorInfo {
    build_error_info(
        "feature.disabled",
        MerryErrorDomain::Config,
        MerryRetryability::UserActionRequired,
        &format!("{capability} requires the `{feature}` feature, which is disabled in this build"),
        Some("Rebuild with the required feature enabled or choose a supported configuration."),
        None,
    )
}

/// Diagnostic for invalid binding protocol input payloads.
#[must_use]
pub fn protocol_error_info(message: &str) -> MerryErrorInfo {
    build_error_info(
        "protocol.invalid",
        MerryErrorDomain::Runtime,
        MerryRetryability::UserActionRequired,
        message,
        Some("Use the documented provider-neutral JSON protocol."),
        None,
    )
}

/// Diagnostic for internal protocol serialization failures.
#[must_use]
pub fn serialization_error_info(error: &serde_json::Error) -> MerryErrorInfo {
    build_error_info(
        "protocol.serialization",
        MerryErrorDomain::Runtime,
        MerryRetryability::NotRetryable,
        &error.to_string(),
        Some("The Rust-owned protocol could not be serialized."),
        None,
    )
}

/// Builds a bounded, control-character-sanitized [`MerryErrorInfo`].
#[must_use]
pub fn build_error_info(
    code: &str,
    domain: MerryErrorDomain,
    retryability: MerryRetryability,
    message: &str,
    hint: Option<&str>,
    context: Option<(&str, &str)>,
) -> MerryErrorInfo {
    let bounded = bounded_message(message);
    let mut builder = MerryErrorInfo::builder(code, domain.clone(), &bounded, retryability.clone());
    if let Some(hint) = hint {
        builder = builder.hint(hint);
    }
    if let Some((key, value)) = context {
        builder = builder.context(key, value);
    }
    match builder.build() {
        Ok(info) => info,
        Err(_) => MerryErrorInfo::builder(
            "runtime.diagnostic",
            domain,
            "native Merry operation failed",
            retryability,
        )
        .build()
        .expect("static fallback MerryErrorInfo is always valid"),
    }
}

/// Strips control characters and truncates a diagnostic message to a safe bound.
#[must_use]
fn bounded_message(message: &str) -> String {
    let mut bounded = String::new();
    for character in message.chars() {
        if character.is_control() {
            if !bounded.is_empty() && !bounded.ends_with(' ') {
                bounded.push(' ');
            }
        } else {
            bounded.push(character);
        }
        if bounded.chars().count() >= MAX_MESSAGE_CHARS {
            break;
        }
    }
    let bounded = bounded.trim().to_owned();
    if bounded.is_empty() {
        "native Merry operation failed".to_owned()
    } else {
        bounded
    }
}
