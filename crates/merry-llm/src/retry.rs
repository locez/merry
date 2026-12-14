//! Provider-neutral retry policy and wrapper.

use crate::{
    FinishReason, ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelOutput,
    ModelProvider, ModelProviderFuture, ModelRequest, ModelResponse, ModelStreamContext,
    ProviderErrorKind, ProviderTierSpec,
};
use futures_util::{StreamExt, stream};
use merry_core::ProviderName;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{pin::Pin, sync::Arc, time::Duration};
use tokio::time::Instant;

const DEFAULT_INITIAL_DELAY: Duration = Duration::from_secs(1);
const DEFAULT_MAX_DELAY: Duration = Duration::from_secs(120);
const DEFAULT_MAX_ELAPSED: Duration = Duration::from_secs(300);
const DEFAULT_QUOTA_WAIT_INITIAL_DELAY: Duration = Duration::from_secs(60);
const DEFAULT_QUOTA_WAIT_MAX_DELAY: Duration = Duration::from_secs(600);
const DEFAULT_QUOTA_WAIT_MAX_ELAPSED: Duration = Duration::from_secs(21_600);
const RETRY_STREAM_BUFFER: usize = 16;

/// Policy controlling automatic wait-and-resume when a provider rejects a turn
/// with 429 quota exhaustion (or a long-horizon 429 reset window).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaWaitPolicy {
    enabled: bool,
    initial_delay: Duration,
    max_delay: Duration,
    max_elapsed: Duration,
}

impl QuotaWaitPolicy {
    /// Returns a disabled quota-wait policy (strict fail-fast on quota exhaustion).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            initial_delay: DEFAULT_QUOTA_WAIT_INITIAL_DELAY,
            max_delay: DEFAULT_QUOTA_WAIT_MAX_DELAY,
            max_elapsed: DEFAULT_QUOTA_WAIT_MAX_ELAPSED,
        }
    }

    /// Returns the default enabled quota-wait policy (60s..600s fallback probe
    /// backoff, 6-hour total wait budget).
    #[must_use]
    pub const fn enabled_default() -> Self {
        Self {
            enabled: true,
            initial_delay: DEFAULT_QUOTA_WAIT_INITIAL_DELAY,
            max_delay: DEFAULT_QUOTA_WAIT_MAX_DELAY,
            max_elapsed: DEFAULT_QUOTA_WAIT_MAX_ELAPSED,
        }
    }

    /// Creates a validated quota-wait policy.
    pub fn new(
        enabled: bool,
        initial_delay: Duration,
        max_delay: Duration,
        max_elapsed: Duration,
    ) -> Result<Self, ModelRetryPolicyError> {
        if initial_delay.is_zero() {
            return Err(ModelRetryPolicyError::InitialDelayZero);
        }
        if max_delay < initial_delay {
            return Err(ModelRetryPolicyError::MaxDelayBeforeInitial);
        }
        if max_elapsed < initial_delay {
            return Err(ModelRetryPolicyError::MaxElapsedBeforeInitial);
        }
        Ok(Self {
            enabled,
            initial_delay,
            max_delay,
            max_elapsed,
        })
    }

    /// Returns whether automatic waiting on 429 quota exhaustion is enabled.
    #[must_use]
    pub const fn enabled(self) -> bool {
        self.enabled
    }

    /// Returns the initial fallback delay used when the provider omits a reset hint.
    #[must_use]
    pub const fn initial_delay(self) -> Duration {
        self.initial_delay
    }

    /// Returns the maximum fallback delay used when the provider omits a reset hint.
    #[must_use]
    pub const fn max_delay(self) -> Duration {
        self.max_delay
    }

    /// Returns the maximum total wall-clock wait budget for quota recovery in one turn.
    #[must_use]
    pub const fn max_elapsed(self) -> Duration {
        self.max_elapsed
    }
}

impl Default for QuotaWaitPolicy {
    fn default() -> Self {
        Self::disabled()
    }
}

