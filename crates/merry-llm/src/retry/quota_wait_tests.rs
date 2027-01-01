use super::{
    ModelRetryEvent, ModelRetryPolicy, RetryModelStreamContext, RetryingModelProvider,
    tests::{AttemptScriptProvider, completed, request},
};
use crate::{
    ModelError, ModelEvent, ModelStreamContext, ModelToolCall, ModelToolCallId, ProviderErrorKind,
    ToolArguments,
};
use futures_util::StreamExt;
use merry_core::ToolName;
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn test_policy(
    max_attempts: usize,
    max_delay_secs: u64,
    max_elapsed_secs: u64,
) -> ModelRetryPolicy {
    ModelRetryPolicy::new(
        true,
        max_attempts,
        Duration::from_secs(1),
        Duration::from_secs(max_delay_secs),
        Duration::from_secs(max_elapsed_secs),
        false,
    )
    .expect("valid policy")
}

async fn run_retrying(
    inner: AttemptScriptProvider,
    policy: ModelRetryPolicy,
    token: CancellationToken,
) -> (Vec<Result<ModelEvent, ModelError>>, Vec<ModelRetryEvent>) {
    let retrying = RetryingModelProvider::new(Arc::new(inner), policy);
    let (tx, mut rx) = mpsc::channel(32);
    let mut stream = retrying
        .stream_model_with_retry_events(
            request(),
            RetryModelStreamContext::new(ModelStreamContext::new(token)).with_retry_events(tx),
        )
        .await
        .expect("stream setup");
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        events.push(item);
    }
    let mut retry_events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        retry_events.push(event);
    }
    (events, retry_events)
}

