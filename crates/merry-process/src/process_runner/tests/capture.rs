#[cfg(unix)]
use crate::process_runner::{BackgroundSupervisor, TokioProcessRunner};
use crate::process_runner::{
    capture::{
        CaptureConfig, SessionLogDir, StreamCapture, drain_capture, execute_read_window,
        prev_log_path,
    },
    capture_decode::incomplete_utf8_suffix_len,
    prune_exited_vec,
};
use merry_runtime::{
    BackgroundProcessId, BackgroundProcessState, BackgroundProcessSummary, BackgroundReadQuery,
    BackgroundReadRange, BackgroundReadResult, BackgroundReadStream, ToolOutputStream,
};
#[cfg(unix)]
use merry_runtime::{
    ProcessActionIntent, ProcessEnvPolicy, ProcessRunner, ProcessRunnerContext, ProcessRunnerError,
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::Notify};
use tokio_util::sync::CancellationToken;

fn read_query(
    stream: BackgroundReadStream,
    range: BackgroundReadRange,
    max_bytes: usize,
) -> BackgroundReadQuery {
    BackgroundReadQuery {
        stream,
        range,
        max_bytes,
        wait_timeout: Duration::ZERO,
        wait_for_exit: false,
        coalesce_window: Duration::ZERO,
    }
}

fn delta_range(stdout_offset: u64, stderr_offset: u64, prefer_tail: bool) -> BackgroundReadRange {
    BackgroundReadRange::FromOffsets {
        stdout_offset,
        stderr_offset,
        prefer_tail_on_overflow: prefer_tail,
    }
}

fn with_wait(
    mut q: BackgroundReadQuery,
    wait_timeout: Duration,
    wait_for_exit: bool,
    coalesce_window: Duration,
) -> BackgroundReadQuery {
    q.wait_timeout = wait_timeout;
    q.wait_for_exit = wait_for_exit;
    q.coalesce_window = coalesce_window;
    q
}

fn test_summary(state: BackgroundProcessState, out: u64, err: u64) -> BackgroundProcessSummary {
    BackgroundProcessSummary::new(
        BackgroundProcessId::new("bg-1").expect("id"),
        "cmd",
        None,
        state,
    )
    .with_output_bytes(out, err)
}

fn small_config(base_dir: PathBuf, inline: usize, tail: usize, rotate: u64) -> CaptureConfig {
    CaptureConfig {
        base_dir,
        inline_cap_bytes: inline,
        tail_ram_bytes: tail,
        log_rotate_bytes: rotate,
        max_exited_retained: 32,
    }
}

async fn read_now(
    out: &Arc<StreamCapture>,
    err: &Arc<StreamCapture>,
    query: BackgroundReadQuery,
) -> BackgroundReadResult {
    let notify = Arc::new(Notify::new());
    execute_read_window(
        out,
        err,
        &notify,
        || {
            test_summary(
                BackgroundProcessState::Running { pid: 1 },
                out.total_written(),
                err.total_written(),
            )
        },
        query,
        CancellationToken::new(),
    )
    .await
}

async fn wait_until_written(cap: &Arc<StreamCapture>, notify: &Arc<Notify>, target: u64) {
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if cap.total_written() >= target {
            return;
        }
        notified.await;
    }
}

