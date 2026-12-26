//! Bounded RAM head/tail capture, lazy `/tmp` log spilling with 2-file
//! rotation, and pure-memory UTF-8 safe incremental window reading.

use merry_runtime::{
    BackgroundProcessState, BackgroundProcessSummary, BackgroundReadQuery, BackgroundReadRange,
    BackgroundReadResult, BackgroundReadStream, BackgroundStreamWindow, CapturedProcessStream,
    ProcessOutputSink, ProcessRunnerError, ToolOutputStream, process_output_head_tail_split,
};
use std::{
    collections::VecDeque,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
};
use tempfile::TempDir;
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::Notify,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

pub(crate) const DEFAULT_INLINE_CAP_BYTES: usize = 64 * 1024;
pub(crate) const DEFAULT_TAIL_RAM_BYTES: usize = 64 * 1024;
pub(crate) const DEFAULT_LOG_ROTATE_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_EXITED_RETAINED: usize = 32;

/// Acquires a mutex guard, recovering the inner value if poisoned.
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Configurable bounds for RAM head/tail capture, log spilling, and retention.
#[derive(Debug, Clone)]
pub(crate) struct CaptureConfig {
    pub(crate) base_dir: PathBuf,
    pub(crate) inline_cap_bytes: usize,
    pub(crate) tail_ram_bytes: usize,
    pub(crate) log_rotate_bytes: u64,
    pub(crate) max_exited_retained: usize,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            base_dir: std::env::temp_dir(),
            inline_cap_bytes: DEFAULT_INLINE_CAP_BYTES,
            tail_ram_bytes: DEFAULT_TAIL_RAM_BYTES,
            log_rotate_bytes: DEFAULT_LOG_ROTATE_BYTES,
            max_exited_retained: DEFAULT_MAX_EXITED_RETAINED,
        }
    }
}

/// Lazily creates one session-scoped temp dir (`0o700` on Unix) for spilled logs.
#[derive(Debug)]
pub(crate) struct SessionLogDir {
    config: CaptureConfig,
    dir: Mutex<Option<TempDir>>,
    next_seq: AtomicU64,
}

impl SessionLogDir {
    pub(crate) fn new() -> Self {
        Self::with_config(CaptureConfig::default())
    }

    pub(crate) fn with_config(config: CaptureConfig) -> Self {
        Self {
            config,
            dir: Mutex::new(None),
            next_seq: AtomicU64::new(0),
        }
    }

    pub(crate) fn config(&self) -> &CaptureConfig {
        &self.config
    }

    pub(crate) fn next_prefix(&self, explicit_background: bool) -> String {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        if explicit_background {
            format!("bg-{seq}")
        } else {
            format!("p{seq}")
        }
    }

    pub(crate) fn allocate_path(&self, prefix: &str, stream: &str) -> io::Result<PathBuf> {
        let mut guard = lock_unpoisoned(&self.dir);
        let dir = match guard.as_ref() {
            Some(dir) => dir,
            None => guard.insert(
                tempfile::Builder::new()
                    .prefix("merry-logs-")
                    .tempdir_in(&self.config.base_dir)?,
            ),
        };
        Ok(dir.path().join(format!("{prefix}-{stream}.log")))
    }

    #[cfg(test)]
    pub(crate) fn dir_path(&self) -> Option<PathBuf> {
        lock_unpoisoned(&self.dir)
            .as_ref()
            .map(|d| d.path().to_path_buf())
    }
}

/// `JoinHandle` wrapper that aborts on drop unless already completed.
#[derive(Debug)]
pub(crate) struct AbortOnDropHandle<T> {
    handle: JoinHandle<T>,
    completed: bool,
}

impl<T> AbortOnDropHandle<T> {
    pub(crate) fn new(handle: JoinHandle<T>) -> Self {
        Self {
            handle,
            completed: false,
        }
    }

    /// Aborts and awaits the task; safe no-op if already completed via `poll`.
    pub(crate) async fn abort_and_wait(mut self) {
        if self.completed {
            return;
        }
        self.handle.abort();
        let _ = (&mut self.handle).await;
        self.completed = true;
    }
}

