use crate::session::SessionState;
use merry_core::{
    CompactionUsageWindow, ContextWindowSource, ModelUsage, RuntimeJournalPayload, SessionId,
    UsageContextWindow,
};

fn session_id() -> SessionId {
    SessionId::new("usage-session").expect("valid session id")
}

#[test]
fn record_model_usage_accumulates_total_and_replaces_last() {
    let mut session = SessionState::new(session_id());
    let context = Some(UsageContextWindow {
        resolved_model_window_tokens: 128000,
        effective_window_tokens: 121600,
        source: ContextWindowSource::ProviderCapabilities,
    });
    let compaction = Some(CompactionUsageWindow {
        auto_compaction_enabled: true,
        dynamic_body_estimated_tokens: 64000,
        body_budget_tokens: 90000,
        compact_at_tokens: 76500,
    });

    let first = session
        .record_model_usage(
            ModelUsage::with_details(10, Some(6), 4, None, 14)
                .with_cache_creation_input_tokens(Some(3)),
            context,
            compaction,
        )
        .expect("usage should record");
    let second = session
        .record_model_usage(ModelUsage::with_details(3, None, 2, Some(1), 5), None, None)
        .expect("usage should record");

    let RuntimeJournalPayload::SessionUsageUpdated { usage } = second.payload else {
        panic!("expected usage update");
    };
    assert_eq!(first.sequence, 0);
    assert_eq!(second.sequence, 1);
    assert_eq!(usage.total.input_tokens, 13);
    assert_eq!(usage.total.cached_input_tokens, Some(6));
    assert_eq!(usage.total.cache_creation_input_tokens, Some(3));
    assert_eq!(usage.total.output_tokens, 6);
    assert_eq!(usage.total.reasoning_output_tokens, Some(1));
    assert_eq!(usage.total.total_tokens, 19);
    assert_eq!(usage.last, ModelUsage::with_details(3, None, 2, Some(1), 5));
    assert_eq!(usage.context, None);
    assert_eq!(usage.compaction, None);
    assert_eq!(session.usage(), Some(usage));
}

#[test]
fn record_subagent_usage_preserves_optional_counts_when_parent_has_none() {
    let mut session = SessionState::new(session_id());
    session
        .record_model_usage(ModelUsage::new(100, 20), None, None)
        .expect("parent turn records");
    let child_delta = ModelUsage::with_details(50, Some(30), 10, Some(4), 60)
        .with_cache_creation_input_tokens(Some(15));
    let event = session
        .record_subagent_usage(child_delta)
        .expect("subagent rollup records");

    let RuntimeJournalPayload::SessionUsageUpdated { usage } = event.payload else {
        panic!("expected usage update");
    };
    assert_eq!(usage.total.cached_input_tokens, Some(30));
    assert_eq!(usage.total.cache_creation_input_tokens, Some(15));
    assert_eq!(usage.total.reasoning_output_tokens, Some(4));
    assert_eq!(usage.subagent_total, Some(child_delta));
}