/// Provider-neutral retry policy for one model turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelRetryPolicy {
    enabled: bool,
    max_attempts: usize,
    initial_delay: Duration,
    max_delay: Duration,
    max_elapsed: Duration,
    jitter: bool,
    quota_wait: QuotaWaitPolicy,
}

impl ModelRetryPolicy {
    /// Returns a disabled retry policy.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            max_attempts: 1,
            initial_delay: DEFAULT_INITIAL_DELAY,
            max_delay: DEFAULT_MAX_DELAY,
            max_elapsed: DEFAULT_MAX_ELAPSED,
            jitter: false,
            quota_wait: QuotaWaitPolicy::disabled(),
        }
    }

    /// Returns the default coding-agent retry policy.
    #[must_use]
    pub const fn coding_agent_default() -> Self {
        Self {
            enabled: true,
            max_attempts: 6,
            initial_delay: DEFAULT_INITIAL_DELAY,
            max_delay: DEFAULT_MAX_DELAY,
            max_elapsed: DEFAULT_MAX_ELAPSED,
            jitter: true,
            quota_wait: QuotaWaitPolicy::disabled(),
        }
    }

    /// Creates a validated retry policy.
    pub fn new(
        enabled: bool,
        max_attempts: usize,
        initial_delay: Duration,
        max_delay: Duration,
        max_elapsed: Duration,
        jitter: bool,
    ) -> Result<Self, ModelRetryPolicyError> {
        if max_attempts == 0 {
            return Err(ModelRetryPolicyError::MaxAttemptsZero);
        }
        if initial_delay.is_zero() {
            return Err(ModelRetryPolicyError::InitialDelayZero);
        }
        if max_delay < initial_delay {
            return Err(ModelRetryPolicyError::MaxDelayBeforeInitial);
        }
        if max_elapsed < initial_delay {
            return Err(ModelRetryPolicyError::MaxElapsedBeforeInitial);
        }

        Ok(Self {
            enabled,
            max_attempts,
            initial_delay,
            max_delay,
            max_elapsed,
            jitter,
            quota_wait: QuotaWaitPolicy::disabled(),
        })
    }

    /// Attaches an explicit quota-wait policy.
    #[must_use]
    pub const fn with_quota_wait(mut self, quota_wait: QuotaWaitPolicy) -> Self {
        self.quota_wait = quota_wait;
        self
    }

    /// Enables or disables automatic 429 quota-exhaustion waiting using default bounds.
    #[must_use]
    pub const fn with_quota_wait_enabled(mut self, enabled: bool) -> Self {
        self.quota_wait = if enabled {
            QuotaWaitPolicy::enabled_default()
        } else {
            QuotaWaitPolicy::disabled()
        };
        self
    }

    /// Disables automatic 429 quota-exhaustion waiting while preserving transient retries.
    #[must_use]
    pub const fn without_quota_wait(self) -> Self {
        self.with_quota_wait(QuotaWaitPolicy::disabled())
    }

    /// Returns whether retries are enabled.
    #[must_use]
    pub const fn enabled(self) -> bool {
        self.enabled
    }

    /// Returns the maximum number of attempts for one model turn.
    #[must_use]
    pub const fn max_attempts(self) -> usize {
        self.max_attempts
    }

    /// Returns the first retry delay.
    #[must_use]
    pub const fn initial_delay(self) -> Duration {
        self.initial_delay
    }

    /// Returns the maximum delay before a single retry.
    #[must_use]
    pub const fn max_delay(self) -> Duration {
        self.max_delay
    }

    /// Returns the maximum elapsed retry budget for one model turn.
    #[must_use]
    pub const fn max_elapsed(self) -> Duration {
        self.max_elapsed
    }

    /// Returns whether retry delays are jittered.
    #[must_use]
    pub const fn jitter(self) -> bool {
        self.jitter
    }

    /// Returns the configured quota-wait policy.
    #[must_use]
    pub const fn quota_wait(self) -> QuotaWaitPolicy {
        self.quota_wait
    }

    /// Returns whether automatic 429 quota-exhaustion waiting is enabled.
    #[must_use]
    pub const fn quota_wait_enabled(self) -> bool {
        self.quota_wait.enabled()
    }

    /// Returns whether this policy can perform regular transient retries.
    #[must_use]
    pub const fn can_retry(self) -> bool {
        self.enabled && self.max_attempts > 1
    }

    /// Returns whether requests must pass through [`RetryingModelProvider`]
    /// (either regular transient retries or 429 quota waiting is enabled).
    #[must_use]
    pub const fn needs_retry_wrapper(self) -> bool {
        self.can_retry() || self.quota_wait.enabled()
    }

    fn classify_retry_mode(self, error: &ModelError) -> Option<RetryMode> {
        match error.kind() {
            ProviderErrorKind::QuotaExceeded => {
                self.quota_wait.enabled().then_some(RetryMode::QuotaWait)
            }
            ProviderErrorKind::RateLimited => {
                if self.quota_wait.enabled()
                    && error
                        .retry_after()
                        .is_some_and(|delay| delay > self.max_delay)
                {
                    Some(RetryMode::QuotaWait)
                } else if self.can_retry() {
                    Some(RetryMode::Transient)
                } else {
                    None
                }
            }
            ProviderErrorKind::InvalidToolCall | ProviderErrorKind::Unavailable => {
                self.can_retry().then_some(RetryMode::Transient)
            }
            ProviderErrorKind::InvalidRequest
            | ProviderErrorKind::Cancelled
            | ProviderErrorKind::Authentication
            | ProviderErrorKind::Protocol
            | ProviderErrorKind::Other => None,
        }
    }

    fn retry_delay(self, retry_after: Option<Duration>, retry_index: usize) -> Duration {
        if let Some(retry_after) = retry_after {
            return retry_after.min(self.max_delay);
        }

        let shift = retry_index.saturating_sub(1).min(31) as u32;
        let delay = self
            .initial_delay
            .saturating_mul(1_u32 << shift)
            .min(self.max_delay);
        self.apply_jitter(delay, 50)
    }

    fn quota_wait_delay(self, retry_after: Option<Duration>, wait_index: usize) -> Duration {
        let shift = wait_index.saturating_sub(1).min(31) as u32;
        let fallback_base = self
            .quota_wait
            .initial_delay
            .saturating_mul(1_u32 << shift)
            .min(self.quota_wait.max_delay);
        let fallback = self.apply_jitter(fallback_base, 80);

        match retry_after {
            Some(delay) if !delay.is_zero() => {
                if wait_index <= 1 {
                    let first_probe_floor =
                        self.quota_wait.initial_delay.min(Duration::from_secs(1));
                    delay.max(first_probe_floor)
                } else {
                    delay.max(fallback)
                }
            }
            _ => fallback,
        }
    }

    fn apply_jitter(self, delay: Duration, min_percent: u64) -> Duration {
        if !self.jitter {
            return delay;
        }
        let millis = duration_millis_u64(delay);
        if millis <= 1 {
            return delay;
        }

        let min = ((u128::from(millis) * u128::from(min_percent)) / 100)
            .max(1)
            .min(u128::from(millis)) as u64;
        let span = millis - min + 1;
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        Duration::from_millis(min + (seed % u128::from(span)) as u64)
    }
}