impl<T> Future for AbortOnDropHandle<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match Pin::new(&mut this.handle).poll(cx) {
            Poll::Ready(output) => {
                this.completed = true;
                Poll::Ready(output)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T> Drop for AbortOnDropHandle<T> {
    fn drop(&mut self) {
        if !self.completed {
            self.handle.abort();
        }
    }
}

#[derive(Debug, Default)]
struct CaptureState {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_written: u64,
    eof: bool,
    log_path: Option<PathBuf>,
    log_rotated: bool,
    log_write_failed: bool,
    host_truncated: bool,
}

impl CaptureState {
    fn push_bytes(&mut self, bytes: &[u8], inline_cap: usize, tail_cap: usize) {
        if bytes.is_empty() {
            return;
        }
        let mut overflow = bytes;
        if self.head.len() < inline_cap {
            let take = (inline_cap - self.head.len()).min(overflow.len());
            self.head.extend_from_slice(&overflow[..take]);
            overflow = &overflow[take..];
        }
        if !overflow.is_empty() && tail_cap > 0 {
            if overflow.len() >= tail_cap {
                self.tail.clear();
                self.tail.extend(&overflow[overflow.len() - tail_cap..]);
            } else {
                let excess = (self.tail.len() + overflow.len()).saturating_sub(tail_cap);
                if excess > 0 {
                    self.tail.drain(..excess);
                }
                self.tail.extend(overflow);
            }
        }
        self.total_written = self.total_written.saturating_add(bytes.len() as u64);
    }

    fn contiguous_tail_start(&self) -> u64 {
        let tail_start = self.total_written - self.tail.len() as u64;
        if tail_start <= self.head.len() as u64 {
            0
        } else {
            tail_start
        }
    }

    fn copy_range(&self, start: u64, end: u64) -> Vec<u8> {
        if start >= end {
            return Vec::new();
        }
        let (head_len, tail_start) = (
            self.head.len() as u64,
            self.total_written - self.tail.len() as u64,
        );
        let mut out = Vec::with_capacity((end - start) as usize);
        if start < head_len {
            out.extend_from_slice(&self.head[start as usize..end.min(head_len) as usize]);
        }
        if end > tail_start {
            let from_tail = start.max(tail_start);
            if from_tail < end {
                let (s, e) = (
                    (from_tail - tail_start) as usize,
                    (end - tail_start) as usize,
                );
                out.extend(self.tail.range(s..e).copied());
            }
        }
        out
    }
}

/// Pure-memory bounded head + rolling tail capture for one process stream.
#[derive(Debug)]
pub(crate) struct StreamCapture {
    inline_cap: usize,
    tail_cap: usize,
    state: Mutex<CaptureState>,
}

impl StreamCapture {
    pub(crate) fn new(inline_cap: usize, tail_cap: usize) -> Self {
        Self {
            inline_cap,
            tail_cap,
            state: Mutex::new(CaptureState::default()),
        }
    }

    pub(crate) fn push_ram(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            lock_unpoisoned(&self.state).push_bytes(bytes, self.inline_cap, self.tail_cap);
        }
    }

    pub(crate) fn commit_chunk(
        &self,
        bytes: &[u8],
        log_path: Option<PathBuf>,
        rotated: bool,
        write_failed: bool,
    ) {
        let mut state = lock_unpoisoned(&self.state);
        state.push_bytes(bytes, self.inline_cap, self.tail_cap);
        if write_failed {
            state.log_write_failed = true;
            state.log_path = None;
            state.log_rotated = false;
        } else {
            if state.log_path.is_none() {
                state.log_path = log_path;
            }
            state.log_rotated |= rotated;
        }
    }

    pub(crate) fn apply_final(&self, final_bytes: &[u8], host_truncated: bool) {
        let mut state = lock_unpoisoned(&self.state);
        if state.total_written == 0 {
            state.push_bytes(final_bytes, self.inline_cap, self.tail_cap);
        } else if !final_bytes.is_empty() {
            tracing::debug!(
                streamed_bytes = state.total_written,
                final_bytes = final_bytes.len(),
                "ignoring replacement final output after incremental bytes were already streamed"
            );
        }
        state.host_truncated |= host_truncated;
        state.eof = true;
    }

    pub(crate) fn mark_eof(&self) {
        lock_unpoisoned(&self.state).eof = true;
    }

    pub(crate) fn head_bytes(&self) -> Vec<u8> {
        lock_unpoisoned(&self.state).head.clone()
    }

    pub(crate) fn total_written(&self) -> u64 {
        lock_unpoisoned(&self.state).total_written
    }

    pub(crate) fn progress(&self) -> (u64, bool) {
        let state = lock_unpoisoned(&self.state);
        (state.total_written, state.eof)
    }

    #[cfg(test)]
    pub(crate) fn log_write_failed(&self) -> bool {
        lock_unpoisoned(&self.state).log_write_failed
    }

    /// Synchronous single-lock foreground/handoff snapshot clamped to `limit`.
    pub(crate) fn snapshot_captured(&self, limit: usize) -> CapturedProcessStream {
        let state = lock_unpoisoned(&self.state);
        let (total, contig) = (state.total_written, state.contiguous_tail_start());
        if total <= limit as u64 && contig == 0 {
            return CapturedProcessStream {
                head_data: state.copy_range(0, total),
                tail_data: None,
                total_bytes: total,
                truncated: state.host_truncated,
                omitted_range: None,
                log_path: state.log_path.clone(),
                log_rotated: state.log_rotated,
            };
        }
        let (head_lim, tail_lim) = process_output_head_tail_split(limit);
        let raw_head = head_lim.min(state.head.len());
        let trim = if (raw_head as u64) < total {
            incomplete_utf8_suffix_len(&state.head[..raw_head])
        } else {
            0
        };
        let head_len = raw_head - trim;
        let min_tail = contig.max(head_len as u64);
        let raw_tail_len =
            tail_lim.min(usize::try_from(total.saturating_sub(min_tail)).unwrap_or(usize::MAX));
        let tail_data = (raw_tail_len > 0)
            .then(|| {
                let tail_start = total - raw_tail_len as u64;
                let lb_start = tail_start.saturating_sub(3).max(contig);
                let lb = state.copy_range(lb_start, tail_start);
                let raw_tail = state.copy_range(tail_start, total);
                let skip = leading_split_utf8_skip(&lb, lb_start, &raw_tail, tail_start > 0);
                raw_tail[skip..].to_vec()
            })
            .filter(|v| !v.is_empty());
        let tail_len = tail_data.as_ref().map_or(0, Vec::len);
        CapturedProcessStream {
            head_data: state.head[..head_len].to_vec(),
            tail_data,
            total_bytes: total,
            truncated: true,
            omitted_range: Some((head_len as u64, total.saturating_sub(tail_len as u64))),
            log_path: state.log_path.clone(),
            log_rotated: state.log_rotated,
        }
    }

    fn available_for(&self, offset: Option<u64>) -> u64 {
        let state = lock_unpoisoned(&self.state);
        state
            .total_written
            .saturating_sub(offset.unwrap_or_else(|| state.contiguous_tail_start()))
    }

    fn read_window_single(
        &self,
        offset: Option<u64>,
        prefer_tail: bool,
        budget: usize,
    ) -> (BackgroundStreamWindow, bool) {
        let state = lock_unpoisoned(&self.state);
        let (total, eof) = (state.total_written, state.eof);
        let (head_len, contig) = (state.head.len() as u64, state.contiguous_tail_start());
        let mut window = BackgroundStreamWindow {
            start_offset: total,
            next_offset: total,
            total_bytes: total,
            log_path: state.log_path.clone(),
            log_rotated: state.log_rotated,
            eof,
            ..Default::default()
        };
        let is_tail =
            offset.is_none_or(|off| prefer_tail && off < total && total - off > budget as u64);
        let (start, raw_end, max_end, min_c, non_c) = if is_tail {
            let min_start = offset.map_or(contig, |off| off.max(contig));
            if total <= min_start {
                return (window, false);
            }
            let avail = usize::try_from(total - min_start).unwrap_or(usize::MAX);
            let start = total - budget.saturating_add(3).min(avail) as u64;
            (
                start,
                total,
                total,
                contig,
                offset.map_or(start > 0, |o| start > o),
            )
        } else {
            let off = offset.unwrap_or(0);
            if off >= total {
                return (window, false);
            }
            let (start, max_end, min_c) = if contig == 0 {
                (off, total, 0)
            } else if off < head_len {
                (off, head_len, 0)
            } else {
                (off.max(contig), total, contig)
            };
            let non_c = start > off;
            let cap = if non_c {
                budget.saturating_add(3)
            } else {
                budget
            };
            (
                start,
                max_end.min(start.saturating_add(cap as u64)),
                max_end,
                min_c,
                non_c,
            )
        };
        let lb_start = start.saturating_sub(3).max(min_c);
        let lb = if non_c {
            state.copy_range(lb_start, start)
        } else {
            Vec::new()
        };
        let raw = state.copy_range(start, raw_end);
        drop(state);

        let should_trim = if is_tail {
            !eof
        } else {
            raw_end < max_end || (raw_end == total && !eof)
        };
        let trim = if should_trim {
            incomplete_utf8_suffix_len(&raw)
        } else {
            0
        };
        let eff = &raw[..raw.len() - trim];
        let skip = leading_split_utf8_skip(&lb, lb_start, eff, non_c);
        let usable = &eff[skip..];
        let usable_start = start + skip as u64;
        let held = if is_tail {
            let (text, dropped, non_utf8) = decode_tail_capped(usable, budget);
            window.start_offset = usable_start + dropped as u64;
            window.next_offset = usable_start + usable.len() as u64;
            window.text = text;
            window.non_utf8 = non_utf8;
            usable.is_empty() && trim > 0 && !eof
        } else {
            let (text, consumed, non_utf8) = decode_forward_capped(usable, budget);
            window.start_offset = usable_start;
            window.next_offset = usable_start + consumed as u64;
            window.text = text;
            window.non_utf8 = non_utf8;
            consumed == 0 && !non_c && raw_end == total && !eof && trim > 0
        };
        window.skipped_bytes = offset.map_or(0, |off| window.start_offset.saturating_sub(off));
        (window, held)
    }
}

/// Exclusive single-writer log spiller owned solely by one `drain_capture` task.
#[derive(Default)]
struct SpillWriter {
    file: Option<File>,
    path: Option<PathBuf>,
    written_in_file: u64,
    rotated: bool,
    failed: bool,
}

impl SpillWriter {
    fn fail(&mut self, msg: &str, err: impl std::fmt::Display) {
        tracing::debug!(error = %err, "{msg}; continuing in RAM");
        self.file = None;
        self.failed = true;
    }