#[tokio::test]
async fn drain_capture_inline_spill_rotation_fallback_and_tempdir_cleanup() {
    let root = tempfile::tempdir().expect("temp root");

    // 1. <= inline_cap: zero files, zero temp directory created.
    let inline_dir = Arc::new(SessionLogDir::with_config(small_config(
        root.path().to_path_buf(),
        64,
        64,
        128,
    )));
    let inline_cap = Arc::new(StreamCapture::new(64, 64));
    let (mut writer, reader) = tokio::io::duplex(256);
    let drain = tokio::spawn(drain_capture(
        reader,
        Arc::clone(&inline_cap),
        Arc::clone(&inline_dir),
        inline_dir.next_prefix(false),
        ToolOutputStream::Stdout,
        None,
        Arc::new(Notify::new()),
    ));
    writer.write_all(&[b'a'; 64]).await.expect("write inline");
    drop(writer);
    drain.await.expect("join").expect("drain ok");
    assert!(
        inline_dir.dir_path().is_none(),
        "<= inline_cap creates 0 files"
    );
    let snap = inline_cap.snapshot_captured(64);
    assert!(!snap.truncated && snap.tail_data.is_none() && snap.log_path.is_none());
    assert_eq!(snap.head_data.len(), 64);

    // 2. > inline_cap: lazy .log complete from byte 0 & readable before EOF; TempDir drops cleanly.
    let spill_dir = Arc::new(SessionLogDir::with_config(small_config(
        root.path().to_path_buf(),
        64,
        64,
        1024,
    )));
    let spill_cap = Arc::new(StreamCapture::new(64, 64));
    let spill_notify = Arc::new(Notify::new());
    let (mut writer, reader) = tokio::io::duplex(512);
    let drain = tokio::spawn(drain_capture(
        reader,
        Arc::clone(&spill_cap),
        Arc::clone(&spill_dir),
        spill_dir.next_prefix(true),
        ToolOutputStream::Stdout,
        None,
        Arc::clone(&spill_notify),
    ));
    writer.write_all(&[b'H'; 64]).await.expect("write head");
    writer.write_all(&[b'T'; 40]).await.expect("write overflow");
    wait_until_written(&spill_cap, &spill_notify, 104).await;
    let res = read_now(
        &spill_cap,
        &Arc::new(StreamCapture::new(64, 64)),
        read_query(BackgroundReadStream::Stdout, delta_range(64, 0, false), 64),
    )
    .await;
    let log_path = res.stdout.log_path.expect("log_path ready on overflow");
    let on_disk = std::fs::read(&log_path).expect("log file immediately readable");
    assert_eq!(on_disk, [vec![b'H'; 64], vec![b'T'; 40]].concat());
    let session_dir_path = spill_dir.dir_path().expect("dir allocated");
    drop(writer);
    drain.await.expect("join").expect("drain ok");
    let folded = spill_cap.snapshot_captured(64);
    assert!(folded.truncated && folded.omitted_range == Some((21, 61)));
    assert_eq!(folded.omitted_lines, None);
    assert_eq!(folded.head_data, vec![b'H'; 21]);
    assert_eq!(
        folded.tail_data.as_deref(),
        Some([vec![b'H'; 3], vec![b'T'; 40]].concat().as_slice())
    );
    drop(spill_dir);
    assert!(!session_dir_path.exists(), "TempDir cleans up on Drop");

    // 3. 2-file .prev rotation at rotate_bytes (including single chunk > rotate_bytes).
    let rot_dir = Arc::new(SessionLogDir::with_config(small_config(
        root.path().to_path_buf(),
        32,
        32,
        64,
    )));
    let rot_cap = Arc::new(StreamCapture::new(32, 32));
    let rot_notify = Arc::new(Notify::new());
    let (mut writer, reader) = tokio::io::duplex(512);
    let drain = tokio::spawn(drain_capture(
        reader,
        Arc::clone(&rot_cap),
        Arc::clone(&rot_dir),
        rot_dir.next_prefix(false),
        ToolOutputStream::Stdout,
        None,
        Arc::clone(&rot_notify),
    ));
    writer.write_all(&[b'1'; 32]).await.expect("w1");
    wait_until_written(&rot_cap, &rot_notify, 32).await;
    writer.write_all(&[b'2'; 32]).await.expect("w2");
    wait_until_written(&rot_cap, &rot_notify, 64).await;
    writer.write_all(&[b'3'; 40]).await.expect("w3 rotate");
    wait_until_written(&rot_cap, &rot_notify, 104).await;
    writer.write_all(&[b'4'; 80]).await.expect("w4 > rotate");
    drop(writer);
    drain.await.expect("join").expect("drain ok");
    let rot_snap = rot_cap.snapshot_captured(32);
    assert!(rot_snap.log_rotated);
    let rot_path = rot_snap.log_path.expect("rotated path");
    assert_eq!(
        std::fs::read(&rot_path).expect("current log"),
        vec![b'4'; 80]
    );
    assert_eq!(
        std::fs::read(prev_log_path(&rot_path)).expect(".prev log"),
        vec![b'3'; 40]
    );

    // 4. Unwritable base_dir degrades cleanly to RAM tail without blocking pipe.
    let not_a_dir = root.path().join("not-a-dir");
    std::fs::write(&not_a_dir, b"x").expect("regular file");
    let bad_dir = Arc::new(SessionLogDir::with_config(small_config(
        not_a_dir, 32, 32, 64,
    )));
    let bad_cap = Arc::new(StreamCapture::new(32, 32));
    let (mut writer, reader) = tokio::io::duplex(512);
    let drain = tokio::spawn(drain_capture(
        reader,
        Arc::clone(&bad_cap),
        Arc::clone(&bad_dir),
        bad_dir.next_prefix(false),
        ToolOutputStream::Stdout,
        None,
        Arc::new(Notify::new()),
    ));
    let payload = [vec![b'A'; 32], vec![b'M'; 200], vec![b'Z'; 32]].concat();
    writer.write_all(&payload).await.expect("pipe drains");
    drop(writer);
    drain.await.expect("join").expect("drain ok");
    assert!(bad_cap.log_write_failed());
    let bad_snap = bad_cap.snapshot_captured(32);
    assert!(bad_snap.log_path.is_none() && !bad_snap.log_rotated && bad_snap.total_bytes == 264);
    assert_eq!(bad_snap.head_data, vec![b'A'; 10]);
    assert_eq!(bad_snap.tail_data.as_deref(), Some([b'Z'; 22].as_slice()));

    // 5. Later write failure after rotation clears both log_path and stale log_rotated.
    let fail_after_rot = StreamCapture::new(16, 16);
    fail_after_rot.commit_chunk(b"first", Some(root.path().join("x.log")), true, false);
    assert!(fail_after_rot.snapshot_captured(16).log_rotated);
    fail_after_rot.commit_chunk(b"second", None, true, true);
    let cleared = fail_after_rot.snapshot_captured(16);
    assert!(cleared.log_path.is_none() && !cleared.log_rotated);
}