impl Default for ModelRetryPolicy {
    fn default() -> Self {
        Self::disabled()
    }
}

/// Retry policy validation errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ModelRetryPolicyError {
    /// Maximum attempts must be positive.
    #[error("model retry max_attempts must be greater than zero")]
    MaxAttemptsZero,
    /// Initial delay must be positive.
    #[error("model retry initial_delay must be greater than zero")]
    InitialDelayZero,
    /// Maximum delay must not be lower than initial delay.
    #[error("model retry max_delay must be greater than or equal to initial_delay")]
    MaxDelayBeforeInitial,
    /// Maximum elapsed budget must allow at least the first retry delay.
    #[error("model retry max_elapsed must be greater than or equal to initial_delay")]
    MaxElapsedBeforeInitial,
}

/// Provider-neutral retry event emitted while resolving one model turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRetryEvent {
    /// A model provider attempt started.
    AttemptStarted { attempt: usize, max_attempts: usize },
    /// A retryable provider error scheduled another attempt.
    RetryScheduled {
        attempt: usize,
        next_attempt: usize,
        max_attempts: usize,
        delay: Duration,
        error_kind: ProviderErrorKind,
    },
    /// A retryable provider error cannot be retried because policy budget ended.
    RetryExhausted {
        attempts_run: usize,
        max_attempts: usize,
        error_kind: ProviderErrorKind,
    },
}