    async fn write_chunk(&mut self, chunk: &[u8], rotate_bytes: u64) {
        if self.failed || chunk.is_empty() {
            return;
        }
        let len = chunk.len() as u64;
        if self.written_in_file > 0
            && self.written_in_file.saturating_add(len) > rotate_bytes
            && let Some(path) = self.path.clone()
        {
            self.file = None;
            match async {
                tokio::fs::rename(&path, prev_log_path(&path)).await?;
                File::create(&path).await
            }
            .await
            {
                Ok(fresh) => {
                    self.file = Some(fresh);
                    self.written_in_file = 0;
                    self.rotated = true;
                }
                Err(err) => return self.fail("process output log rotation failed", err),
            }
        }
        if let Some(file) = self.file.as_mut() {
            if let Err(err) = file.write_all(chunk).await {
                return self.fail("process output log write failed", err);
            }
            // Await Tokio's pending blocking write into OS page cache before
            // advancing `total_written` or dropping/renaming on Windows.
            if let Err(err) = file.flush().await {
                return self.fail("process output log flush failed", err);
            }
            self.written_in_file = self.written_in_file.saturating_add(len);
        }
    }

    async fn write(
        &mut self,
        log_dir: &Arc<SessionLogDir>,
        prefix: &str,
        stream_name: &'static str,
        head: Option<&[u8]>,
        chunk: &[u8],
    ) {
        if self.failed {
            return;
        }
        let rotate_bytes = log_dir.config().log_rotate_bytes;
        if self.file.is_none() {
            let (dir, pfx) = (Arc::clone(log_dir), prefix.to_owned());
            let opened = async {
                let path =
                    tokio::task::spawn_blocking(move || dir.allocate_path(&pfx, stream_name))
                        .await
                        .map_err(io::Error::other)??;
                io::Result::Ok((path.clone(), File::create(&path).await?))
            }
            .await;
            match opened {
                Ok((path, file)) => {
                    (self.path, self.file, self.written_in_file) = (Some(path), Some(file), 0);
                }
                Err(err) => return self.fail("failed to open output log", err),
            }
            if let Some(head) = head {
                self.write_chunk(head, rotate_bytes).await;
            }
        }
        self.write_chunk(chunk, rotate_bytes).await;
    }
}

pub(crate) fn prev_log_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".prev");
    PathBuf::from(os)
}