#[tokio::test]
async fn utf8_decoding_mixed_binary_split_char_stray_cont_3x_cap_and_tiny_budget() {
    assert_eq!(incomplete_utf8_suffix_len(b"\xff\xe4\xb8"), 2);
    assert_eq!(incomplete_utf8_suffix_len(b"\xff\xe4\xb8\xad"), 0);
    assert_eq!(incomplete_utf8_suffix_len(b"\xc3"), 1);
    assert_eq!(incomplete_utf8_suffix_len(b"\xe4\xb8"), 2);
    assert_eq!(incomplete_utf8_suffix_len(b"\xf0\x9f\x98"), 3);
    assert_eq!(incomplete_utf8_suffix_len(b"\xe4\xb8\xff"), 0);

    let err = Arc::new(StreamCapture::new(64, 64));

    // Split multi-byte UTF-8 across chunks.
    let cap = Arc::new(StreamCapture::new(64, 64));
    cap.push_ram(&[0xE4, 0xB8]);
    let w1 = read_now(
        &cap,
        &err,
        read_query(BackgroundReadStream::Stdout, delta_range(0, 0, true), 64),
    )
    .await;
    assert_eq!((w1.stdout.text.as_str(), w1.stdout.next_offset), ("", 0));
    cap.push_ram(&[0xAD]);
    let w2 = read_now(
        &cap,
        &err,
        read_query(BackgroundReadStream::Stdout, delta_range(0, 0, true), 64),
    )
    .await;
    assert_eq!(
        (
            w2.stdout.text.as_str(),
            w2.stdout.next_offset,
            w2.stdout.non_utf8
        ),
        ("中", 3, false)
    );

    // Split valid UTF-8 char followed by stray 0x80: skip ONLY the split char, keep stray 0x80.
    let split = Arc::new(StreamCapture::new(64, 64));
    split.push_ram(&[
        b'x', b'y', 0xE4, 0xB8, 0xAD, 0x80, b'a', b'b', b'c', b'd', b'e',
    ]);
    split.mark_eof();
    let sw = read_now(
        &split,
        &err,
        read_query(BackgroundReadStream::Stdout, BackgroundReadRange::Tail, 8),
    )
    .await;
    assert_eq!(
        (
            sw.stdout.text.as_str(),
            sw.stdout.start_offset,
            sw.stdout.next_offset,
            sw.stdout.non_utf8
        ),
        ("\u{FFFD}abcde", 5, 11, true)
    );

    // Non-UTF-8 3x inflation cap: forward & tail both strictly <= budget; tail keeps latest bytes.
    let bin = Arc::new(StreamCapture::new(64, 64));
    bin.push_ram(&[vec![0xFF; 20], b"END".to_vec()].concat());
    bin.mark_eof();
    let fwd = read_now(
        &bin,
        &err,
        read_query(BackgroundReadStream::Stdout, delta_range(0, 0, false), 10),
    )
    .await;
    assert_eq!(
        (
            fwd.stdout.text.as_str(),
            fwd.stdout.next_offset,
            fwd.stdout.non_utf8
        ),
        ("\u{FFFD}\u{FFFD}\u{FFFD}", 3, true)
    );
    let tail = read_now(
        &bin,
        &err,
        read_query(BackgroundReadStream::Stdout, delta_range(0, 0, true), 10),
    )
    .await;
    assert_eq!(
        (
            tail.stdout.text.as_str(),
            tail.stdout.next_offset,
            tail.stdout.skipped_bytes
        ),
        ("\u{FFFD}\u{FFFD}END", 23, tail.stdout.start_offset)
    );
    assert!(tail.stdout.text.len() <= 10);

    // Tiny budget (< 3) never exceeds budget.
    let tiny = read_now(
        &bin,
        &err,
        read_query(BackgroundReadStream::Stdout, delta_range(0, 0, false), 2),
    )
    .await;
    assert_eq!((tiny.stdout.text.len(), tiny.stdout.next_offset), (0, 0));

    // Sequential forward read (prefer_tail: false) stops at head_len before evicted gap, then reports exact skipped_bytes.
    let gap = Arc::new(StreamCapture::new(8, 8));
    gap.push_ram(b"01234567XXXXXXXXabcdefgh");
    gap.mark_eof();
    let p1 = read_now(
        &gap,
        &err,
        read_query(BackgroundReadStream::Stdout, delta_range(2, 0, false), 16),
    )
    .await;
    assert_eq!(
        (
            p1.stdout.text.as_str(),
            p1.stdout.next_offset,
            p1.stdout.skipped_bytes
        ),
        ("234567", 8, 0)
    );
    let p2 = read_now(
        &gap,
        &err,
        read_query(BackgroundReadStream::Stdout, delta_range(8, 0, false), 16),
    )
    .await;
    assert_eq!(
        (
            p2.stdout.text.as_str(),
            p2.stdout.start_offset,
            p2.stdout.skipped_bytes
        ),
        ("abcdefgh", 16, 8)
    );
}

