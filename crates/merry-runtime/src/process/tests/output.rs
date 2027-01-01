use super::intent;
use crate::{
    ProcessExitStatus, ProcessOutputEnvelope, ProcessPermissionProfileId, ProcessRunnerOutput,
};
use serde_json::json;

#[test]
fn process_envelope_preserves_the_artifact_wire_contract() {
    for (status, wire_status) in [
        (
            ProcessExitStatus::Exited(0),
            json!({"kind": "exited", "code": 0}),
        ),
        (
            ProcessExitStatus::Exited(2),
            json!({"kind": "exited", "code": 2}),
        ),
        (ProcessExitStatus::Cancelled, json!({"kind": "cancelled"})),
        (
            ProcessExitStatus::FailedToStart,
            json!({"kind": "failed_to_start"}),
        ),
        (
            ProcessExitStatus::DomainFailed,
            json!({"kind": "domain_failed"}),
        ),
        (ProcessExitStatus::Running, json!({"kind": "running"})),
    ] {
        let output = ProcessRunnerOutput::from_bytes(
            &intent(),
            status,
            b"\0\xffA".to_vec(),
            true,
            b"  error\r\n".to_vec(),
            false,
        )
        .expect("captured output");
        let envelope =
            ProcessOutputEnvelope::new(&output, ProcessPermissionProfileId::READ_ONLY, None);
        let value = serde_json::to_value(envelope).expect("serialize envelope");
        assert_eq!(
            value,
            json!({
                "kind": "process_action",
                "ok": matches!(
                    status,
                    ProcessExitStatus::Exited(0) | ProcessExitStatus::Running
                ),
                "permission_profile_id": "process.read_only",
                "status": wire_status,
                "stdout": {"text": "\0�A", "bytes": 3, "truncated": true, "utf8": false, "bytes_base64": "AP9B"},
                "stderr": {"text": "  error\r\n", "bytes": 9, "truncated": false, "utf8": true},
            })
        );
        let decoded: ProcessOutputEnvelope<'_> =
            serde_json::from_value(value).expect("read envelope");
        assert_eq!(decoded.exit_code(), status.exit_code().map(i64::from));
        assert_eq!(decoded.stdout().text(), output.stdout_text());
        assert_eq!(decoded.stderr().text(), output.stderr_text());
        assert_eq!(decoded.stdout().utf8(), Some(false));
        assert!(decoded.stdout().truncated());
    }
}

#[test]
fn process_envelope_reads_optional_metadata_and_unknown_fields_and_rejects_legacy_integer_status() {
    let envelope: ProcessOutputEnvelope<'_> = serde_json::from_value(json!({
        "kind": "process_action",
        "status": {"kind": "exited", "code": 7},
        "stdout": {"text": "captured output\n"},
        "permission_profile_id": "process.retired_profile",
        "permission_review": {"rationale": "recorded admission reason"},
        "future_metadata": {"version": 2},
    }))
    .expect("optional fields and unknown metadata remain readable");
    assert_eq!(envelope.exit_code(), Some(7));
    assert_eq!(envelope.ok(), None);
    assert_eq!(envelope.stdout().text(), "captured output\n");
    assert_eq!(envelope.stdout().utf8(), None);
    assert!(!envelope.stdout().truncated());
    assert_eq!(envelope.stderr().text(), "");
    assert_eq!(
        envelope.permission_profile_id(),
        Some("process.retired_profile")
    );
    assert_eq!(
        envelope.permission_rationale(),
        Some("recorded admission reason")
    );

    assert!(
        serde_json::from_value::<ProcessOutputEnvelope<'_>>(json!({
            "kind": "process_action",
            "status": 7,
            "stdout": {"text": "legacy output\n"},
        }))
        .is_err(),
        "legacy bare integer exit status must be rejected"
    );
}

#[test]
fn process_envelope_rejects_malformed_streams_instead_of_defaulting_to_empty() {
    for stream in [
        json!({}),
        json!({"content": "not empty"}),
        json!({"text": 3}),
    ] {
        for name in ["stdout", "stderr"] {
            let mut value = json!({"kind": "process_action"});
            value[name] = stream.clone();
            assert!(serde_json::from_value::<ProcessOutputEnvelope<'_>>(value).is_err());
        }
    }
    assert!(
        serde_json::from_value::<ProcessOutputEnvelope<'_>>(json!({
            "kind": "another_tool", "stdout": {"text": "unrelated output"},
        }))
        .is_err()
    );
}