/// Drains one child pipe into RAM `StreamCapture`, spilling lazily past `inline_cap_bytes`.
pub(crate) async fn drain_capture<R: AsyncRead + Unpin>(
    mut reader: R,
    capture: Arc<StreamCapture>,
    log_dir: Arc<SessionLogDir>,
    log_prefix: String,
    stream: ToolOutputStream,
    live_sink: Option<Arc<Mutex<Option<ProcessOutputSink>>>>,
    state_notify: Arc<Notify>,
) -> Result<(), ProcessRunnerError> {
    let inline_cap = log_dir.config().inline_cap_bytes as u64;
    let stream_name = match stream {
        ToolOutputStream::Stdout => "stdout",
        ToolOutputStream::Stderr => "stderr",
    };
    let (mut spill, mut written, mut scratch) = (SpillWriter::default(), 0_u64, [0_u8; 8192]);

    loop {
        let count = match reader.read(&mut scratch).await {
            Ok(count) => count,
            Err(source) => {
                capture.mark_eof();
                state_notify.notify_waiters();
                return Err(ProcessRunnerError::infrastructure(format!(
                    "failed to read process output: {source}"
                )));
            }
        };
        if count == 0 {
            capture.mark_eof();
            state_notify.notify_waiters();
            return Ok(());
        }
        let chunk = &scratch[..count];
        if let Some(sink) = live_sink.as_ref().and_then(|s| lock_unpoisoned(s).clone()) {
            sink.emit(stream, chunk);
        }
        let next_total = written.saturating_add(count as u64);
        if next_total <= inline_cap {
            capture.push_ram(chunk);
        } else {
            let head = (spill.file.is_none() && !spill.failed).then(|| capture.head_bytes());
            spill
                .write(&log_dir, &log_prefix, stream_name, head.as_deref(), chunk)
                .await;
            let active_path = (!spill.failed).then(|| spill.path.clone()).flatten();
            capture.commit_chunk(chunk, active_path, spill.rotated, spill.failed);
        }
        written = next_total;
        state_notify.notify_waiters();
    }
}

