use crate::assert_json_round_trip;
use merry_core::{
    CompactionUsageWindow, ContextWindowSource, ModelUsage, RuntimeEvent, RuntimeEventSource,
    RuntimeJournalPayload, SessionId, SessionUsage, UsageContextWindow,
};
use serde_json::json;

#[test]
fn usage_protocol_round_trips_and_preserves_unknown_subcounts() {
    let last = ModelUsage::with_details(2400, Some(2200), 260, None, 2660);
    let total = ModelUsage::with_details(12000, Some(8000), 1400, None, 13400);
    let usage = SessionUsage {
        total,
        last,
        context: Some(UsageContextWindow {
            resolved_model_window_tokens: 128000,
            effective_window_tokens: 121600,
            source: ContextWindowSource::ProviderCapabilities,
        }),
        compaction: Some(CompactionUsageWindow {
            auto_compaction_enabled: true,
            dynamic_body_estimated_tokens: 64000,
            body_budget_tokens: 90000,
            compact_at_tokens: 76500,
        }),
        subagent_total: None,
    };

    assert_json_round_trip(&last);
    assert_json_round_trip(&usage);
    assert_eq!(last.cached_input_tokens, Some(2200));
    assert_eq!(last.reasoning_output_tokens, None);

    assert_eq!(
        serde_json::to_value(&usage).expect("usage serializes"),
        json!({
            "total": {
                "input_tokens": 12000,
                "cached_input_tokens": 8000,
                "output_tokens": 1400,
                "reasoning_output_tokens": null,
                "total_tokens": 13400
            },
            "last": {
                "input_tokens": 2400,
                "cached_input_tokens": 2200,
                "output_tokens": 260,
                "reasoning_output_tokens": null,
                "total_tokens": 2660
            },
            "context": {
                "resolved_model_window_tokens": 128000,
                "effective_window_tokens": 121600,
                "source": "provider_capabilities"
            },
            "compaction": {
                "auto_compaction_enabled": true,
                "dynamic_body_estimated_tokens": 64000,
                "body_budget_tokens": 90000,
                "compact_at_tokens": 76500
            }
        })
    );
}

