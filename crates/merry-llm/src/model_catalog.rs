//! Provider-neutral model discovery contracts.

use crate::{ModelCard, ModelName};
use std::{future::Future, pin::Pin};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

const MAX_OWNER_CHARS: usize = 256;
const MAX_DIAGNOSTIC_CHARS: usize = 512;

/// One model advertised by a provider catalog endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogEntry {
    id: ModelName,
    owner: Option<String>,
    card: Option<ModelCard>,
}

impl ModelCatalogEntry {
    /// Creates a validated model catalog entry.
    pub fn new(id: ModelName, owner: Option<&str>) -> Result<Self, ModelCatalogError> {
        let owner = owner.map(validate_owner).transpose()?;
        Ok(Self {
            id,
            owner,
            card: None,
        })
    }

    /// Attaches optional provider-supplied model card metadata.
    #[must_use]
    pub fn with_card(mut self, card: Option<ModelCard>) -> Self {
        self.card = card.filter(|value| !value.is_empty());
        self
    }

    /// Returns the provider model identifier.
    #[must_use]
    pub fn id(&self) -> &ModelName {
        &self.id
    }

    /// Returns optional provider-supplied ownership metadata.
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// Returns optional provider-supplied model card metadata.
    #[must_use]
    pub fn card(&self) -> Option<&ModelCard> {
        self.card.as_ref()
    }
}

/// A normalized, sorted provider model catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCatalog {
    models: Vec<ModelCatalogEntry>,
}

impl ModelCatalog {
    /// Creates a catalog sorted by model ID with duplicate IDs removed.
    #[must_use]
    pub fn new(mut models: Vec<ModelCatalogEntry>) -> Self {
        models.sort_by(|left, right| left.id.cmp(&right.id));
        models.dedup_by(|left, right| left.id == right.id);
        Self { models }
    }

    /// Creates a catalog preserving server-provided ordering while removing
    /// duplicate model IDs (keeping the first occurrence of each ID).
    #[must_use]
    pub fn from_ordered(models: Vec<ModelCatalogEntry>) -> Self {
        let mut seen = std::collections::BTreeSet::new();
        let mut deduped = Vec::with_capacity(models.len());
        for entry in models {
            if seen.insert(entry.id.clone()) {
                deduped.push(entry);
            }
        }
        Self { models: deduped }
    }

    /// Borrows the normalized model entries.
    #[must_use]
    pub fn models(&self) -> &[ModelCatalogEntry] {
        &self.models
    }

    /// Consumes the catalog and returns its normalized model entries.
    #[must_use]
    pub fn into_models(self) -> Vec<ModelCatalogEntry> {
        self.models
    }
}

/// Provider-neutral model discovery failure category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCatalogErrorKind {
    /// The endpoint does not expose model discovery.
    Unsupported,
    /// Provider authentication or authorization failed.
    Authentication,
    /// The provider rate-limited model discovery.
    RateLimited,
    /// The request failed at the transport layer.
    Transport,
    /// The provider returned an invalid or unsupported response.
    Protocol,
    /// Discovery was cancelled cooperatively.
    Cancelled,
}

/// A bounded provider-neutral model discovery error.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("model catalog error ({kind:?}): {diagnostic}")]
pub struct ModelCatalogError {
    kind: ModelCatalogErrorKind,
    diagnostic: String,
}

impl ModelCatalogError {
    /// Creates an error with a bounded, single-line diagnostic.
    #[must_use]
    pub fn new(kind: ModelCatalogErrorKind, diagnostic: &str) -> Self {
        Self {
            kind,
            diagnostic: sanitize_diagnostic(diagnostic),
        }
    }

    /// Creates a cooperative cancellation error.
    #[must_use]
    pub fn cancelled() -> Self {
        Self::new(
            ModelCatalogErrorKind::Cancelled,
            "model discovery cancelled",
        )
    }

    /// Returns the provider-neutral failure category.
    #[must_use]
    pub fn kind(&self) -> ModelCatalogErrorKind {
        self.kind
    }

    /// Borrows the bounded provider-neutral diagnostic.
    #[must_use]
    pub fn diagnostic(&self) -> &str {
        &self.diagnostic
    }
}