#[tokio::test(start_paused = true)]
async fn premature_eof_after_streamed_tool_call_retries_and_recovers() {
    let stale_call = ModelToolCall::new(
        ModelToolCallId::new("call_1").expect("valid id"),
        ToolName::new("read_file").expect("valid tool"),
        ToolArguments::try_from(serde_json::json!({ "path": "a.rs" })).expect("valid args"),
    );
    let inner = AttemptScriptProvider::new(vec![
        vec![
            Ok(ModelEvent::Started),
            Ok(ModelEvent::OutputTextDelta {
                delta: "checking...".to_owned(),
            }),
            Ok(ModelEvent::ToolCallRequested { call: stale_call }),
        ],
        vec![Ok(ModelEvent::Started), Ok(completed("recovered"))],
    ]);
    let policy = test_policy(3, 10, 60);

    let (events, retry_events) =
        run_retrying(inner.clone(), policy, CancellationToken::new()).await;
    assert_eq!(inner.attempts_remaining(), 0);
    assert!(matches!(
        events.last(),
        Some(Ok(ModelEvent::Completed { .. }))
    ));
    assert!(retry_events.iter().any(|event| matches!(
        event,
        ModelRetryEvent::RetryScheduled {
            attempt: 1,
            next_attempt: 2,
            max_attempts: 3,
            error_kind: ProviderErrorKind::Unavailable,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn quota_wait_enabled_honors_long_server_retry_after_and_resumes() {
    let inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "plan quota exhausted",
            Some(Duration::from_secs(900)),
        ))],
        vec![Ok(completed("resumed after 15m wait"))],
    ]);
    let policy = test_policy(3, 120, 300).with_quota_wait_enabled(true);

    let (events, retry_events) =
        run_retrying(inner.clone(), policy, CancellationToken::new()).await;
    assert_eq!(inner.attempts_remaining(), 0);
    assert!(
        matches!(events.last(), Some(Ok(event)) if *event == completed("resumed after 15m wait"))
    );
    assert!(retry_events.iter().any(|event| matches!(
        event,
        ModelRetryEvent::RetryScheduled {
            attempt: 1,
            next_attempt: 2,
            max_attempts: 0,
            delay,
            error_kind: ProviderErrorKind::QuotaExceeded,
        } if *delay == Duration::from_secs(900)
    )));
    assert!(retry_events.iter().any(|event| matches!(
        event,
        ModelRetryEvent::AttemptStarted {
            attempt: 2,
            max_attempts: 0,
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn quota_wait_without_server_hint_uses_slow_backoff_and_resets_transient_budget() {
    let inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider(
            ProviderErrorKind::QuotaExceeded,
            "quota 1",
        ))],
        vec![Err(ModelError::provider(
            ProviderErrorKind::QuotaExceeded,
            "quota 2",
        ))],
        vec![Err(ModelError::provider(
            ProviderErrorKind::Unavailable,
            "transient after quota wait",
        ))],
        vec![Ok(completed("recovered"))],
    ]);
    let policy = test_policy(2, 10, 30).with_quota_wait_enabled(true);

    let (events, retry_events) =
        run_retrying(inner.clone(), policy, CancellationToken::new()).await;
    assert_eq!(inner.attempts_remaining(), 0);
    assert!(matches!(events.last(), Some(Ok(event)) if *event == completed("recovered")));

    let scheduled_delays: Vec<(usize, ProviderErrorKind, Duration)> = retry_events
        .iter()
        .filter_map(|event| match event {
            ModelRetryEvent::RetryScheduled {
                max_attempts,
                error_kind,
                delay,
                ..
            } => Some((*max_attempts, *error_kind, *delay)),
            _ => None,
        })
        .collect();
    assert_eq!(
        scheduled_delays,
        vec![
            (0, ProviderErrorKind::QuotaExceeded, Duration::from_secs(60)),
            (
                0,
                ProviderErrorKind::QuotaExceeded,
                Duration::from_secs(120)
            ),
            (2, ProviderErrorKind::Unavailable, Duration::from_secs(1)),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn quota_wait_guards_against_zero_and_repeated_tiny_retry_after_spin() {
    // 1. Retry-After: 0 must NOT hot-spin at 0ms; it falls back to 60s -> 120s.
    let zero_inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "quota zero 1",
            Some(Duration::ZERO),
        ))],
        vec![Err(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "quota zero 2",
            Some(Duration::ZERO),
        ))],
        vec![Ok(completed("recovered from zero"))],
    ]);
    let policy = test_policy(2, 10, 30).with_quota_wait_enabled(true);

    let (_, zero_events) = run_retrying(zero_inner, policy, CancellationToken::new()).await;
    let zero_delays: Vec<Duration> = zero_events
        .iter()
        .filter_map(|event| match event {
            ModelRetryEvent::RetryScheduled { delay, .. } => Some(*delay),
            _ => None,
        })
        .collect();
    assert_eq!(
        zero_delays,
        vec![Duration::from_secs(60), Duration::from_secs(120)]
    );

    // 2. Repeated tiny `Retry-After: 1s` honors 1s on probe #1, then enforces
    // exponential backoff floor (120s, 240s) on consecutive probes.
    let tiny_inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "quota tiny 1",
            Some(Duration::from_secs(1)),
        ))],
        vec![Err(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "quota tiny 2",
            Some(Duration::from_secs(1)),
        ))],
        vec![Err(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "quota tiny 3",
            Some(Duration::from_secs(1)),
        ))],
        vec![Ok(completed("recovered from tiny"))],
    ]);
    let (_, tiny_events) = run_retrying(tiny_inner, policy, CancellationToken::new()).await;
    let tiny_delays: Vec<Duration> = tiny_events
        .iter()
        .filter_map(|event| match event {
            ModelRetryEvent::RetryScheduled { delay, .. } => Some(*delay),
            _ => None,
        })
        .collect();
    assert_eq!(
        tiny_delays,
        vec![
            Duration::from_secs(1),
            Duration::from_secs(120),
            Duration::from_secs(240),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn quota_wait_works_when_regular_retries_disabled_and_exhausts_at_max_elapsed() {
    let inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "quota 1",
            Some(Duration::from_secs(14_400)),
        ))],
        vec![Err(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "quota 2",
            Some(Duration::from_secs(14_400)),
        ))],
    ]);
    let policy = ModelRetryPolicy::disabled().with_quota_wait_enabled(true);
    assert!(policy.needs_retry_wrapper());
    assert!(!policy.can_retry());

    let (events, retry_events) =
        run_retrying(inner.clone(), policy, CancellationToken::new()).await;
    assert_eq!(inner.attempts_remaining(), 0);
    assert!(matches!(
        events.last(),
        Some(Err(error)) if error.kind() == ProviderErrorKind::QuotaExceeded
    ));
    assert!(retry_events.iter().any(|event| matches!(
        event,
        ModelRetryEvent::RetryExhausted {
            attempts_run: 2,
            max_attempts: 0,
            error_kind: ProviderErrorKind::QuotaExceeded,
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn quota_wait_cancels_immediately_during_sleep() {
    let inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider_with_retry_after(
            ProviderErrorKind::QuotaExceeded,
            "quota exhausted",
            Some(Duration::from_secs(3600)),
        ))],
        vec![Ok(completed("must not run after cancel"))],
    ]);
    let policy = ModelRetryPolicy::coding_agent_default().with_quota_wait_enabled(true);
    let token = CancellationToken::new();
    let retrying = RetryingModelProvider::new(Arc::new(inner.clone()), policy);
    let (tx, mut rx) = mpsc::channel(8);
    let mut stream = retrying
        .stream_model_with_retry_events(
            request(),
            RetryModelStreamContext::new(ModelStreamContext::new(token.clone()))
                .with_retry_events(tx),
        )
        .await
        .expect("stream setup");

    assert!(matches!(stream.next().await, Some(Ok(ModelEvent::Started))));
    loop {
        match rx.recv().await.expect("retry event") {
            ModelRetryEvent::RetryScheduled {
                max_attempts: 0,
                error_kind: ProviderErrorKind::QuotaExceeded,
                ..
            } => break,
            ModelRetryEvent::AttemptStarted { .. } => {}
            other => panic!("unexpected retry event: {other:?}"),
        }
    }

    token.cancel();
    assert!(matches!(
        stream.next().await,
        Some(Err(ModelError::Cancelled))
    ));
    assert_eq!(inner.attempts_remaining(), 1);
}

