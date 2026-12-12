use super::{ContextError, DEFAULT_EFFECTIVE_CONTEXT_WINDOW_PERCENT};
use crate::DEFAULT_CONTEXT_WINDOW_FALLBACK_TOKENS;
use merry_core::ContextWindowSource;
use std::num::NonZeroU64;

/// Context window limit supplied by a model card or catalog alongside its
/// provenance so runtime budget reporting preserves source accuracy without
/// mutating shared provider capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogContextWindowHint {
    /// Window reported by the provider's own `/models` catalog for the model.
    ProviderCatalog(NonZeroU64),
    /// Window resolved from a local/synced model-card registry (e.g. `models.dev`).
    ModelRegistry(NonZeroU64),
}

impl CatalogContextWindowHint {
    /// Returns the non-zero token limit.
    #[must_use]
    pub const fn tokens(self) -> NonZeroU64 {
        match self {
            Self::ProviderCatalog(tokens) | Self::ModelRegistry(tokens) => tokens,
        }
    }
}

/// Share of the dynamic body budget that starts automatic compaction.
///
/// This is the same single percentage grok-build uses for `should_auto_compact`.
pub const AUTO_COMPACT_THRESHOLD_PERCENT: u8 = 85;

/// Derived context body budget and the one compaction trigger.
///
/// The budget subtracts cacheable stable-prefix tokens and output reserve from
/// an effective model context window. Automatic compaction starts when the
/// dynamic body reaches [`AUTO_COMPACT_THRESHOLD_PERCENT`] of that body budget.
/// Whether a request can be sent is still the body budget itself. The budget
/// does not perform token estimation or mutate runtime state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    effective_window_tokens: u64,
    stable_prefix_tokens: u64,
    output_reserve_tokens: u64,
    body_budget_tokens: u64,
    compact_at_tokens: u64,
}

impl ContextBudget {
    /// Calculates the dynamic-body budget and its compaction trigger using
    /// [`AUTO_COMPACT_THRESHOLD_PERCENT`].
    pub fn from_window(
        resolved_context_window_tokens: u64,
        effective_context_window_percent: u8,
        stable_prefix_tokens: u64,
        output_reserve_tokens: u64,
    ) -> Result<Self, ContextError> {
        Self::from_window_with_compaction_threshold(
            resolved_context_window_tokens,
            effective_context_window_percent,
            stable_prefix_tokens,
            output_reserve_tokens,
            AUTO_COMPACT_THRESHOLD_PERCENT,
        )
    }

    /// Calculates the dynamic-body budget and its compaction trigger with an
    /// explicit automatic compaction threshold percentage (`1..=100`).
    pub fn from_window_with_compaction_threshold(
        resolved_context_window_tokens: u64,
        effective_context_window_percent: u8,
        stable_prefix_tokens: u64,
        output_reserve_tokens: u64,
        compaction_threshold_percent: u8,
    ) -> Result<Self, ContextError> {
        if !(1..=100).contains(&effective_context_window_percent) {
            return Err(ContextError::InvalidBudget {
                reason: "effective context window percent must be between 1 and 100",
            });
        }
        if !(1..=100).contains(&compaction_threshold_percent) {
            return Err(ContextError::InvalidBudget {
                reason: "compaction threshold percent must be between 1 and 100",
            });
        }

        let effective_window_tokens = apply_effective_window_percent(
            resolved_context_window_tokens,
            effective_context_window_percent,
        )?;
        let reserved_tokens = stable_prefix_tokens
            .checked_add(output_reserve_tokens)
            .ok_or(ContextError::InvalidBudget {
                reason: "reserved context tokens overflowed",
            })?;
        let body_budget_tokens = effective_window_tokens.checked_sub(reserved_tokens).ok_or(
            ContextError::InvalidBudget {
                reason: "effective context window must exceed stable prefix and output reserve",
            },
        )?;
        if body_budget_tokens == 0 {
            return Err(ContextError::InvalidBudget {
                reason: "body budget must be greater than zero",
            });
        }

        let compact_at_tokens =
            compaction_threshold_tokens(body_budget_tokens, compaction_threshold_percent)?;

        Ok(Self {
            effective_window_tokens,
            stable_prefix_tokens,
            output_reserve_tokens,
            body_budget_tokens,
            compact_at_tokens,
        })
    }

    /// Context window after applying the effective window percentage.
    #[must_use]
    pub fn effective_window_tokens(&self) -> u64 {
        self.effective_window_tokens
    }

    /// Tokens reserved for cacheable stable-prefix messages and tool profile.
    #[must_use]
    pub fn stable_prefix_tokens(&self) -> u64 {
        self.stable_prefix_tokens
    }

    /// Tokens reserved for model output.
    #[must_use]
    pub fn output_reserve_tokens(&self) -> u64 {
        self.output_reserve_tokens
    }

    /// Remaining token budget for dynamic body content.
    #[must_use]
    pub fn body_budget_tokens(&self) -> u64 {
        self.body_budget_tokens
    }

    /// Dynamic-body size that starts automatic compaction.
    #[must_use]
    pub fn compact_at_tokens(&self) -> u64 {
        self.compact_at_tokens
    }
}

