//! Deterministic context compiler and provider-neutral context state.
//!
//! This module is the stable facade for context contracts. Implementation
//! responsibilities live in focused child modules: budget calculation, owned
//! context input models, and deterministic provider-visible projection.

use thiserror::Error;

#[path = "context/budget.rs"]
mod budget;
#[path = "context/input.rs"]
mod input;
#[path = "context/projection.rs"]
mod projection;

pub(crate) use budget::resolve_model_context_window;
pub use budget::{
    AUTO_COMPACT_THRESHOLD_PERCENT, CatalogContextWindowHint, CheckpointDecision, ContextBudget,
    ResolvedContextWindow, bundled_model_context_window, decide_checkpoint, resolve_context_window,
    resolve_effective_context_window, resolve_effective_context_window_with_hint,
};
pub use input::{
    CompactedCheckpoint, CompactedCheckpointSummary, ContextEntry, ContextSummary,
    GlobalInstructionSection, GlobalInstructions, MAX_GLOBAL_INSTRUCTIONS_BYTES, ProjectRules,
    SessionContextSnapshot, TaskAnchor,
};
pub(crate) use projection::compacted_checkpoint_wrapper_token_ceiling;
pub use projection::{CompiledContext, CompiledContextSection, ContextCompiler};

/// Coding-agent fallback used when config, provider metadata, and model catalogs are absent.
pub const DEFAULT_CONTEXT_WINDOW_FALLBACK_TOKENS: u64 = 272_000;

/// Default share of the resolved model context window available to requests.
///
/// The runtime applies this percentage before subtracting the stable prefix and
/// output reserve.
pub(crate) const DEFAULT_EFFECTIVE_CONTEXT_WINDOW_PERCENT: u8 = 95;

/// Errors raised while constructing or compiling structured context.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ContextError {
    /// A required context field was blank.
    #[error("{field} must not be blank")]
    BlankField {
        /// Name of the invalid field.
        field: &'static str,
    },

    /// A context field contained unsupported control characters.
    #[error("{field} must not contain control characters other than newline or tab")]
    InvalidControlCharacter {
        /// Name of the invalid field.
        field: &'static str,
    },

    /// Context budget inputs could not produce a valid body budget.
    #[error("invalid context budget: {reason}")]
    InvalidBudget {
        /// Actionable reason the budget was rejected.
        reason: &'static str,
    },

    /// Context window metadata could not produce a valid window.
    #[error("invalid context window: {reason}")]
    InvalidContextWindow {
        /// Actionable reason the window was rejected.
        reason: &'static str,
    },

    /// Internal memory text was provided without provenance metadata.
    #[error("memory item {memory_id} has no provenance metadata")]
    MemoryWithoutEvidence {
        /// Memory identifier that failed provenance validation.
        memory_id: String,
    },

    /// A bounded context payload exceeded its maximum byte limit.
    #[error("{field} exceeds maximum size of {max_bytes} bytes")]
    PayloadTooLarge {
        /// Name of the oversized field.
        field: &'static str,
        /// Inclusive maximum size in UTF-8 bytes.
        max_bytes: usize,
    },
}

#[cfg(test)]
mod tests;
