use std::io::BufRead;

use crate::errors::{
    BlockingToolError, DomainError, ERROR_FILE_TOO_LARGE, ERROR_NOT_UTF8, ERROR_READ_FAILED,
};

pub(super) const MAX_SKIP_SCAN_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReadLineOutcome {
    Eof,
    Complete(String),
    Truncated {
        prefix: String,
        total_line_bytes: usize,
    },
}

pub(super) fn fill_buf_checked<'a>(
    reader: &'a mut impl BufRead,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<&'a [u8], BlockingToolError> {
    if is_cancelled() {
        return Err(BlockingToolError::Cancelled);
    }
    let available = reader
        .fill_buf()
        .map_err(|_| DomainError::new(ERROR_READ_FAILED, "could not read workspace file"))?;
    (!is_cancelled())
        .then_some(available)
        .ok_or(BlockingToolError::Cancelled)
}

/// Skips `lines_to_skip` newline-terminated lines without allocating or decoding UTF-8.
pub(super) fn skip_lines(
    reader: &mut impl BufRead,
    mut lines_to_skip: usize,
    max_skip_bytes: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<usize, BlockingToolError> {
    let mut scanned = 0usize;
    while lines_to_skip > 0 {
        let available = fill_buf_checked(reader, is_cancelled)?;
        if available.is_empty() {
            break;
        }
        let limit = available.len().min(max_skip_bytes.saturating_sub(scanned));
        let (consumed, found) = match available[..limit].iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None if limit < available.len() => {
                return Err(DomainError::new(
                    ERROR_FILE_TOO_LARGE,
                    "workspace read range exceeds the maximum scan limit",
                )
                .into());
            }
            None => (limit, false),
        };
        reader.consume(consumed);
        scanned += consumed;
        lines_to_skip -= usize::from(found);
    }
    Ok(scanned)
}

