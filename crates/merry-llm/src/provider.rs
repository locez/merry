//! Model provider trait and stream context.

use crate::{ModelCapabilities, ModelError, ModelEvent, ModelFileStore, ModelRequest};
use futures_core::Stream;
use merry_core::{ProviderName, SessionId};
use std::{future::Future, pin::Pin, sync::Arc};
use tokio_util::sync::CancellationToken;

/// Boxed provider future used for object-safe async provider boundaries.
pub type ModelProviderFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Boxed stream of normalized model events.
pub type ModelEventStream =
    Pin<Box<dyn Stream<Item = Result<ModelEvent, ModelError>> + Send + 'static>>;

/// Context passed to model stream creation.
///
/// Dropping the setup future returned by `ModelProvider::stream_model` or the
/// returned `ModelEventStream` must stop provider work and avoid new side
/// effects. Cancelling the token asks producers to stop cooperatively and avoid
/// new side effects. A stream must not emit any event after `ModelEvent::Completed`.
#[derive(Debug, Clone)]
pub struct ModelStreamContext {
    cancellation_token: CancellationToken,
    session_id: Option<SessionId>,
    prompt_cache_key: Option<SessionId>,
}

impl ModelStreamContext {
    /// Creates a context with the provided cancellation token.
    #[must_use]
    pub fn new(cancellation_token: CancellationToken) -> Self {
        Self {
            cancellation_token,
            session_id: None,
            prompt_cache_key: None,
        }
    }

    /// Returns the cancellation token.
    #[must_use]
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Sets the owning runtime session ID for request-level correlation.
    #[must_use]
    pub fn with_session_id(mut self, session_id: SessionId) -> Self {
        self.session_id = Some(session_id);
        self
    }

    /// Returns the owning runtime session ID, if set.
    #[must_use]
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    /// Sets the provider prompt cache key hint.
    #[must_use]
    pub fn with_prompt_cache_key(mut self, prompt_cache_key: SessionId) -> Self {
        self.prompt_cache_key = Some(prompt_cache_key);
        self
    }

    /// Returns the provider prompt cache key hint.
    #[must_use]
    pub fn prompt_cache_key(&self) -> Option<&SessionId> {
        self.prompt_cache_key.as_ref()
    }
}

impl Default for ModelStreamContext {
    fn default() -> Self {
        Self {
            cancellation_token: CancellationToken::new(),
            session_id: None,
            prompt_cache_key: None,
        }
    }
}

/// Protocol-level declaration of a provider's selectable service-tier or speed parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderTierSpec {
    pub param_name: &'static str,
    pub options: &'static [&'static str],
}

impl ProviderTierSpec {
    #[must_use]
    pub fn supports(&self, value: &str) -> bool {
        self.options.contains(&value)
    }

    #[must_use]
    pub fn normalize(&self, value: &str) -> Option<&'static str> {
        self.options.iter().copied().find(|opt| *opt == value)
    }
}

/// Object-safe Merry model provider boundary.
pub trait ModelProvider: Send + Sync {
    /// Stable Merry-owned provider name.
    fn name(&self) -> &ProviderName;

    /// Provider/model capability declaration.
    fn capabilities(&self) -> &ModelCapabilities;

    /// Optional provider file store enabling upload-once media delivery.
    fn file_store(&self) -> Option<Arc<dyn ModelFileStore>> {
        None
    }

    /// Optional service-tier / speed parameter supported by this provider instance.
    fn tier_spec(&self) -> Option<ProviderTierSpec> {
        None
    }

    /// Currently active tier / speed value configured on this provider instance.
    fn active_tier(&self) -> Option<&'static str> {
        None
    }

    /// Returns a lightweight clone sharing the HTTP pool with `tier` applied.
    fn with_tier(&self, tier: Option<&str>) -> Result<Arc<dyn ModelProvider>, ModelError> {
        let detail = match tier {
            None => "configurable service tiers".to_owned(),
            Some(v) => format!("service tier {v:?}"),
        };
        Err(ModelError::invalid_request(format!(
            "provider {} does not support {detail}",
            self.name()
        )))
    }

    /// Starts streaming model events for a compiled provider input snapshot.
    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>>;
}