/// Event stream returned by a retrying model provider.
pub type ModelRetryEventStream =
    Pin<Box<dyn futures_core::Stream<Item = ModelRetryEvent> + Send + 'static>>;

/// Context passed to retrying providers.
#[derive(Default)]
pub struct RetryModelStreamContext {
    stream_context: ModelStreamContext,
    retry_events: Option<tokio::sync::mpsc::Sender<ModelRetryEvent>>,
}

impl RetryModelStreamContext {
    /// Creates context from a normal model stream context.
    #[must_use]
    pub fn new(stream_context: ModelStreamContext) -> Self {
        Self {
            stream_context,
            retry_events: None,
        }
    }

    /// Adds a retry event sink.
    #[must_use]
    pub fn with_retry_events(
        mut self,
        retry_events: tokio::sync::mpsc::Sender<ModelRetryEvent>,
    ) -> Self {
        self.retry_events = Some(retry_events);
        self
    }

    fn stream_context(&self) -> ModelStreamContext {
        self.stream_context.clone()
    }

    async fn emit(
        &self,
        event: ModelRetryEvent,
        token: &tokio_util::sync::CancellationToken,
        stream_sender: &tokio::sync::mpsc::Sender<Result<ModelEvent, ModelError>>,
    ) -> bool {
        let Some(sender) = &self.retry_events else {
            return true;
        };
        tokio::select! {
            biased;
            () = token.cancelled() => false,
            () = stream_sender.closed() => false,
            _ = sender.send(event) => true,
        }
    }
}

/// Provider wrapper that retries a complete model turn.
#[derive(Clone)]
pub struct RetryingModelProvider {
    inner: Arc<dyn ModelProvider>,
    policy: ModelRetryPolicy,
}

impl RetryingModelProvider {
    /// Creates a retrying wrapper.
    #[must_use]
    pub fn new(inner: Arc<dyn ModelProvider>, policy: ModelRetryPolicy) -> Self {
        Self { inner, policy }
    }

    /// Returns the wrapped provider.
    #[must_use]
    pub fn inner(&self) -> Arc<dyn ModelProvider> {
        Arc::clone(&self.inner)
    }

    /// Returns the retry policy.
    #[must_use]
    pub const fn policy(&self) -> ModelRetryPolicy {
        self.policy
    }

    /// Starts a retrying model turn with retry event reporting.
    pub fn stream_model_with_retry_events<'a>(
        &'a self,
        request: ModelRequest,
        context: RetryModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            if context.stream_context.cancellation_token().is_cancelled() {
                return Err(ModelError::Cancelled);
            }

            let (sender, receiver) = tokio::sync::mpsc::channel(RETRY_STREAM_BUFFER);
            let inner = Arc::clone(&self.inner);
            let policy = self.policy;
            tokio::spawn(async move {
                run_retry_stream(inner, policy, request, context, sender).await;
            });
            let stream = stream::unfold(receiver, |mut receiver| async move {
                receiver.recv().await.map(|item| (item, receiver))
            });
            let stream: ModelEventStream = Box::pin(stream);
            Ok(stream)
        })
    }
}

