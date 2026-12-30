use crate::{SessionBuilder, SessionFixture, ToolRec, msg_rec, parse_json, rec_id};
use merry_core::{
    ToolOutputKind, TrajectoryEvent, TrajectoryLane, TrajectoryPayloadKind, TrajectoryRecordKind,
};
use serde_json::json;

pub(crate) fn build_live_session() -> SessionFixture {
    let mut s = SessionBuilder::new("sess-live");
    let t0 = 1_740_000_100_000u64;

    let u1 = s.user(
        "live-u1",
        (1, 1),
        "Stream live workspace diagnostics and verify SSE follow",
        "Run live workspace diagnostics and stream updates so we can verify auto-follow and unread indicators.",
        (t0, t0 + 30),
    );
    let t1_args = parse_json(r#"{"program":"cargo","args":["check","--locked","-p","merry-web"]}"#);
    s.snapshot.upsert_record(
        ToolRec::new(
            ("live-t1", "call-live-1"),
            "run_process",
            (1, 2),
            &u1,
            t1_args.clone(),
        )
        .summary("cargo check --locked -p merry-web")
        .times(t0 + 100, None)
        .build(),
    );

    let t1_out = r#"{"status":"ok","warnings":0,"duration_ms":480}"#;
    let index_html = "<!doctype html>\n<html lang=\"en\"><body><div id=\"app\"></div><script type=\"module\" src=\"/assets/app.js\"></script></body></html>\n";
    let search_none = r#"{"matches":[],"total":0}"#;
    s.register_output("call-live-1", ToolOutputKind::Json, t1_out.to_owned());
    s.register_output("call-live-2a", ToolOutputKind::Text, index_html.to_owned());
    s.register_output("call-live-2b", ToolOutputKind::Json, search_none.to_owned());

    let u2 = rec_id("live-u2");
    let t2a_args = parse_json(r#"{"path":"web/index.html"}"#);
    let t2b_args = parse_json(r#"{"pattern":"onclick=","path":"web/src"}"#);
    let upsert = |rev, seq, rec| TrajectoryEvent::RecordUpsert {
        revision: rev,
        latest_sequence: seq,
        record: Box::new(rec),
    };
    let live_events = vec![
        upsert(
            2,
            3,
            ToolRec::new(
                ("live-t1", "call-live-1"),
                "run_process",
                (1, 2),
                &u1,
                t1_args,
            )
            .summary("cargo check --locked -p merry-web")
            .out(TrajectoryPayloadKind::Json, t1_out.to_owned(), false)
            .ok(3)
            .times(t0 + 100, Some(t0 + 580))
            .build(),
        ),
        upsert(
            3,
            4,
            msg_rec(
                "live-a1",
                TrajectoryLane::Model,
                (1, 4),
                Some(&u1),
                (
                    "Workspace check succeeded with zero warnings.",
                    "Initial `cargo check` passed with **0 warnings**. Proceeding to Turn 2 checks.",
                ),
                (t0 + 620, t0 + 910),
            ),
        ),
        upsert(
            4,
            5,
            msg_rec(
                "live-u2",
                TrajectoryLane::Input,
                (2, 5),
                None,
                (
                    "Inspect web/index.html and search for inline scripts",
                    "Inspect `web/index.html` and search `web/src` to confirm zero inline event handlers.",
                ),
                (t0 + 1_100, t0 + 1_120),
            ),
        ),
        upsert(
            5,
            6,
            ToolRec::new(
                ("live-t2a", "call-live-2a"),
                "read_file",
                (2, 6),
                &u2,
                t2a_args.clone(),
            )
            .summary("web/index.html")
            .order(0)
            .times(t0 + 1_200, None)
            .build(),
        ),
        upsert(
            6,
            6,
            ToolRec::new(
                ("live-t2b", "call-live-2b"),
                "search_files",
                (2, 6),
                &u2,
                t2b_args.clone(),
            )
            .summary("search_files(\"onclick=\")")
            .order(1)
            .times(t0 + 1_205, None)
            .build(),
        ),
        upsert(
            7,
            7,
            ToolRec::new(
                ("live-t2a", "call-live-2a"),
                "read_file",
                (2, 6),
                &u2,
                t2a_args,
            )
            .summary("web/index.html")
            .order(0)
            .out(TrajectoryPayloadKind::Text, index_html.to_owned(), false)
            .ok(7)
            .times(t0 + 1_200, Some(t0 + 1_410))
            .build(),
        ),
        upsert(
            8,
            8,
            ToolRec::new(
                ("live-t2b", "call-live-2b"),
                "search_files",
                (2, 6),
                &u2,
                t2b_args,
            )
            .summary("search_files(\"onclick=\")")
            .order(1)
            .out(TrajectoryPayloadKind::Json, search_none.to_owned(), false)
            .ok(8)
            .times(t0 + 1_205, Some(t0 + 1_450))
            .build(),
        ),
        upsert(
            9,
            9,
            msg_rec(
                "live-a2",
                TrajectoryLane::Model,
                (2, 9),
                Some(&u2),
                (
                    "Confirmed strict CSP compliance; closing live session.",
                    "Verified `web/index.html` uses an external ES module and zero inline `onclick=` handlers exist.",
                ),
                (t0 + 1_500, t0 + 1_820),
            ),
        ),
        TrajectoryEvent::SessionClosed {
            revision: 10,
            latest_sequence: 9,
        },
    ];
    s.finish(2, false, live_events)
}

pub(crate) fn build_large_session() -> SessionFixture {
    let mut s = SessionBuilder::new("sess-large");
    let mut seq = 0u64;
    let mut now_ms = 1_740_001_000_000u64;

    for turn in 1u64..=25 {
        seq += 1;
        let user_id = s.user(
            &format!("large-t{turn:02}-u"),
            (turn, seq),
            &format!("Turn {turn}: Inspect module group {turn:02} and verify invariants"),
            &format!(
                "Turn {turn}: Inspect `crates/module_{turn:02}`, run batch checks, and record findings."
            ),
            (now_ms, now_ms + 25),
        );
        now_ms += 60;

        for batch in 0u32..7 {
            seq += 1;
            let batch_seq = seq;
            for slot in 0u32..3 {
                let idx = batch * 3 + slot;
                let rid = format!("large-t{turn:02}-tool-{idx:02}");
                let cid = format!("call-large-{turn:02}-{idx:02}");
                let is_failed = turn % 5 == 0 && batch == 6 && slot == 2;
                let (tool, args, summary, kind, out_body) = match (idx % 4, is_failed) {
                    (_, true) => (
                        "run_process",
                        json!({ "program": "cargo", "args": ["test", format!("module_{turn:02}")] }),
                        format!("cargo test module_{turn:02} (failed)"),
                        TrajectoryPayloadKind::Text,
                        format!("assertion failed in module_{turn:02}::test_case_{idx}"),
                    ),
                    (0, false) => (
                        "search_files",
                        json!({ "pattern": format!("fn check_{turn:02}"), "path": "crates" }),
                        format!("search_files(\"fn check_{turn:02}\")"),
                        TrajectoryPayloadKind::Json,
                        json!({ "matches": idx + 1, "turn": turn }).to_string(),
                    ),
                    (1, false) => (
                        "read_file",
                        json!({ "path": format!("crates/module_{turn:02}/src/part_{slot}.rs") }),
                        format!("crates/module_{turn:02}/src/part_{slot}.rs"),
                        TrajectoryPayloadKind::Text,
                        format!("// module_{turn:02} part_{slot}\npub fn ok() -> bool {{ true }}\n"),
                    ),
                    (2, false) => (
                        "run_process",
                        json!({ "program": "cargo", "args": ["check", "-p", format!("pkg-{turn:02}")] }),
                        format!("cargo check -p pkg-{turn:02}"),
                        TrajectoryPayloadKind::Text,
                        format!("Finished dev check for pkg-{turn:02} in 0.14s\n"),
                    ),
                    _ => (
                        "apply_patch",
                        json!({ "patch": format!("*** Begin Patch\n*** Update File: crates/module_{turn:02}/src/lib.rs\n@@\n-pub const V: u32 = {turn};\n+pub const V: u32 = {};\n*** End Patch", turn + 1) }),
                        format!("Update module_{turn:02}/src/lib.rs"),
                        TrajectoryPayloadKind::Json,
                        json!({ "ok": true, "changes": [{ "path": format!("crates/module_{turn:02}/src/lib.rs"), "action": "update", "added": 1, "removed": 1 }] }).to_string(),
                    ),
                };

                if batch == 0 && slot == 0 {
                    let out_kind = if kind == TrajectoryPayloadKind::Json {
                        ToolOutputKind::Json
                    } else {
                        ToolOutputKind::Text
                    };
                    s.register_output(&cid, out_kind, out_body.clone());
                }

                let start = now_ms + u64::from(slot) * 10;
                let end = now_ms + 45 + u64::from(slot) * 30 + u64::from(batch) * 10;
                let b = ToolRec::new((&rid, &cid), tool, (turn, batch_seq), &user_id, args)
                    .summary(summary)
                    .order(slot)
                    .out(kind, out_body, false)
                    .times(start, Some(end));
                let rec = if is_failed {
                    b.fail(
                        batch_seq + 1,
                        "tool_execution_failed",
                        &format!("module_{turn:02} check exited with code 101"),
                    )
                    .build()
                } else {
                    b.ok(batch_seq + 1).build()
                };
                s.snapshot.upsert_record(rec);
            }
            seq += 1;
            now_ms += 180;
        }

        seq += 1;
        s.assistant(
            &format!("large-t{turn:02}-a1"),
            (turn, seq),
            &user_id,
            &format!("Turn {turn}: completed 7 parallel tool batches"),
            &format!("Completed 21 tool calls for module group `{turn:02}`."),
            (now_ms, now_ms + 90),
        );
        now_ms += 110;

        seq += 1;
        let is_ckpt = turn % 8 == 0;
        s.system(
            &format!("large-t{turn:02}-sys"),
            if is_ckpt {
                (TrajectoryRecordKind::Compaction, "Compaction")
            } else {
                (TrajectoryRecordKind::Lifecycle, "Step checkpoint")
            },
            (turn, seq),
            &user_id,
            &if is_ckpt {
                format!(
                    "Context checkpoint installed: ckpt-{turn:02} ({} history items)",
                    turn * 25
                )
            } else {
                format!("Turn {turn} step lifecycle verified")
            },
            (now_ms, now_ms + 40),
        );
        now_ms += 60;

        seq += 1;
        s.assistant(
            &format!("large-t{turn:02}-a2"),
            (turn, seq),
            &user_id,
            &format!("Turn {turn} finished cleanly."),
            &format!("Turn {turn} summary: verified all targets across module group `{turn:02}`."),
            (now_ms, now_ms + 120),
        );
        now_ms += 200;
    }

    s.finish(seq, true, Vec::new())
}