#[tokio::test(start_paused = true)]
async fn full_retry_event_channel_unblocks_immediately_on_cancel_or_stream_drop() {
    let setup = || {
        let inner = AttemptScriptProvider::new(vec![
            vec![Err(ModelError::provider(
                ProviderErrorKind::Unavailable,
                "transient 1",
            ))],
            vec![Ok(completed("unreachable"))],
        ]);
        let policy = test_policy(3, 10, 60);
        let token = CancellationToken::new();
        let retrying = RetryingModelProvider::new(Arc::new(inner), policy);
        // Capacity 1 fills immediately on AttemptStarted, blocking RetryScheduled send.
        let (tx, rx) = mpsc::channel(1);
        (retrying, token, tx, rx)
    };

    // Case 1: cancellation unblocks the full retry-event send immediately.
    let (retrying, token, tx, _rx_kept_alive_unread) = setup();
    let mut stream = retrying
        .stream_model_with_retry_events(
            request(),
            RetryModelStreamContext::new(ModelStreamContext::new(token.clone()))
                .with_retry_events(tx),
        )
        .await
        .expect("stream setup");
    assert!(matches!(stream.next().await, Some(Ok(ModelEvent::Started))));
    tokio::task::yield_now().await;
    token.cancel();
    let next = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("cancellation must unblock full retry event emit");
    assert!(matches!(next, Some(Err(ModelError::Cancelled))));

    // Case 2: dropping the stream receiver unblocks the full retry-event send and exits the task.
    let (retrying, token, tx, mut rx) = setup();
    let mut stream = retrying
        .stream_model_with_retry_events(
            request(),
            RetryModelStreamContext::new(ModelStreamContext::new(token)).with_retry_events(tx),
        )
        .await
        .expect("stream setup");
    assert!(matches!(stream.next().await, Some(Ok(ModelEvent::Started))));
    tokio::task::yield_now().await;
    drop(stream);
    // Drain the buffered AttemptStarted event; channel closes once background task exits.
    assert!(matches!(
        rx.recv().await,
        Some(ModelRetryEvent::AttemptStarted { .. })
    ));
    let trailing = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("stream drop must unblock full retry event emit and exit producer");
    assert!(trailing.is_none());
}

#[tokio::test(start_paused = true)]
async fn long_rate_limit_enters_quota_wait_only_when_enabled() {
    let make_inner = || {
        AttemptScriptProvider::new(vec![
            vec![Err(ModelError::provider_with_retry_after(
                ProviderErrorKind::RateLimited,
                "5h window exceeded",
                Some(Duration::from_secs(600)),
            ))],
            vec![Ok(completed("recovered"))],
        ])
    };
    let base = test_policy(2, 120, 300);

    let (_, events_on) = run_retrying(
        make_inner(),
        base.with_quota_wait_enabled(true),
        CancellationToken::new(),
    )
    .await;
    assert!(events_on.iter().any(|event| matches!(
        event,
        ModelRetryEvent::RetryScheduled {
            max_attempts: 0,
            delay,
            error_kind: ProviderErrorKind::RateLimited,
            ..
        } if *delay == Duration::from_secs(600)
    )));

    let (_, events_off) = run_retrying(make_inner(), base, CancellationToken::new()).await;
    assert!(events_off.iter().any(|event| matches!(
        event,
        ModelRetryEvent::RetryScheduled {
            max_attempts: 2,
            delay,
            error_kind: ProviderErrorKind::RateLimited,
            ..
        } if *delay == Duration::from_secs(120)
    )));
}

#[tokio::test(start_paused = true)]
async fn retry_policy_does_not_transport_retry_context_length_exceeded() {
    let inner = AttemptScriptProvider::new(vec![
        vec![Err(ModelError::provider(
            ProviderErrorKind::ContextLengthExceeded,
            "prompt is too long",
        ))],
        vec![Ok(completed("should never retry"))],
    ]);
    let policy = ModelRetryPolicy::coding_agent_default().with_quota_wait_enabled(true);
    let (items, retry_events) = run_retrying(inner.clone(), policy, CancellationToken::new()).await;

    assert_eq!(
        inner.attempts_remaining(),
        1,
        "must not transport-retry ContextLengthExceeded"
    );
    assert!(
        !retry_events
            .iter()
            .any(|e| matches!(e, ModelRetryEvent::RetryScheduled { .. })),
        "must not schedule retries for ContextLengthExceeded: {retry_events:?}"
    );
    assert_eq!(items.len(), 2);
    assert!(matches!(items[0], Ok(ModelEvent::Started)));
    assert_eq!(
        items[1].as_ref().expect_err("must surface overflow").kind(),
        ProviderErrorKind::ContextLengthExceeded
    );
}