#[test]
fn process_envelope_distinguishes_explicit_background_from_foreground_wait_timeout() {
    let explicit_bg = ProcessRunnerOutput::new(
        &intent(),
        ProcessExitStatus::Running,
        "listening\n",
        false,
        "",
        false,
    )
    .expect("explicit background output");
    let bg_envelope =
        ProcessOutputEnvelope::new(&explicit_bg, ProcessPermissionProfileId::READ_ONLY, None);
    let bg_json = serde_json::to_value(&bg_envelope).expect("serialize explicit background");
    assert!(
        bg_json.get("wait_timed_out_secs").is_none(),
        "explicit background must omit wait_timed_out_secs: {bg_json}"
    );
    assert_eq!(bg_envelope.status(), Some(ProcessExitStatus::Running));
    assert_eq!(bg_envelope.wait_timed_out_secs(), None);

    let timed_out_bg = ProcessRunnerOutput::new(
        &intent(),
        ProcessExitStatus::Running,
        "compiling...\n",
        false,
        "",
        false,
    )
    .expect("timed-out foreground output")
    .with_wait_timed_out_secs(45);
    let to_envelope =
        ProcessOutputEnvelope::new(&timed_out_bg, ProcessPermissionProfileId::READ_ONLY, None);
    let to_json = serde_json::to_value(&to_envelope).expect("serialize timed-out envelope");
    assert_eq!(to_json["wait_timed_out_secs"], json!(45));
    let decoded: ProcessOutputEnvelope<'_> =
        serde_json::from_value(to_json.clone()).expect("decode timed-out envelope");
    assert_eq!(decoded.status(), Some(ProcessExitStatus::Running));
    assert_eq!(decoded.wait_timed_out_secs(), Some(45));

    let sanitized = crate::process::sanitize_process_output_for_journal(
        &merry_core::ToolOutput::json(serde_json::to_string(&to_json).expect("json string")),
    );
    let after_sanitize: ProcessOutputEnvelope<'_> =
        serde_json::from_str(sanitized.as_str()).expect("sanitized envelope decodes");
    assert_eq!(after_sanitize.wait_timed_out_secs(), Some(45));
}

#[test]
fn process_envelope_preserves_raw_carriage_returns_and_omitted_lines_backward_compat() {
    let output = ProcessRunnerOutput::from_captured_streams(
        &intent(),
        ProcessExitStatus::Exited(0),
        crate::CapturedProcessStream {
            head_data: b"10%\r50%\r100%\n".to_vec(),
            tail_data: Some(b"step 1\rstep 2\r\n".to_vec()),
            total_bytes: 5_000,
            truncated: true,
            omitted_range: Some((13, 4_985)),
            omitted_lines: Some(88),
            log_path: None,
            log_rotated: false,
        },
        crate::CapturedProcessStream::default(),
    )
    .expect("captured output");

    let envelope = ProcessOutputEnvelope::new(&output, ProcessPermissionProfileId::READ_ONLY, None);
    let value = serde_json::to_value(&envelope).expect("serialize");
    // Raw artifact text must stay byte-verbatim without collapsing '\r'.
    assert_eq!(value["stdout"]["text"], json!("10%\r50%\r100%\n"));
    assert_eq!(value["stdout"]["tail_text"], json!("step 1\rstep 2\r\n"));
    assert_eq!(value["stdout"]["omitted_lines"], json!(88));

    // Legacy journal envelopes lacking `omitted_lines` continue decoding cleanly.
    let legacy: ProcessOutputEnvelope<'_> = serde_json::from_value(json!({
        "kind": "process_action",
        "status": {"kind": "exited", "code": 0},
        "stdout": {
            "text": "head\n",
            "tail_text": "tail\n",
            "total_bytes": 1000,
            "truncated": true,
            "omitted_range": [5, 995],
        },
    }))
    .expect("legacy envelope decodes");
    assert_eq!(legacy.stdout().omitted_lines(), None);
    assert_eq!(legacy.stdout().omitted_range(), Some((5, 995)));
}

#[test]
fn collapse_carriage_returns_fast_paths_and_edge_cases() {
    use crate::process::collapse_carriage_returns;
    use std::borrow::Cow;

    assert!(matches!(
        collapse_carriage_returns("plain\noutput\n"),
        Cow::Borrowed("plain\noutput\n")
    ));
    assert!(matches!(
        collapse_carriage_returns("  first\r\nsecond\r\n"),
        Cow::Borrowed("  first\r\nsecond\r\n")
    ));
    assert_eq!(collapse_carriage_returns("10%\r50%\r100%\n"), "100%\n");
    assert_eq!(collapse_carriage_returns("10%\r50%\r100%\r\n"), "100%\r\n");
    assert_eq!(collapse_carriage_returns("10%\r50%\r"), "50%");
    assert_eq!(collapse_carriage_returns("\r\r\r"), "");
    assert_eq!(collapse_carriage_returns("\r\n\r"), "\r\n");
    assert_eq!(
        collapse_carriage_returns("进度 10%\r进度 100%\n"),
        "进度 100%\n"
    );
}
