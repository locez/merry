//! Pure UTF-8 boundary decoding, dual-stream budget splitting, and
//! newline-aligned head/tail snapshot helpers for process stream capture.

/// Splits a shared byte budget across `stdout` and `stderr`, guaranteeing a
/// stderr floor when both streams contend for space.
pub(crate) fn split_dual_budget(
    budget: usize,
    stdout_avail: u64,
    stderr_avail: u64,
) -> (usize, usize) {
    let out = usize::try_from(stdout_avail)
        .unwrap_or(usize::MAX)
        .min(budget);
    let err = usize::try_from(stderr_avail)
        .unwrap_or(usize::MAX)
        .min(budget);
    if out + err <= budget {
        return match (out, err) {
            (_, 0) => (budget, 0),
            (0, _) => (0, budget),
            _ => {
                let out_b = out + (budget - out - err) / 2;
                (out_b, budget - out_b)
            }
        };
    }
    let floor = (budget / 3).max(4096_usize.min(budget / 2));
    if err < floor {
        (budget - err, err)
    } else if out < budget - floor {
        (out, budget - out)
    } else {
        (budget - floor, floor)
    }
}

/// Counts `b'\n'` line terminators in `bytes`.
pub(crate) fn count_newlines(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&b| b == b'\n').count() as u64
}

/// Snaps a UTF-8-trimmed head slice backward to the last `\n` (inclusive),
/// keeping at least half of `head` so single-line or very-long-line output
/// never collapses to an empty prefix.
pub(crate) fn snap_head_to_newline(head: &[u8]) -> usize {
    match head.iter().rposition(|&b| b == b'\n') {
        Some(pos) if pos + 1 >= head.len() / 2 => pos + 1,
        _ => head.len(),
    }
}

/// Returns the leading byte count to skip so a UTF-8-aligned tail slice starts
/// immediately after its first `\n`, provided skipping discards at most half
/// of `tail`. Callers skip this when the byte immediately preceding `tail` was
/// already `\n` (or at byte 0).
pub(crate) fn snap_tail_to_newline(tail: &[u8]) -> usize {
    match tail.iter().position(|&b| b == b'\n') {
        Some(pos) if pos < tail.len() / 2 => pos + 1,
        _ => 0,
    }
}

/// Scans ONLY the last `1..=3` bytes of `raw` for an incomplete trailing UTF-8 sequence.
pub(crate) fn incomplete_utf8_suffix_len(raw: &[u8]) -> usize {
    for back in 1..=raw.len().min(3) {
        if matches!(
            std::str::from_utf8(&raw[raw.len() - back..]),
            Err(error) if error.valid_up_to() == 0 && error.error_len().is_none()
        ) {
            return back;
        }
    }
    0
}

pub(crate) fn leading_split_utf8_skip(
    lookbehind: &[u8],
    lookbehind_start: u64,
    slice: &[u8],
    non_contiguous: bool,
) -> usize {
    if !non_contiguous || slice.is_empty() {
        return 0;
    }
    let lb_len = lookbehind.len().min(3);
    let tail_len = slice.len().min(3);
    if lb_len > 0 {
        let mut buf = [0u8; 6];
        buf[..lb_len].copy_from_slice(&lookbehind[lookbehind.len() - lb_len..]);
        buf[lb_len..lb_len + tail_len].copy_from_slice(&slice[..tail_len]);
        let combined = &buf[..lb_len + tail_len];
        let mut pos = 0;
        for chunk in combined.utf8_chunks() {
            let valid = chunk.valid();
            if pos < lb_len && pos + valid.len() > lb_len {
                for (idx, ch) in valid.char_indices() {
                    let end = pos + idx + ch.len_utf8();
                    if pos + idx < lb_len && end > lb_len {
                        return end - lb_len;
                    }
                }
            }
            pos += valid.len() + chunk.invalid().len();
        }
        let inc = incomplete_utf8_suffix_len(combined);
        if slice.len() < 3 && inc > 0 && combined.len() - inc < lb_len {
            return tail_len;
        }
    }
    if lb_len < 3 && lookbehind_start > 0 && lookbehind.iter().all(|&b| (b & 0xC0) == 0x80) {
        return slice
            .iter()
            .take(3 - lb_len)
            .take_while(|&&b| (b & 0xC0) == 0x80)
            .count();
    }
    0
}

pub(crate) fn decode_forward_capped(effective: &[u8], budget: usize) -> (String, usize, bool) {
    let (mut text, mut consumed, mut non_utf8) = (String::new(), 0_usize, false);
    for chunk in effective.utf8_chunks() {
        let valid = chunk.valid();
        if !valid.is_empty() {
            let rem = budget.saturating_sub(text.len());
            if valid.len() <= rem {
                text.push_str(valid);
                consumed += valid.len();
            } else {
                let take = valid.floor_char_boundary(rem);
                text.push_str(&valid[..take]);
                consumed += take;
                break;
            }
        }
        let invalid = chunk.invalid();
        if !invalid.is_empty() {
            if text.len() + '\u{FFFD}'.len_utf8() > budget {
                break;
            }
            text.push('\u{FFFD}');
            consumed += invalid.len();
            non_utf8 = true;
        }
    }
    (text, consumed, non_utf8)
}

pub(crate) fn decode_tail_capped(usable: &[u8], budget: usize) -> (String, usize, bool) {
    let rep = '\u{FFFD}'.len_utf8();
    let total_dec: usize = usable
        .utf8_chunks()
        .map(|c| c.valid().len() + if c.invalid().is_empty() { 0 } else { rep })
        .sum();
    let (mut drop_dec, mut dropped_raw, mut non_utf8) =
        (total_dec.saturating_sub(budget), 0_usize, false);
    let mut text = String::with_capacity(total_dec.min(budget));
    for chunk in usable.utf8_chunks() {
        let valid = chunk.valid();
        if !valid.is_empty() {
            if drop_dec >= valid.len() {
                drop_dec -= valid.len();
                dropped_raw += valid.len();
            } else if drop_dec > 0 {
                let cut = valid.ceil_char_boundary(drop_dec);
                dropped_raw += cut;
                drop_dec = 0;
                text.push_str(&valid[cut..]);
            } else {
                text.push_str(valid);
            }
        }
        let invalid = chunk.invalid();
        if !invalid.is_empty() {
            if drop_dec > 0 {
                drop_dec = drop_dec.saturating_sub(rep);
                dropped_raw += invalid.len();
            } else {
                text.push('\u{FFFD}');
                non_utf8 = true;
            }
        }
    }
    (text, dropped_raw, non_utf8)
}