#[tokio::test(start_paused = true)]
async fn incomplete_trailing_utf8_waits_without_busy_spin() {
    let err = Arc::new(StreamCapture::new(64, 64));

    // 1. Completing 3rd byte wakes immediately without spinning early.
    let (out, notify) = (
        Arc::new(StreamCapture::new(64, 64)),
        Arc::new(Notify::new()),
    );
    out.push_ram(&[0xE4, 0xB8]);
    let reader = tokio::spawn({
        let (o, e, n) = (Arc::clone(&out), Arc::clone(&err), Arc::clone(&notify));
        async move {
            execute_read_window(
                &o,
                &e,
                &n,
                || {
                    test_summary(
                        BackgroundProcessState::Running { pid: 1 },
                        o.total_written(),
                        0,
                    )
                },
                with_wait(
                    read_query(BackgroundReadStream::Stdout, delta_range(0, 0, true), 64),
                    Duration::from_secs(5),
                    false,
                    Duration::ZERO,
                ),
                CancellationToken::new(),
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !reader.is_finished(),
        "incomplete UTF-8 must wait instead of busy-spinning"
    );
    out.push_ram(&[0xAD]);
    notify.notify_waiters();
    let res = reader.await.expect("join");
    assert_eq!(
        (res.stdout.text.as_str(), res.stdout.next_offset),
        ("中", 3)
    );
    assert!(res.waited_ms >= 1000);

    // 2. EOF on incomplete trailing bytes while running wakes and flushes U+FFFD.
    let (out2, notify2) = (
        Arc::new(StreamCapture::new(64, 64)),
        Arc::new(Notify::new()),
    );
    out2.push_ram(&[0xE4, 0xB8]);
    let reader2 = tokio::spawn({
        let (o, e, n) = (Arc::clone(&out2), Arc::clone(&err), Arc::clone(&notify2));
        async move {
            execute_read_window(
                &o,
                &e,
                &n,
                || {
                    test_summary(
                        BackgroundProcessState::Running { pid: 1 },
                        o.total_written(),
                        0,
                    )
                },
                with_wait(
                    read_query(BackgroundReadStream::Stdout, delta_range(0, 0, true), 64),
                    Duration::from_secs(5),
                    false,
                    Duration::ZERO,
                ),
                CancellationToken::new(),
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!reader2.is_finished());
    out2.mark_eof();
    notify2.notify_waiters();
    let res2 = reader2.await.expect("join");
    assert_eq!(
        (
            res2.stdout.text.as_str(),
            res2.stdout.next_offset,
            res2.stdout.non_utf8
        ),
        ("\u{FFFD}", 2, true)
    );
}

#[tokio::test(start_paused = true)]
async fn read_window_coalesce_wait_for_exit_both_or_tail_baseline_and_dual_budget() {
    let out = Arc::new(StreamCapture::new(64 * 1024, 64 * 1024));
    let err = Arc::new(StreamCapture::new(64 * 1024, 64 * 1024));
    let notify = Arc::new(Notify::new());
    let state = Arc::new(Mutex::new(BackgroundProcessState::Running { pid: 7 }));

    let spawn_read = |q: BackgroundReadQuery| {
        let (o, e, n, s) = (
            Arc::clone(&out),
            Arc::clone(&err),
            Arc::clone(&notify),
            Arc::clone(&state),
        );
        tokio::spawn(async move {
            execute_read_window(
                &o,
                &e,
                &n,
                || {
                    test_summary(
                        s.lock().unwrap().clone(),
                        o.total_written(),
                        e.total_written(),
                    )
                },
                q,
                CancellationToken::new(),
            )
            .await
        })
    };

    // 1. coalesce_window batches two chunks arriving within 200ms.
    let task = spawn_read(with_wait(
        read_query(BackgroundReadStream::Stdout, delta_range(0, 0, true), 1024),
        Duration::from_secs(5),
        false,
        Duration::from_millis(200),
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    out.push_ram(b"chunk1\n");
    notify.notify_waiters();
    tokio::time::sleep(Duration::from_millis(80)).await;
    out.push_ram(b"chunk2\n");
    notify.notify_waiters();
    let coalesced = task.await.expect("coalesce");
    assert_eq!(coalesced.stdout.text, "chunk1\nchunk2\n");
    assert!(coalesced.waited_ms >= 250);

    // 2. Both OR wakeup: stderr wakes immediately when stdout has 0 new bytes.
    let both_task = spawn_read(with_wait(
        read_query(BackgroundReadStream::Both, delta_range(14, 0, true), 1024),
        Duration::from_secs(5),
        false,
        Duration::ZERO,
    ));
    tokio::time::sleep(Duration::from_millis(40)).await;
    err.push_ram(b"err-wake\n");
    notify.notify_waiters();
    let both_res = both_task.await.expect("both");
    assert_eq!(
        (both_res.stdout.text.as_str(), both_res.stderr.text.as_str()),
        ("", "err-wake\n")
    );

    // 3. Tail + wait_timeout uses atomic initial baseline.
    let tail_task = spawn_read(with_wait(
        read_query(
            BackgroundReadStream::Stdout,
            BackgroundReadRange::Tail,
            1024,
        ),
        Duration::from_secs(2),
        false,
        Duration::ZERO,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !tail_task.is_finished(),
        "Tail wait must wait for bytes newer than baseline"
    );
    out.push_ram(b"tail-new\n");
    notify.notify_waiters();
    let tail_res = tail_task.await.expect("tail");
    assert_eq!(tail_res.stdout.text, "chunk1\nchunk2\ntail-new\n");
    assert!(tail_res.waited_ms >= 100);

    // 4. wait_for_exit timeout ignores unread bytes while running and returns accumulated delta.
    let wfe_timeout = spawn_read(with_wait(
        read_query(BackgroundReadStream::Stdout, delta_range(23, 0, true), 1024),
        Duration::from_millis(300),
        true,
        Duration::ZERO,
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    out.push_ram(b"during-wait\n");
    notify.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !wfe_timeout.is_finished(),
        "wait_for_exit must ignore output while running"
    );
    let timed = wfe_timeout.await.expect("wfe timeout");
    assert_eq!(timed.stdout.text, "during-wait\n");
    assert!(matches!(
        timed.summary.state(),
        BackgroundProcessState::Running { .. }
    ));
    assert!(timed.waited_ms >= 300);

    // 5. wait_for_exit normal wake on terminal + EOF.
    let wfe_exit = spawn_read(with_wait(
        read_query(BackgroundReadStream::Both, delta_range(35, 9, true), 1024),
        Duration::from_secs(5),
        true,
        Duration::ZERO,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    out.push_ram(b"final\n");
    out.mark_eof();
    err.mark_eof();
    *state.lock().unwrap() = BackgroundProcessState::Exited { code: 0 };
    notify.notify_waiters();
    let exited = wfe_exit.await.expect("wfe exit");
    assert_eq!(
        exited.summary.state(),
        &BackgroundProcessState::Exited { code: 0 }
    );
    assert_eq!(exited.stdout.text, "final\n");
    assert!(exited.stdout.eof && exited.stderr.eof);

    // 6. Dual-stream stderr_floor applied uniformly for BOTH FromOffsets and Tail.
    let (big_out, big_err) = (
        Arc::new(StreamCapture::new(64 * 1024, 64 * 1024)),
        Arc::new(StreamCapture::new(64 * 1024, 64 * 1024)),
    );
    big_out.push_ram(&vec![b'O'; 20_000]);
    big_err.push_ram(&vec![b'E'; 20_000]);
    big_out.mark_eof();
    big_err.mark_eof();
    for range in [BackgroundReadRange::Tail, delta_range(0, 0, true)] {
        let res = read_now(
            &big_out,
            &big_err,
            read_query(BackgroundReadStream::Both, range, 16_384),
        )
        .await;
        assert!(res.stderr.text.len() >= 16_384 / 3);
        assert!(res.stdout.text.len() + res.stderr.text.len() <= 16_384);
    }
}

#[test]
fn prune_exited_vec_keeps_running_and_evicts_oldest_exited() {
    let mut items = vec![
        ("e1", false),
        ("r1", true),
        ("e2", false),
        ("e3", false),
        ("r2", true),
        ("e4", false),
    ];
    prune_exited_vec(&mut items, 2, |(_, running)| *running);
    let kept: Vec<&str> = items.into_iter().map(|(name, _)| name).collect();
    assert_eq!(kept, vec!["r1", "e3", "r2", "e4"]);
}

#[cfg(unix)]
#[tokio::test]
async fn background_exit_eof_single_pipe_grandchild_lock_free_stop_and_cancel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("gc.pid");
    let runner =
        TokioProcessRunner::new().with_background(BackgroundSupervisor::with_config(small_config(
            dir.path().to_path_buf(),
            64 * 1024,
            64 * 1024,
            64 * 1024 * 1024,
        )));

    // 1. Background process writes stdout, spawns grandchild holding ONLY stderr open, then exits.
    // Exercises AbortOnDropHandle::abort_and_wait after stdout_reader already completed.
    let script = format!(
        "sleep 1.2; echo stdout-done; sleep 30 1>/dev/null & echo $! > '{}'; exit 0",
        pidfile.display()
    );
    let out = runner
        .run(
            ProcessActionIntent::new(
                vec!["/bin/sh".to_owned(), "-c".to_owned(), script],
                None,
                ProcessEnvPolicy::empty(),
                None,
                4096,
                4096,
            )
            .expect("intent")
            .with_background(true),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("retained");
    let bg_id = out.background_process_id().expect("bg id").clone();
    let control = runner.background_control().expect("control");
    let finished = control
        .read_window(
            &bg_id,
            with_wait(
                read_query(BackgroundReadStream::Both, delta_range(0, 0, true), 4096),
                Duration::from_secs(5),
                true,
                Duration::ZERO,
            ),
            CancellationToken::new(),
        )
        .await
        .expect("read_window");
    assert_eq!(
        finished.summary.state(),
        &BackgroundProcessState::Exited { code: 0 }
    );
    assert!(finished.stdout.eof && finished.stderr.eof);
    assert!(finished.stdout.text.contains("stdout-done"));
    assert!(
        control
            .list()
            .iter()
            .any(|s| s.id() == &bg_id && s.stdout_bytes() > 0)
    );
    if let Ok(raw) = std::fs::read_to_string(&pidfile)
        && let Ok(gc_pid) = raw.trim().parse::<i32>()
        && let Some(pid) = rustix::process::Pid::from_raw(gc_pid)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }

    // 2. Lock-free stop() wakes waiting read_window immediately with Killed + EOF.
    let sleep_out = runner
        .run(
            ProcessActionIntent::new(
                vec![crate::tests::unix_bin("sleep"), "30".to_owned()],
                None,
                ProcessEnvPolicy::empty(),
                None,
                4096,
                4096,
            )
            .expect("sleep intent")
            .with_background(true),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("retained sleep");
    let sleep_id = sleep_out.background_process_id().expect("sleep id").clone();
    let sleep_pid = sleep_out.running_pid().expect("sleep pid");
    let waiter = tokio::spawn({
        let (ctl, id) = (Arc::clone(&control), sleep_id.clone());
        async move {
            ctl.read_window(
                &id,
                with_wait(
                    read_query(BackgroundReadStream::Both, BackgroundReadRange::Tail, 4096),
                    Duration::from_secs(5),
                    true,
                    Duration::ZERO,
                ),
                CancellationToken::new(),
            )
            .await
        }
    });
    tokio::task::yield_now().await;
    let stop_started = std::time::Instant::now();
    assert!(control.stop(&sleep_id).expect("stop").changed());
    assert!(
        stop_started.elapsed() < Duration::from_millis(80),
        "stop() must not sleep under lock"
    );
    let waited = waiter.await.expect("join").expect("read ok");
    assert_eq!(waited.summary.state(), &BackgroundProcessState::Killed);
    assert!(waited.stdout.eof && waited.stderr.eof);
    super::execution::wait_until_dead(sleep_pid).await;

    // 3. Foreground & stdin-payload cancellation (execution.rs path) cancels and kills cleanly.
    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let mut stdin_cmd = tokio::process::Command::new(crate::tests::unix_bin("sleep"));
    stdin_cmd
        .arg("30")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let stdin_res = crate::process_runner::execution::run_spawned_process_with_stdin(
        stdin_cmd,
        Some(vec![b'x'; 256 * 1024]),
        None,
        ProcessActionIntent::new(
            vec![crate::tests::unix_bin("sleep"), "30".to_owned()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            4096,
            4096,
        )
        .expect("stdin cancel intent"),
        ProcessRunnerContext::new(pre_cancelled),
        "sleep".to_owned(),
        BackgroundSupervisor::new(),
    )
    .await;
    assert_eq!(stdin_res, Err(ProcessRunnerError::Cancelled));

    let cancel_token = CancellationToken::new();
    let fg = tokio::spawn({
        let tok = cancel_token.clone();
        async move {
            TokioProcessRunner::new()
                .run(
                    ProcessActionIntent::new(
                        vec![crate::tests::unix_bin("sleep"), "30".to_owned()],
                        None,
                        ProcessEnvPolicy::empty(),
                        None,
                        4096,
                        4096,
                    )
                    .expect("intent"),
                    ProcessRunnerContext::new(tok),
                )
                .await
        }
    });
    tokio::task::yield_now().await;
    cancel_token.cancel();
    assert_eq!(fg.await.expect("join"), Err(ProcessRunnerError::Cancelled));

    // 4. Evicting a stopped process via `prune_exited_vec` right after `stop()` still marks EOF
    //    and wakes an in-flight `wait_for_exit` reader without stranding until timeout.
    let prune_runner = TokioProcessRunner::new().with_background(
        BackgroundSupervisor::with_config(CaptureConfig {
            base_dir: dir.path().to_path_buf(),
            max_exited_retained: 1,
            ..CaptureConfig::default()
        }),
    );
    let prune_ctl = prune_runner.background_control().expect("prune control");
    let bg_sleep = || {
        ProcessActionIntent::new(
            vec![crate::tests::unix_bin("sleep"), "30".to_owned()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            4096,
            4096,
        )
        .expect("sleep intent")
        .with_background(true)
    };
    let p1 = prune_runner
        .run(
            bg_sleep(),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("p1");
    let p2 = prune_runner
        .run(
            bg_sleep(),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("p2");
    let (id1, id2) = (
        p1.background_process_id().expect("id1").clone(),
        p2.background_process_id().expect("id2").clone(),
    );
    let evicted_waiter = tokio::spawn({
        let (ctl, id) = (Arc::clone(&prune_ctl), id1.clone());
        async move {
            ctl.read_window(
                &id,
                with_wait(
                    read_query(BackgroundReadStream::Both, BackgroundReadRange::Tail, 4096),
                    Duration::from_secs(5),
                    true,
                    Duration::ZERO,
                ),
                CancellationToken::new(),
            )
            .await
        }
    });
    tokio::task::yield_now().await;
    assert!(prune_ctl.stop(&id1).expect("stop p1").changed());
    assert!(prune_ctl.stop(&id2).expect("stop p2").changed());
    // Retaining a 3rd process triggers `prune_exited_vec` (cap 1), evicting `p1`.
    let p3 = prune_runner
        .run(
            bg_sleep(),
            ProcessRunnerContext::new(CancellationToken::new()),
        )
        .await
        .expect("p3");
    let id3 = p3.background_process_id().expect("id3").clone();
    assert!(!prune_ctl.list().iter().any(|item| item.id() == &id1));
    let evicted_res = evicted_waiter
        .await
        .expect("evicted join")
        .expect("read ok");
    assert_eq!(evicted_res.summary.state(), &BackgroundProcessState::Killed);
    assert!(evicted_res.stdout.eof && evicted_res.stderr.eof);
    assert!(
        evicted_res.waited_ms < 4000,
        "evicted waiter must not hang until timeout"
    );
    let _ = prune_ctl.stop(&id3);
}