/// Reads one UTF-8 line, capping buffered allocation at `max_line_bytes`.
pub(super) fn read_line_bounded(
    reader: &mut impl BufRead,
    max_line_bytes: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ReadLineOutcome, BlockingToolError> {
    let mut bytes = Vec::new();
    loop {
        let available = fill_buf_checked(reader, is_cancelled)?;
        if available.is_empty() {
            break;
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let count = newline.map_or(available.len(), |pos| pos + 1);
        let room = max_line_bytes.saturating_sub(bytes.len());
        if count <= room {
            bytes.extend_from_slice(&available[..count]);
            reader.consume(count);
            if newline.is_some() {
                break;
            }
            continue;
        }
        bytes.extend_from_slice(&available[..room]);
        let mut total = bytes.len().saturating_add(count - room);
        let prefix = decode_utf8(bytes, true)?;
        reader.consume(count);
        if newline.is_none() {
            let cap = MAX_SKIP_SCAN_BYTES.saturating_sub(total);
            total = total.saturating_add(skip_lines(reader, 1, cap, is_cancelled)?);
        }
        return Ok(ReadLineOutcome::Truncated {
            prefix,
            total_line_bytes: total,
        });
    }
    if bytes.is_empty() {
        return Ok(ReadLineOutcome::Eof);
    }
    decode_utf8(bytes, false).map(ReadLineOutcome::Complete)
}

fn decode_utf8(mut bytes: Vec<u8>, trim_tail: bool) -> Result<String, BlockingToolError> {
    let err_utf8 = || DomainError::new(ERROR_NOT_UTF8, "workspace file is not valid UTF-8").into();
    if trim_tail && let Err(err) = std::str::from_utf8(&bytes) {
        if err.error_len().is_some() {
            return Err(err_utf8());
        }
        bytes.truncate(err.valid_up_to());
    }
    String::from_utf8(bytes).map_err(|_| err_utf8())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        io::{self, BufReader, Read},
    };

    struct EndlessLine<'a> {
        bytes_read: &'a Cell<usize>,
        cancelled: &'a Cell<bool>,
        cancel_after: Option<usize>,
    }

    impl Read for EndlessLine<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            buffer.fill(b'a');
            let total = self.bytes_read.get() + buffer.len();
            self.bytes_read.set(total);
            if self.cancel_after.is_some_and(|limit| total >= limit) {
                self.cancelled.set(true);
            }
            Ok(buffer.len())
        }
    }

    #[test]
    fn oversized_line_caps_prefix_memory_and_trims_partial_utf8() {
        let (bytes_read, cancelled) = (Cell::new(0), Cell::new(false));
        let source = EndlessLine {
            bytes_read: &bytes_read,
            cancelled: &cancelled,
            cancel_after: None,
        };
        let mut reader = BufReader::with_capacity(16, source.take(1024));
        assert_eq!(
            read_line_bounded(&mut reader, 32, &|| false).expect("truncates"),
            ReadLineOutcome::Truncated {
                prefix: "a".repeat(32),
                total_line_bytes: 1024
            }
        );
        assert_eq!(bytes_read.get(), 1024);

        let mut utf8 = BufReader::with_capacity(2, "a你好\nnext\n".as_bytes());
        assert_eq!(
            read_line_bounded(&mut utf8, 3, &|| false).expect("trims utf8"),
            ReadLineOutcome::Truncated {
                prefix: "a".into(),
                total_line_bytes: 8
            }
        );
        assert_eq!(
            read_line_bounded(&mut utf8, 16, &|| false).expect("next"),
            ReadLineOutcome::Complete("next\n".into())
        );
        let err = read_line_bounded(
            &mut BufReader::new(&[0xff, 0xfe, b'a', b'\n'][..]),
            2,
            &|| false,
        )
        .expect_err("invalid utf8");
        assert!(matches!(err, BlockingToolError::Domain(e) if e.code == ERROR_NOT_UTF8));
    }

    #[test]
    fn cancellation_stops_bounded_read_drain_and_skip_before_next_chunk() {
        for (max_line, cancel_after) in [(32, 4), (4, 8), (4, 12)] {
            let (bytes_read, cancelled) = (Cell::new(0), Cell::new(false));
            let src = EndlessLine {
                bytes_read: &bytes_read,
                cancelled: &cancelled,
                cancel_after: Some(cancel_after),
            };
            let mut reader = BufReader::with_capacity(4, src.take(33));
            let err =
                read_line_bounded(&mut reader, max_line, &|| cancelled.get()).expect_err("cancel");
            assert!(matches!(err, BlockingToolError::Cancelled));
            assert_eq!(bytes_read.get(), cancel_after);
        }
        let (bytes_read, cancelled) = (Cell::new(0), Cell::new(false));
        let src = EndlessLine {
            bytes_read: &bytes_read,
            cancelled: &cancelled,
            cancel_after: Some(4),
        };
        let mut reader = BufReader::with_capacity(4, src.take(33));
        assert!(matches!(
            skip_lines(&mut reader, 1, 32, &|| cancelled.get()),
            Err(BlockingToolError::Cancelled)
        ));
        assert_eq!(bytes_read.get(), 4);
    }

    #[test]
    fn skip_lines_raw_scan_cap_and_chunked_utf8_lines_work() {
        let mut raw = BufReader::with_capacity(3, &b"\xff\xfe\ntwo\nthree\n"[..]);
        assert_eq!(skip_lines(&mut raw, 2, 16, &|| false).expect("skip"), 7);
        assert_eq!(
            read_line_bounded(&mut raw, 16, &|| false).expect("third"),
            ReadLineOutcome::Complete("three\n".into())
        );

        let err = skip_lines(
            &mut BufReader::with_capacity(4, &b"abcdef\n"[..]),
            1,
            5,
            &|| false,
        )
        .expect_err("cap");
        assert!(matches!(err, BlockingToolError::Domain(e) if e.code == ERROR_FILE_TOO_LARGE));

        let mut reader = BufReader::with_capacity(2, "你好\nlast".as_bytes());
        assert_eq!(
            read_line_bounded(&mut reader, 16, &|| false).expect("utf8"),
            ReadLineOutcome::Complete("你好\n".into())
        );
        assert_eq!(
            read_line_bounded(&mut reader, 9, &|| false).expect("last"),
            ReadLineOutcome::Complete("last".into())
        );
        assert_eq!(
            read_line_bounded(&mut reader, 5, &|| false).expect("EOF"),
            ReadLineOutcome::Eof
        );
    }
}
