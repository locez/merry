use crate::process_runner::{
    capture::StreamCapture,
    capture_decode::{snap_head_to_newline, snap_tail_to_newline},
};

#[test]
fn snapshot_aligns_head_and_tail_on_newlines_and_counts_omitted_lines() {
    let cap = StreamCapture::new(64 * 1024, 64 * 1024);
    let mut payload = String::new();
    for i in 0..40 {
        payload.push_str(&format!("line-{i:02}\n")); // 8 bytes per line, 320 bytes total
    }
    cap.push_ram(payload.as_bytes());

    // limit = 90 -> head_lim = 30 (splits line-03 mid-line), tail_lim = 60 (splits line-32 mid-line).
    let snap = cap.snapshot_captured(90);
    assert!(snap.truncated);
    assert_eq!(snap.total_bytes, 320);

    // Head snaps back from 30 -> 24 ("line-00\nline-01\nline-02\n", >= 30/2).
    assert_eq!(snap.head_data, b"line-00\nline-01\nline-02\n");
    // Tail snaps forward past partial "ne-32\n" (6 bytes <= 60/2), keeping 7 full lines (33..40).
    let expected_tail: String = (33..40).map(|i| format!("line-{i:02}\n")).collect();
    assert_eq!(snap.tail_data.as_deref(), Some(expected_tail.as_bytes()));
    assert_eq!(snap.omitted_range, Some((24, 264)));
    assert_eq!(snap.omitted_lines, Some(30)); // lines 03..33 -> 30 lines
    assert!(snap.head_data.len() + snap.tail_data.as_ref().unwrap().len() <= 90);
}

#[test]
fn snapshot_preserves_tail_when_already_starting_on_line_boundary() {
    let cap = StreamCapture::new(1024, 1024);
    let payload: String = (0..20).map(|i| format!("row-{i:02}!\n")).collect(); // 8 bytes * 20 = 160
    cap.push_ram(payload.as_bytes());

    // limit = 72 -> head_lim = 24 (exact 3 lines), tail_lim = 48 (exact 6 lines starting right after '\n').
    let snap = cap.snapshot_captured(72);
    assert_eq!(snap.head_data, b"row-00!\nrow-01!\nrow-02!\n");
    let expected_tail: String = (14..20).map(|i| format!("row-{i:02}!\n")).collect();
    assert_eq!(
        snap.tail_data.as_deref(),
        Some(expected_tail.as_bytes()),
        "tail already starting right after '\\n' must not drop its first complete line"
    );
    assert_eq!(snap.omitted_range, Some((24, 112)));
    assert_eq!(snap.omitted_lines, Some(11)); // rows 03..14 -> 11 lines
}

#[test]
fn snapshot_falls_back_cleanly_on_single_line_and_overlong_line_output() {
    // 1. Newline-free minified output keeps full budget and reports omitted_lines = None.
    let single = StreamCapture::new(1024, 1024);
    single.push_ram(&[b'x'; 200]);
    let snap = single.snapshot_captured(60);
    assert_eq!(snap.head_data.len(), 20);
    assert_eq!(snap.tail_data.as_ref().map(Vec::len), Some(40));
    assert_eq!(snap.omitted_range, Some((20, 160)));
    assert_eq!(snap.omitted_lines, None);

    // 2. Threshold guard: newline before half of head / past half of tail is not snapped.
    assert_eq!(snap_head_to_newline(b"ab\n0123456789"), 13); // 3 < 6 -> keep all
    assert_eq!(snap_head_to_newline(b"012345\n7890"), 7); // 7 >= 5 -> snap
    assert_eq!(snap_tail_to_newline(b"0123456789\nab"), 0); // 11 > 6 -> keep all
    assert_eq!(snap_tail_to_newline(b"0123\n56789012"), 5); // 5 <= 6 -> snap
    assert_eq!(snap_tail_to_newline(b"\n"), 0); // never empties 1-byte tail
}

#[test]
fn snapshot_counts_omitted_lines_accurately_across_evicted_gap_and_multibyte_utf8() {
    // Small head/tail caps force an evicted middle gap (`contig > 0`) while streaming UTF-8 lines.
    let cap = StreamCapture::new(64, 64);
    for i in 0..100 {
        let line = format!("行{i:03}-数据\n"); // 3 + 3 + 1 + 6 + 1 = 14 bytes/line
        for chunk in line.as_bytes().chunks(5) {
            cap.push_ram(chunk);
        }
    }
    let snap = cap.snapshot_captured(96);
    assert!(snap.truncated);
    assert_eq!(snap.total_bytes, 1400);
    let head = std::str::from_utf8(&snap.head_data).expect("head must be valid UTF-8");
    let tail =
        std::str::from_utf8(snap.tail_data.as_deref().unwrap()).expect("tail must be valid UTF-8");
    assert!(head.ends_with('\n'), "head snapped to newline: {head:?}");
    assert!(
        tail.starts_with("行"),
        "tail snapped cleanly to line start: {tail:?}"
    );
    let kept_lines = head.matches('\n').count() + tail.matches('\n').count();
    assert_eq!(snap.omitted_lines, Some((100 - kept_lines) as u64));
    let (start, end) = snap.omitted_range.expect("omitted range");
    assert_eq!(start, snap.head_data.len() as u64);
    assert_eq!(1400 - end, snap.tail_data.as_ref().unwrap().len() as u64);
}