/// Async bounded window read with wait, exit wait, burst coalescing, and anti-busy-spin.
pub(crate) async fn execute_read_window(
    stdout: &Arc<StreamCapture>,
    stderr: &Arc<StreamCapture>,
    state_notify: &Arc<Notify>,
    snapshot_summary: impl Fn() -> BackgroundProcessSummary,
    query: BackgroundReadQuery,
    cancel: CancellationToken,
) -> BackgroundReadResult {
    let started = tokio::time::Instant::now();
    let (want_out, want_err) = (
        query.stream != BackgroundReadStream::Stderr,
        query.stream != BackgroundReadStream::Stdout,
    );
    let (out_req, err_req, prefer_tail) = match query.range {
        BackgroundReadRange::Tail => (None, None, false),
        BackgroundReadRange::FromOffsets {
            stdout_offset,
            stderr_offset,
            prefer_tail_on_overflow,
        } => (
            Some(stdout_offset),
            Some(stderr_offset),
            prefer_tail_on_overflow,
        ),
    };
    let read_both = || {
        let (out_b, err_b) = match query.stream {
            BackgroundReadStream::Stdout => (query.max_bytes, 0),
            BackgroundReadStream::Stderr => (0, query.max_bytes),
            BackgroundReadStream::Both => split_dual_budget(
                query.max_bytes,
                stdout.available_for(out_req),
                stderr.available_for(err_req),
            ),
        };
        (
            if want_out {
                stdout.read_window_single(out_req, prefer_tail, out_b)
            } else {
                (BackgroundStreamWindow::default(), false)
            },
            if want_err {
                stderr.read_window_single(err_req, prefer_tail, err_b)
            } else {
                (BackgroundStreamWindow::default(), false)
            },
        )
    };
    let terminal_eof = |state: &BackgroundProcessState, out_eof, err_eof| {
        !matches!(state, BackgroundProcessState::Running { .. })
            && (!want_out || out_eof)
            && (!want_err || err_eof)
    };
    let fills_budget = |base_out: u64, base_err: u64| {
        let out = if want_out {
            stdout.available_for(Some(base_out))
        } else {
            0
        };
        let err = if want_err {
            stderr.available_for(Some(base_err))
        } else {
            0
        };
        out.saturating_add(err) >= query.max_bytes as u64
    };

    if query.wait_timeout.is_zero() || cancel.is_cancelled() {
        let ((out, _), (err, _)) = read_both();
        return BackgroundReadResult {
            summary: snapshot_summary(),
            stdout: out,
            stderr: err,
            waited_ms: 0,
        };
    }

    let deadline = started + query.wait_timeout;
    let (base_out, base_err) = (
        out_req.unwrap_or_else(|| stdout.total_written()),
        err_req.unwrap_or_else(|| stderr.total_written()),
    );
    let (mut wait_out, mut wait_err) = (base_out, base_err);
    let (mut pending_out, mut pending_err, mut should_coalesce) = (false, false, false);

    loop {
        let notified = state_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let ((out_total, out_eof), (err_total, err_eof)) = (stdout.progress(), stderr.progress());
        if terminal_eof(snapshot_summary().state(), out_eof, err_eof)
            || cancel.is_cancelled()
            || tokio::time::Instant::now() >= deadline
        {
            break;
        }
        if !query.wait_for_exit {
            let out_ready = want_out && (out_total > wait_out || (pending_out && out_eof));
            let err_ready = want_err && (err_total > wait_err || (pending_err && err_eof));
            if out_ready || err_ready {
                let (out_r, err_r) = read_both();
                let (out_p, out_h) =
                    stream_progress(want_out, out_ready, &out_r, out_req, wait_out);
                let (err_p, err_h) =
                    stream_progress(want_err, err_ready, &err_r, err_req, wait_err);
                if out_p || err_p {
                    should_coalesce =
                        !query.coalesce_window.is_zero() && !fills_budget(base_out, base_err);
                    break;
                }
                if out_h {
                    (wait_out, pending_out) = (out_r.0.total_bytes, true);
                }
                if err_h {
                    (wait_err, pending_err) = (err_r.0.total_bytes, true);
                }
                continue;
            }
        }
        if !await_step(notified, &cancel, deadline).await {
            break;
        }
    }

    if should_coalesce && !cancel.is_cancelled() {
        let coalesce_deadline = (tokio::time::Instant::now() + query.coalesce_window).min(deadline);
        loop {
            let notified = state_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let ((_, out_eof), (_, err_eof)) = (stdout.progress(), stderr.progress());
            if terminal_eof(snapshot_summary().state(), out_eof, err_eof)
                || cancel.is_cancelled()
                || tokio::time::Instant::now() >= coalesce_deadline
                || fills_budget(base_out, base_err)
                || !await_step(notified, &cancel, coalesce_deadline).await
            {
                break;
            }
        }
    }

    let ((out, _), (err, _)) = read_both();
    BackgroundReadResult {
        summary: snapshot_summary(),
        stdout: out,
        stderr: err,
        waited_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}

fn stream_progress(
    want: bool,
    ready: bool,
    (win, held): &(BackgroundStreamWindow, bool),
    req: Option<u64>,
    wait_after: u64,
) -> (bool, bool) {
    if !want {
        return (false, false);
    }
    let is_held = *held
        || (req.is_none()
            && ready
            && !win.eof
            && win.total_bytes > wait_after
            && win.next_offset <= wait_after);
    let progressed = !is_held
        && req.map_or(ready, |off| {
            win.next_offset > off || (ready && win.total_bytes > off)
        });
    (progressed, is_held)
}

async fn await_step(
    notified: Pin<&mut tokio::sync::futures::Notified<'_>>,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> bool {
    tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        () = tokio::time::sleep_until(deadline) => false,
        () = notified => true,
    }
}

fn split_dual_budget(budget: usize, stdout_avail: u64, stderr_avail: u64) -> (usize, usize) {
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

fn leading_split_utf8_skip(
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

fn decode_forward_capped(effective: &[u8], budget: usize) -> (String, usize, bool) {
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

fn decode_tail_capped(usable: &[u8], budget: usize) -> (String, usize, bool) {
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