/// Boxed future used by the object-safe model catalog boundary.
pub type ModelCatalogFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ModelCatalog, ModelCatalogError>> + Send + 'a>>;

/// Object-safe provider model discovery boundary.
pub trait ModelCatalogProvider: Send + Sync {
    /// Lists models, stopping before new side effects when cancellation is observed.
    fn list_models<'a>(&'a self, cancellation_token: CancellationToken) -> ModelCatalogFuture<'a>;
}

/// Conservative bundled context window lookup for well-known model identifiers.
///
/// Used only when neither an explicit `context_window_tokens` override nor
/// provider-declared `ModelCapabilities::max_input_tokens` is configured.
/// Unknown or custom model names return `None` so callers fall back to their
/// configured default context window.
#[must_use]
pub fn bundled_model_context_window(model: &str) -> Option<u64> {
    let base = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    if base.starts_with("claude-3")
        || base.starts_with("claude-sonnet-4")
        || base.starts_with("claude-opus-4")
        || base.starts_with("claude-haiku-4")
    {
        return Some(200_000);
    }
    if base.starts_with("gpt-4.1") {
        return Some(1_047_576);
    }
    if base.starts_with("gpt-5") {
        return Some(272_000);
    }
    if base.starts_with("gpt-4o") || base.starts_with("gpt-4-turbo") {
        return Some(128_000);
    }
    if base == "o1"
        || base.starts_with("o1-")
        || base == "o3"
        || base.starts_with("o3-")
        || base.starts_with("o4-mini")
    {
        return Some(200_000);
    }
    if base.starts_with("gemini-2.5") || base.starts_with("gemini-2.0") {
        return Some(1_048_576);
    }
    None
}

fn validate_owner(owner: &str) -> Result<String, ModelCatalogError> {
    if owner.trim().is_empty() {
        return Err(ModelCatalogError::new(
            ModelCatalogErrorKind::Protocol,
            "model owner metadata must not be blank",
        ));
    }
    if owner.chars().any(char::is_control) {
        return Err(ModelCatalogError::new(
            ModelCatalogErrorKind::Protocol,
            "model owner metadata contains control characters",
        ));
    }
    if owner.chars().count() > MAX_OWNER_CHARS {
        return Err(ModelCatalogError::new(
            ModelCatalogErrorKind::Protocol,
            "model owner metadata exceeds 256 characters",
        ));
    }
    Ok(owner.to_owned())
}

fn sanitize_diagnostic(diagnostic: &str) -> String {
    let mut sanitized = String::with_capacity(diagnostic.len().min(MAX_DIAGNOSTIC_CHARS));
    let mut whitespace_pending = false;
    for character in diagnostic.chars() {
        if sanitized.chars().count() >= MAX_DIAGNOSTIC_CHARS {
            break;
        }
        if character.is_control() || character.is_whitespace() {
            whitespace_pending = !sanitized.is_empty();
            continue;
        }
        if whitespace_pending {
            sanitized.push(' ');
            whitespace_pending = false;
        }
        sanitized.push(character);
    }
    if sanitized.is_empty() {
        "model catalog operation failed".to_owned()
    } else {
        sanitized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, owner: Option<&str>) -> ModelCatalogEntry {
        ModelCatalogEntry::new(ModelName::new(id).expect("valid model"), owner)
            .expect("valid entry")
    }

    #[test]
    fn from_ordered_preserves_server_order_and_deduplicates_first_occurrence() {
        let catalog = ModelCatalog::from_ordered(vec![
            entry("gpt-5.4", Some("first")),
            entry("gpt-5-mini", Some("second")),
            entry("gpt-5.4", Some("duplicate")),
            entry("gpt-4.1", None),
            entry("gpt-5-mini", Some("duplicate-2")),
        ]);

        let ids: Vec<&str> = catalog
            .models()
            .iter()
            .map(|entry| entry.id().as_str())
            .collect();
        assert_eq!(ids, vec!["gpt-5.4", "gpt-5-mini", "gpt-4.1"]);
        assert_eq!(catalog.models()[0].owner(), Some("first"));
        assert_eq!(catalog.models()[1].owner(), Some("second"));
    }
}