fn compaction_threshold_tokens(
    body_budget_tokens: u64,
    threshold_percent: u8,
) -> Result<u64, ContextError> {
    let scaled = body_budget_tokens
        .checked_mul(u64::from(threshold_percent))
        .ok_or(ContextError::InvalidBudget {
            reason: "compaction threshold calculation overflowed",
        })?;
    Ok(scaled.div_ceil(100).clamp(1, body_budget_tokens))
}

fn apply_effective_window_percent(
    resolved_context_window_tokens: u64,
    effective_context_window_percent: u8,
) -> Result<u64, ContextError> {
    resolved_context_window_tokens
        .checked_mul(u64::from(effective_context_window_percent))
        .and_then(|value| value.checked_div(100))
        .ok_or(ContextError::InvalidBudget {
            reason: "effective context window calculation overflowed",
        })
}

/// Resolved model context window and the metadata source that supplied it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedContextWindow {
    tokens: u64,
    source: ContextWindowSource,
}

impl ResolvedContextWindow {
    /// Resolved context window size in tokens.
    #[must_use]
    pub fn tokens(&self) -> u64 {
        self.tokens
    }

    /// Source that supplied the resolved context window.
    #[must_use]
    pub fn source(&self) -> ContextWindowSource {
        self.source
    }
}

/// Resolves context window metadata without provider probing.
pub fn resolve_context_window(
    explicit_override: Option<u64>,
    provider_capability: Option<u64>,
    bundled_catalog_value: Option<u64>,
    fallback: u64,
) -> Result<ResolvedContextWindow, ContextError> {
    let (tokens, source) = if let Some(tokens) = explicit_override {
        (tokens, ContextWindowSource::ExplicitConfig)
    } else if let Some(tokens) = provider_capability {
        (tokens, ContextWindowSource::ProviderCapabilities)
    } else if let Some(tokens) = bundled_catalog_value {
        (tokens, ContextWindowSource::BundledCatalog)
    } else {
        (fallback, ContextWindowSource::Fallback)
    };

    if tokens == 0 {
        return Err(ContextError::InvalidContextWindow {
            reason: "resolved context window must be greater than zero",
        });
    }

    Ok(ResolvedContextWindow { tokens, source })
}

/// Resolves the context window for a request to `model`: explicit override,
/// then provider capability, then provider catalog hint, then registry hint or
/// bundled catalog, then fallback.
pub(crate) fn resolve_model_context_window(
    context_window_override: Option<u64>,
    provider_max_input_tokens: Option<u64>,
    catalog_hint: Option<CatalogContextWindowHint>,
    model: &str,
) -> Result<ResolvedContextWindow, ContextError> {
    let (provider_window, registry_window) = match catalog_hint {
        Some(CatalogContextWindowHint::ProviderCatalog(tokens)) => (
            provider_max_input_tokens.or(Some(tokens.get())),
            bundled_model_context_window(model),
        ),
        Some(CatalogContextWindowHint::ModelRegistry(tokens)) => {
            (provider_max_input_tokens, Some(tokens.get()))
        }
        None => (
            provider_max_input_tokens,
            bundled_model_context_window(model),
        ),
    };
    resolve_context_window(
        context_window_override,
        provider_window,
        registry_window,
        DEFAULT_CONTEXT_WINDOW_FALLBACK_TOKENS,
    )
}

/// Resolves the context window a request for `model` would use and returns it
/// after the default effective-window percentage.
pub fn resolve_effective_context_window(
    context_window_override: Option<u64>,
    provider_max_input_tokens: Option<u64>,
    model: &str,
) -> Result<u64, ContextError> {
    resolve_effective_context_window_with_hint(
        context_window_override,
        provider_max_input_tokens,
        None,
        model,
    )
}

/// Resolves the effective context window incorporating an optional
/// [`CatalogContextWindowHint`].
pub fn resolve_effective_context_window_with_hint(
    context_window_override: Option<u64>,
    provider_max_input_tokens: Option<u64>,
    catalog_hint: Option<CatalogContextWindowHint>,
    model: &str,
) -> Result<u64, ContextError> {
    let window = resolve_model_context_window(
        context_window_override,
        provider_max_input_tokens,
        catalog_hint,
        model,
    )?;
    let effective_window_tokens =
        apply_effective_window_percent(window.tokens(), DEFAULT_EFFECTIVE_CONTEXT_WINDOW_PERCENT)?;
    if effective_window_tokens == 0 {
        return Err(ContextError::InvalidBudget {
            reason: "effective context window must be greater than zero",
        });
    }
    Ok(effective_window_tokens)
}

pub use merry_llm::bundled_model_context_window;

/// Whether the dynamic body has reached the compaction threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointDecision {
    /// Dynamic body remains below the compaction threshold.
    Continue,
    /// Dynamic body reached the compaction threshold.
    Compact,
}

impl CheckpointDecision {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Compact => "compact",
        }
    }
}

/// Decides whether dynamic body growth has reached the compaction threshold.
#[must_use]
pub fn decide_checkpoint(dynamic_body_tokens: u64, budget: ContextBudget) -> CheckpointDecision {
    if dynamic_body_tokens >= budget.compact_at_tokens() {
        CheckpointDecision::Compact
    } else {
        CheckpointDecision::Continue
    }
}