async fn run_retry_stream(
    inner: Arc<dyn ModelProvider>,
    policy: ModelRetryPolicy,
    request: ModelRequest,
    context: RetryModelStreamContext,
    sender: tokio::sync::mpsc::Sender<Result<ModelEvent, ModelError>>,
) {
    let token = context.stream_context.cancellation_token().clone();
    if !send_stream_item(&sender, &token, Ok(ModelEvent::Started)).await {
        send_cancelled_if_open(&sender);
        return;
    }

    let mut transient_started = Instant::now();
    let mut transient_attempt = 1usize;
    let mut quota_wait_started: Option<Instant> = None;
    let mut quota_wait_attempt = 0usize;
    let mut in_quota_wait_resume = false;

    loop {
        if token.is_cancelled() {
            send_cancelled_if_open(&sender);
            return;
        }

        if in_quota_wait_resume {
            if !context
                .emit(
                    ModelRetryEvent::AttemptStarted {
                        attempt: quota_wait_attempt + 1,
                        max_attempts: 0,
                    },
                    &token,
                    &sender,
                )
                .await
            {
                if token.is_cancelled() {
                    send_cancelled_if_open(&sender);
                }
                return;
            }
            in_quota_wait_resume = false;
        } else if policy.can_retry()
            && !context
                .emit(
                    ModelRetryEvent::AttemptStarted {
                        attempt: transient_attempt,
                        max_attempts: policy.max_attempts,
                    },
                    &token,
                    &sender,
                )
                .await
        {
            if token.is_cancelled() {
                send_cancelled_if_open(&sender);
            }
            return;
        }

        let setup = tokio::select! {
            biased;
            () = token.cancelled() => {
                send_cancelled_if_open(&sender);
                return;
            }
            () = sender.closed() => return,
            result = inner.stream_model(request.clone(), context.stream_context()) => result,
        };

        let mut observed_progress = false;
        let mut sent_attempt_events = false;
        let mut saw_tool_call = false;
        let mut saw_non_blank_text = false;
        let retry_outcome = match setup {
            Ok(mut stream) => loop {
                let item = tokio::select! {
                    biased;
                    () = token.cancelled() => {
                        send_cancelled_if_open(&sender);
                        return;
                    }
                    () = sender.closed() => return,
                    item = stream.next() => item,
                };

                match item {
                    Some(Ok(ModelEvent::Started)) => {}
                    Some(Ok(ModelEvent::Completed { response }))
                        if !saw_tool_call
                            && !saw_non_blank_text
                            && policy.can_retry()
                            && is_empty_stop_response(&response) =>
                    {
                        break RetryAttemptFailure::EmptyStop { response };
                    }
                    Some(Ok(event)) => {
                        observed_progress |= matches!(event, ModelEvent::OutputProgress { .. });
                        saw_tool_call |= matches!(event, ModelEvent::ToolCallRequested { .. });
                        if let ModelEvent::OutputTextDelta { delta } = &event
                            && !delta.trim().is_empty()
                        {
                            saw_non_blank_text = true;
                        }
                        sent_attempt_events = true;
                        let completed = matches!(event, ModelEvent::Completed { .. });
                        if !send_stream_item(&sender, &token, Ok(event)).await {
                            send_cancelled_if_open(&sender);
                            return;
                        }
                        if completed {
                            return;
                        }
                    }
                    Some(Err(error)) => break RetryAttemptFailure::Error(error),
                    None => {
                        break RetryAttemptFailure::Error(model_stream_ended_before_completion());
                    }
                }
            },
            Err(error) => RetryAttemptFailure::Error(error),
        };

        // When the failed attempt already streamed items onto `sender`, wait for
        // the consumer to drain them before emitting `RetryScheduled` or
        // `RetryExhausted` on the side-band retry channel. That keeps partial
        // reasoning/text/tool events from the failed attempt strictly ordered
        // before the reset.
        let retry_mode = retry_outcome.retry_mode(policy);
        if sent_attempt_events && retry_mode.is_some() {
            tokio::select! {
                biased;
                () = token.cancelled() => {
                    send_cancelled_if_open(&sender);
                    return;
                }
                () = sender.closed() => return,
                reserved = sender.reserve_many(RETRY_STREAM_BUFFER) => {
                    if reserved.is_err() {
                        return;
                    }
                }
            }
        }

        let scheduled = match retry_mode {
            Some(RetryMode::Transient) => retry_transient_delay(
                policy,
                &context,
                &token,
                &sender,
                transient_started,
                transient_attempt,
                &retry_outcome,
            )
            .await
            .map(|outcome| outcome.map(|delay| (RetryMode::Transient, delay))),
            Some(RetryMode::QuotaWait) => {
                quota_wait_attempt += 1;
                let qw_started = *quota_wait_started.get_or_insert_with(Instant::now);
                retry_quota_wait_delay(
                    policy,
                    &context,
                    &token,
                    &sender,
                    qw_started,
                    quota_wait_attempt,
                    &retry_outcome,
                )
                .await
                .map(|outcome| outcome.map(|delay| (RetryMode::QuotaWait, delay)))
            }
            None => Some(None),
        };

        let Some(scheduled) = scheduled else {
            if token.is_cancelled() {
                send_cancelled_if_open(&sender);
            }
            return;
        };

        let Some((mode, delay)) = scheduled else {
            let _ = send_stream_item(&sender, &token, retry_outcome.into_stream_item()).await;
            return;
        };

        if observed_progress
            && !send_stream_item(
                &sender,
                &token,
                Ok(ModelEvent::OutputProgress { progress: None }),
            )
            .await
        {
            send_cancelled_if_open(&sender);
            return;
        }

        tokio::select! {
            biased;
            () = token.cancelled() => {
                send_cancelled_if_open(&sender);
                return;
            }
            () = sender.closed() => return,
            () = tokio::time::sleep(delay) => {}
        }

        match mode {
            RetryMode::Transient => {
                transient_attempt += 1;
            }
            RetryMode::QuotaWait => {
                // Waiting for quota recovery does not consume the short
                // transient-retry budget for the resumed attempt.
                transient_attempt = 1;
                transient_started = Instant::now();
                in_quota_wait_resume = true;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryMode {
    Transient,
    QuotaWait,
}

enum RetryAttemptFailure {
    Error(ModelError),
    EmptyStop { response: ModelResponse },
}

impl RetryAttemptFailure {
    fn error_kind(&self) -> ProviderErrorKind {
        match self {
            Self::Error(error) => error.kind(),
            Self::EmptyStop { .. } => ProviderErrorKind::Unavailable,
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Error(error) => error.retry_after(),
            Self::EmptyStop { .. } => None,
        }
    }

    fn retry_mode(&self, policy: ModelRetryPolicy) -> Option<RetryMode> {
        match self {
            Self::Error(error) => policy.classify_retry_mode(error),
            Self::EmptyStop { .. } => policy.can_retry().then_some(RetryMode::Transient),
        }
    }

    fn into_stream_item(self) -> Result<ModelEvent, ModelError> {
        match self {
            Self::Error(error) => Err(error),
            Self::EmptyStop { response } => Ok(ModelEvent::Completed { response }),
        }
    }
}

/// Returns `None` if cancelled or stream closed while emitting, `Some(None)` if
/// retry budget is exhausted, or `Some(Some(delay))` when scheduled.
async fn retry_transient_delay(
    policy: ModelRetryPolicy,
    context: &RetryModelStreamContext,
    token: &tokio_util::sync::CancellationToken,
    stream_sender: &tokio::sync::mpsc::Sender<Result<ModelEvent, ModelError>>,
    started: Instant,
    attempt: usize,
    failure: &RetryAttemptFailure,
) -> Option<Option<Duration>> {
    let error_kind = failure.error_kind();
    if attempt >= policy.max_attempts {
        if !context
            .emit(
                ModelRetryEvent::RetryExhausted {
                    attempts_run: attempt,
                    max_attempts: policy.max_attempts,
                    error_kind,
                },
                token,
                stream_sender,
            )
            .await
        {
            return None;
        }
        return Some(None);
    }

    let delay = policy.retry_delay(failure.retry_after(), attempt);
    if started.elapsed().saturating_add(delay) > policy.max_elapsed {
        if !context
            .emit(
                ModelRetryEvent::RetryExhausted {
                    attempts_run: attempt,
                    max_attempts: policy.max_attempts,
                    error_kind,
                },
                token,
                stream_sender,
            )
            .await
        {
            return None;
        }
        return Some(None);
    }

    if !context
        .emit(
            ModelRetryEvent::RetryScheduled {
                attempt,
                next_attempt: attempt + 1,
                max_attempts: policy.max_attempts,
                delay,
                error_kind,
            },
            token,
            stream_sender,
        )
        .await
    {
        return None;
    }
    Some(Some(delay))
}

async fn retry_quota_wait_delay(
    policy: ModelRetryPolicy,
    context: &RetryModelStreamContext,
    token: &tokio_util::sync::CancellationToken,
    stream_sender: &tokio::sync::mpsc::Sender<Result<ModelEvent, ModelError>>,
    started: Instant,
    attempt: usize,
    failure: &RetryAttemptFailure,
) -> Option<Option<Duration>> {
    let error_kind = failure.error_kind();
    let delay = policy.quota_wait_delay(failure.retry_after(), attempt);
    if started.elapsed().saturating_add(delay) > policy.quota_wait.max_elapsed {
        if !context
            .emit(
                ModelRetryEvent::RetryExhausted {
                    attempts_run: attempt,
                    max_attempts: 0,
                    error_kind,
                },
                token,
                stream_sender,
            )
            .await
        {
            return None;
        }
        return Some(None);
    }

    if !context
        .emit(
            ModelRetryEvent::RetryScheduled {
                attempt,
                next_attempt: attempt + 1,
                max_attempts: 0,
                delay,
                error_kind,
            },
            token,
            stream_sender,
        )
        .await
    {
        return None;
    }
    Some(Some(delay))
}

/// Reasoning-capable models (especially on OpenAI-compatible servers such as
/// vLLM) occasionally finish with `FinishReason::Stop` after emitting only
/// reasoning or whitespace. Nothing has been committed or executed yet, so
/// these empty stop responses are safe to retry under the turn's retry policy.
fn is_empty_stop_response(response: &ModelResponse) -> bool {
    if response.finish_reason() != FinishReason::Stop {
        return false;
    }
    match response.outputs() {
        [] => true,
        [ModelOutput::Text { text }] => text.trim().is_empty(),
        _ => false,
    }
}

fn model_stream_ended_before_completion() -> ModelError {
    ModelError::provider(
        ProviderErrorKind::Unavailable,
        "model stream ended before completion",
    )
}

fn send_cancelled_if_open(sender: &tokio::sync::mpsc::Sender<Result<ModelEvent, ModelError>>) {
    let _ = sender.try_send(Err(ModelError::Cancelled));
}

async fn send_stream_item(
    sender: &tokio::sync::mpsc::Sender<Result<ModelEvent, ModelError>>,
    token: &tokio_util::sync::CancellationToken,
    item: Result<ModelEvent, ModelError>,
) -> bool {
    tokio::select! {
        biased;
        () = token.cancelled() => false,
        result = sender.send(item) => result.is_ok(),
    }
}

impl ModelProvider for RetryingModelProvider {
    fn name(&self) -> &ProviderName {
        self.inner.name()
    }

    fn capabilities(&self) -> &ModelCapabilities {
        self.inner.capabilities()
    }

    fn tier_spec(&self) -> Option<ProviderTierSpec> {
        self.inner.tier_spec()
    }

    fn active_tier(&self) -> Option<&'static str> {
        self.inner.active_tier()
    }

    fn with_tier(&self, tier: Option<&str>) -> Result<Arc<dyn ModelProvider>, ModelError> {
        let updated = self.inner.with_tier(tier)?;
        Ok(Arc::new(Self::new(updated, self.policy)))
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        self.stream_model_with_retry_events(request, RetryModelStreamContext::new(context))
    }
}

fn duration_millis_u64(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod quota_wait_tests;
#[cfg(test)]
mod tests;
