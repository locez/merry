use crate::{
    SessionId, TrajectoryLane, TrajectoryRecord, TrajectoryRecordId, TrajectoryRecordKind,
    TrajectoryRecordStatus, TrajectorySnapshot, TrajectoryTurnId,
};

#[test]
fn trajectory_record_serialization_keeps_unknown_timing_explicit() {
    let id = TrajectoryRecordId::new("record-1").expect("valid record id");
    let record = TrajectoryRecord::new(
        id,
        TrajectoryLane::Model,
        TrajectoryRecordKind::AssistantMessage,
        "assistant".to_owned(),
        TrajectoryRecordStatus::Running,
        4,
    );
    let json = serde_json::to_value(record).expect("record serializes");
    assert_eq!(json["start_sequence"], "4");
    assert_eq!(json["started_at_ms"], serde_json::Value::Null);
    assert_eq!(json["finished_at_ms"], serde_json::Value::Null);
    assert_eq!(json["sequence_order"], 0);
    assert_eq!(json["turn_id"], serde_json::Value::Null);
}

#[test]
fn trajectory_wire_counters_round_trip_decimal_strings_and_reject_numbers() {
    let id = TrajectoryRecordId::new("record-1").expect("valid record id");
    let mut record = TrajectoryRecord::new(
        id,
        TrajectoryLane::Model,
        TrajectoryRecordKind::AssistantMessage,
        "assistant".to_owned(),
        TrajectoryRecordStatus::Running,
        4,
    );
    record.set_turn_id(Some(TrajectoryTurnId::new(7).expect("valid turn id")));
    let json = serde_json::to_value(&record).expect("record serializes");
    assert_eq!(json["start_sequence"], "4");
    assert_eq!(json["turn_id"], "7");
    let restored: TrajectoryRecord =
        serde_json::from_value(json.clone()).expect("decimal string counters deserialize");
    assert_eq!(restored.start_sequence(), 4);
    assert_eq!(restored.turn_id().map(TrajectoryTurnId::value), Some(7));

    for field in ["start_sequence", "turn_id"] {
        let mut legacy = json.clone();
        legacy[field] = serde_json::json!(9);
        assert!(
            serde_json::from_value::<TrajectoryRecord>(legacy).is_err(),
            "legacy numeric {field} must be rejected"
        );
    }
}

#[test]
fn trajectory_turn_id_rejects_zero_on_construction_and_deserialization() {
    assert!(TrajectoryTurnId::new(0).is_err());
    assert!(serde_json::from_str::<TrajectoryTurnId>(r#""0""#).is_err());
    assert!(serde_json::from_str::<TrajectoryTurnId>("0").is_err());
}

#[test]
fn snapshot_orders_records_by_sequence_then_explicit_order() {
    let session = SessionId::new("trajectory-test").expect("valid session id");
    let mut snapshot = TrajectorySnapshot::new(session);
    for (id, order) in [("record-late", 2), ("record-early", 1)] {
        let mut record = TrajectoryRecord::new(
            TrajectoryRecordId::new(id).expect("valid record id"),
            TrajectoryLane::Model,
            TrajectoryRecordKind::AssistantMessage,
            id.to_owned(),
            TrajectoryRecordStatus::Succeeded,
            4,
        );
        record.set_sequence_order(order);
        assert!(snapshot.upsert_record(record));
    }
    assert_eq!(snapshot.records()[0].id().as_str(), "record-early");
}

#[test]
fn snapshot_retains_all_records_without_a_history_cap() {
    let session = SessionId::new("trajectory-test").expect("valid session id");
    let mut snapshot = TrajectorySnapshot::new(session);
    for sequence in 1..=4_097 {
        let mut record = TrajectoryRecord::new(
            TrajectoryRecordId::new(&format!("record-{sequence}")).expect("valid record id"),
            TrajectoryLane::Model,
            TrajectoryRecordKind::AssistantMessage,
            "assistant".to_owned(),
            TrajectoryRecordStatus::Succeeded,
            sequence,
        );
        record.set_sequence_order(sequence as u32);
        assert!(snapshot.upsert_record(record));
    }

    assert_eq!(snapshot.records().len(), 4_097);
}

#[test]
fn persisted_closed_snapshot_can_be_reopened_for_resume() {
    let session = SessionId::new("trajectory-test").expect("valid session id");
    let mut snapshot = TrajectorySnapshot::new(session);

    snapshot.mark_closed();
    assert!(snapshot.is_closed());

    snapshot.reopen();
    assert!(!snapshot.is_closed());
}

#[test]
fn trajectory_wire_counters_preserve_full_width_and_nullable_timing() {
    let record = TrajectoryRecord::new(
        TrajectoryRecordId::new("counter-boundary").expect("valid id"),
        TrajectoryLane::Model,
        TrajectoryRecordKind::AssistantMessage,
        "assistant".to_owned(),
        TrajectoryRecordStatus::Running,
        u64::MAX,
    );
    let base = serde_json::to_value(&record).expect("record serializes");
    let mut input = base.clone();
    for field in [
        "start_sequence",
        "started_at_ms",
        "finished_at_ms",
        "turn_id",
    ] {
        input[field] = serde_json::json!(u64::MAX.to_string());
    }
    let restored: TrajectoryRecord = serde_json::from_value(input).expect("full-width counters");
    assert_eq!(restored.start_sequence(), u64::MAX);
    assert_eq!(restored.started_at_ms(), Some(u64::MAX));
    assert_eq!(restored.finished_at_ms(), Some(u64::MAX));
    assert_eq!(
        restored.turn_id().map(TrajectoryTurnId::value),
        Some(u64::MAX)
    );
    let encoded = serde_json::to_value(restored).expect("restored record serializes");
    for field in [
        "start_sequence",
        "started_at_ms",
        "finished_at_ms",
        "turn_id",
    ] {
        assert_eq!(encoded[field], serde_json::json!(u64::MAX.to_string()));
    }
    let restored: TrajectoryRecord = serde_json::from_value(base).expect("nullable fields");
    assert_eq!(restored.started_at_ms(), None);
    assert_eq!(restored.finished_at_ms(), None);
    assert_eq!(restored.turn_id(), None);
}

#[test]
fn trajectory_wire_counters_reject_negative_fractional_and_overflow_values() {
    let record = TrajectoryRecord::new(
        TrajectoryRecordId::new("counter-boundary").expect("valid id"),
        TrajectoryLane::Model,
        TrajectoryRecordKind::AssistantMessage,
        "assistant".to_owned(),
        TrajectoryRecordStatus::Running,
        1,
    );
    let base = serde_json::to_value(record).expect("record serializes");
    for field in [
        "start_sequence",
        "started_at_ms",
        "finished_at_ms",
        "turn_id",
    ] {
        for invalid in [
            serde_json::json!(1),
            serde_json::json!(u64::MAX),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("-1"),
            serde_json::json!(""),
            serde_json::json!("18446744073709551616"),
        ] {
            let mut input = base.clone();
            input[field] = invalid;
            assert!(
                serde_json::from_value::<TrajectoryRecord>(input).is_err(),
                "{field}"
            );
        }
    }
    for zero in [serde_json::json!(0), serde_json::json!("0")] {
        let mut input = base.clone();
        input["turn_id"] = zero;
        assert!(serde_json::from_value::<TrajectoryRecord>(input).is_err());
    }
}