#[test]
fn compaction_usage_rejects_incomplete_and_unknown_fields() {
    assert!(
        serde_json::from_value::<CompactionUsageWindow>(json!({
            "auto_compaction_enabled": true,
            "body_budget_tokens": 90000,
            "compact_at_tokens": 76500
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<CompactionUsageWindow>(json!({
            "auto_compaction_enabled": true,
            "dynamic_body_estimated_tokens": 64000,
            "body_budget_tokens": 90000,
            "compact_at_tokens": 76500,
            "extra_tokens": 82000
        }))
        .is_err()
    );
}

#[test]
fn usage_updated_events_round_trip_as_full_snapshots() {
    let usage = SessionUsage {
        total: ModelUsage::new(10, 4),
        last: ModelUsage::new(10, 4),
        context: None,
        compaction: None,
        subagent_total: Some(ModelUsage::new(4, 2)),
    };
    let source = RuntimeEventSource::new(
        SessionId::new("usage-event-session").expect("valid session id"),
        7,
    );

    assert_json_round_trip(&RuntimeJournalPayload::SessionUsageUpdated {
        usage: usage.clone(),
    });
    assert_json_round_trip(&RuntimeEvent::UsageUpdated {
        usage: usage.clone(),
        source,
    });
}

#[test]
fn compaction_lifecycle_events_round_trip_as_low_noise_public_events() {
    let source = RuntimeEventSource::new(
        SessionId::new("compaction-event-session").expect("valid session id"),
        8,
    );

    assert_json_round_trip(&RuntimeJournalPayload::CompactionStarted);
    assert_json_round_trip(&RuntimeJournalPayload::CompactionCompleted {
        checkpoint_id: "checkpoint-session-8".to_owned(),
        covered_history_item_count: 6,
    });

    assert_eq!(
        serde_json::to_value(&RuntimeEvent::CompactionStarted {
            source: source.clone(),
        })
        .expect("event serializes"),
        json!({
            "type": "compaction_started",
            "source": {
                "session_id": "compaction-event-session",
                "sequence": 8
            }
        })
    );
    assert_eq!(
        serde_json::to_value(&RuntimeEvent::CompactionCompleted {
            checkpoint_id: "checkpoint-session-8".to_owned(),
            covered_history_item_count: 6,
            source,
        })
        .expect("event serializes"),
        json!({
            "type": "compaction_completed",
            "checkpoint_id": "checkpoint-session-8",
            "covered_history_item_count": 6,
            "source": {
                "session_id": "compaction-event-session",
                "sequence": 8
            }
        })
    );
}

#[test]
fn checked_add_accumulates_mixed_optional_and_cache_creation() {
    let cold_turn = ModelUsage::with_details(1_500, None, 200, None, 1_700)
        .with_cache_creation_input_tokens(Some(1_200));
    let warm_turn = ModelUsage::with_details(1_500, Some(1_200), 300, Some(100), 1_800);
    let mixed_turn = ModelUsage::with_details(1_600, Some(1_200), 250, Some(50), 1_850)
        .with_cache_creation_input_tokens(Some(300));

    let after_two = cold_turn
        .checked_add(warm_turn)
        .expect("mixed optional usage should accumulate");
    assert_eq!(after_two.input_tokens(), 3_000);
    assert_eq!(after_two.cached_input_tokens(), Some(1_200));
    assert_eq!(after_two.cache_creation_input_tokens(), Some(1_200));
    assert_eq!(after_two.reasoning_output_tokens(), Some(100));
    assert_eq!(after_two.total_tokens(), 3_500);

    let after_three = after_two
        .checked_add(mixed_turn)
        .expect("third turn should accumulate");
    assert_eq!(after_three.cached_input_tokens(), Some(2_400));
    assert_eq!(after_three.cache_creation_input_tokens(), Some(1_500));
    assert_eq!(after_three.reasoning_output_tokens(), Some(150));

    let zero_plus_cold = ModelUsage::new(0, 0)
        .checked_add(cold_turn)
        .expect("zero base preserves optional counts");
    assert_eq!(zero_plus_cold, cold_turn);

    let none_plus_none = ModelUsage::new(10, 5)
        .checked_add(ModelUsage::new(20, 10))
        .expect("none plus none stays none");
    assert_eq!(none_plus_none.cached_input_tokens(), None);
    assert_eq!(none_plus_none.cache_creation_input_tokens(), None);
    assert_eq!(none_plus_none.reasoning_output_tokens(), None);

    assert_json_round_trip(&cold_turn);
    assert_eq!(
        serde_json::to_value(cold_turn).expect("usage serializes")["cache_creation_input_tokens"],
        json!(1_200)
    );
    let legacy: ModelUsage = serde_json::from_value(json!({
        "input_tokens": 100,
        "cached_input_tokens": null,
        "output_tokens": 20,
        "reasoning_output_tokens": null,
        "total_tokens": 120
    }))
    .expect("legacy usage without cache_creation_input_tokens deserializes");
    assert_eq!(legacy.cache_creation_input_tokens(), None);
}

#[test]
fn checked_add_overflow_returns_none() {
    let cached_max = ModelUsage::with_details(1, Some(u64::MAX), 1, None, 2);
    let cached_one = ModelUsage::with_details(1, Some(1), 1, None, 2);
    assert_eq!(cached_max.checked_add(cached_one), None);

    let creation_max = ModelUsage::new(1, 1).with_cache_creation_input_tokens(Some(u64::MAX));
    let creation_one = ModelUsage::new(1, 1).with_cache_creation_input_tokens(Some(1));
    assert_eq!(creation_max.checked_add(creation_one), None);

    let reasoning_max = ModelUsage::with_details(1, None, 1, Some(u64::MAX), 2);
    let reasoning_one = ModelUsage::with_details(1, None, 1, Some(1), 2);
    assert_eq!(reasoning_max.checked_add(reasoning_one), None);
}
