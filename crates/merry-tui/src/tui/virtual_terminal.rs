//! Transport-independent virtual terminal driver for embedded TUI hosts.
//!
//! Provides an in-process ANSI/VT byte-stream terminal transport that never
//! toggles process-global raw mode, never reads process environment variables,
//! and never accesses stdio file descriptors (`0`/`1`/`2`). Multiple virtual
//! terminal sessions can run concurrently inside the same process.

use crate::{
    program_status::ProgramStatusTracker,
    tui::{
        terminal::{
            ColorSupport, TerminalBackend, TerminalEvent, draw_synchronized,
            write_virtual_enter_sequences, write_virtual_leave_sequences,
        },
        vt_input::VtInputParser,
    },
};
use ratatui::{Frame, Terminal, layout::Size};
use std::{
    collections::VecDeque,
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use thiserror::Error;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const DEFAULT_INPUT_CHANNEL_CAPACITY: usize = 256;

/// Idle wait duration before a standalone `ESC` byte (`0x1b`) is flushed as
/// [`crossterm::event::KeyCode::Esc`].
pub(crate) const ESCAPE_FLUSH_TIMEOUT: Duration = Duration::from_millis(30);

/// Error returned when delivering raw input bytes to a virtual terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum VirtualInputError {
    /// The virtual terminal session has shut down or been dropped.
    #[error("virtual terminal session is closed")]
    Closed,
    /// The bounded input queue is currently full; the host may retry or drop.
    #[error("virtual terminal input queue is full")]
    QueueFull,
}

/// Thread-safe packed `(cols, rows)` terminal dimension store shared between
/// [`VirtualTerminalHandle`] and [`TerminalBackend`].
#[derive(Debug, Clone)]
pub struct VirtualSize {
    packed: Arc<AtomicU32>,
}

impl VirtualSize {
    /// Creates a new size store with dimensions clamped to at least `1x1`.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            packed: Arc::new(AtomicU32::new(Self::pack(cols, rows))),
        }
    }

    /// Reads the current virtual terminal dimensions.
    #[must_use]
    pub fn get(&self) -> Size {
        let value = self.packed.load(Ordering::Acquire);
        Size::new((value >> 16) as u16, (value & 0xffff) as u16)
    }

    /// Updates the stored dimensions and returns `true` if the clamped size changed.
    #[must_use]
    pub fn set(&self, cols: u16, rows: u16) -> bool {
        let next = Self::pack(cols, rows);
        self.packed.swap(next, Ordering::AcqRel) != next
    }

    fn pack(cols: u16, rows: u16) -> u32 {
        let cols = cols.max(1);
        let rows = rows.max(1);
        (u32::from(cols) << 16) | u32::from(rows)
    }
}

/// Host output destination receiving flushed ANSI/VT byte chunks from a
/// virtual terminal session.
#[derive(Clone)]
pub struct VirtualOutputSink {
    callback: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
}

impl VirtualOutputSink {
    /// Creates an output sink backed by a synchronous host callback.
    ///
    /// The callback is invoked synchronously on `Write::flush`, so hosts
    /// should keep it non-blocking (for example feeding a VT parser or pushing
    /// into a lock-free buffer).
    #[must_use]
    pub fn from_callback(callback: impl Fn(Vec<u8>) + Send + Sync + 'static) -> Self {
        Self {
            callback: Arc::new(callback),
        }
    }

    fn emit(&self, chunk: Vec<u8>) {
        if !chunk.is_empty() {
            (self.callback)(chunk);
        }
    }
}

/// Buffered [`Write`] adapter that delivers flushed ANSI chunks to a
/// [`VirtualOutputSink`].
pub(crate) struct VirtualTerminalWriter {
    sink: VirtualOutputSink,
    buffer: Vec<u8>,
}

impl VirtualTerminalWriter {
    fn new(sink: VirtualOutputSink) -> Self {
        Self {
            sink,
            buffer: Vec::with_capacity(4096),
        }
    }
}

impl Write for VirtualTerminalWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            let chunk = std::mem::take(&mut self.buffer);
            self.sink.emit(chunk);
        }
        Ok(())
    }
}

impl Drop for VirtualTerminalWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// Configuration for entering a virtual terminal session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualTerminalConfig {
    cols: u16,
    rows: u16,
    color_support: ColorSupport,
    mouse_capture: bool,
    kitty_keyboard: bool,
    emit_program_status: bool,
    input_channel_capacity: usize,
}

impl VirtualTerminalConfig {
    /// Creates a default virtual terminal configuration for `(cols, rows)` with
    /// TrueColor, mouse capture, Kitty keyboard protocol, and OSC 7501 status enabled.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: cols.max(1),
            rows: rows.max(1),
            color_support: ColorSupport::TrueColor,
            mouse_capture: true,
            kitty_keyboard: true,
            emit_program_status: true,
            input_channel_capacity: DEFAULT_INPUT_CHANNEL_CAPACITY,
        }
    }

    /// Overrides the terminal color depth.
    #[must_use]
    pub fn with_color_support(mut self, color_support: ColorSupport) -> Self {
        self.color_support = color_support;
        self
    }

    /// Overrides whether mouse capture sequences are emitted on enter/drop.
    #[must_use]
    pub fn with_mouse_capture(mut self, enabled: bool) -> Self {
        self.mouse_capture = enabled;
        self
    }

    /// Overrides whether Kitty keyboard enhancement sequences are emitted.
    #[must_use]
    pub fn with_kitty_keyboard(mut self, enabled: bool) -> Self {
        self.kitty_keyboard = enabled;
        self
    }

    /// Overrides whether OSC 7501 Program Status Protocol reports are emitted.
    #[must_use]
    pub fn with_program_status(mut self, enabled: bool) -> Self {
        self.emit_program_status = enabled;
        self
    }

    /// Overrides the bounded capacity of the host-to-TUI input byte channel.
    #[must_use]
    pub fn with_input_channel_capacity(mut self, capacity: usize) -> Self {
        self.input_channel_capacity = capacity.max(1);
        self
    }

    /// Returns whether OSC 7501 program status reporting is enabled.
    #[must_use]
    pub const fn emit_program_status(&self) -> bool {
        self.emit_program_status
    }
}

/// Host-side control handle for feeding input, resizes, and graceful shutdown
/// into an active virtual terminal session.
///
/// All methods are non-blocking and safe to call from host UI threads.
#[derive(Clone)]
pub struct VirtualTerminalHandle {
    size: VirtualSize,
    input_tx: mpsc::Sender<Vec<u8>>,
    resize_tx: watch::Sender<()>,
    shutdown: CancellationToken,
}

impl VirtualTerminalHandle {
    /// Enqueues raw VT/ANSI input bytes without blocking.
    pub fn send_input(&self, bytes: impl Into<Vec<u8>>) -> Result<(), VirtualInputError> {
        if self.shutdown.is_cancelled() {
            return Err(VirtualInputError::Closed);
        }
        let payload = bytes.into();
        if payload.is_empty() {
            return Ok(());
        }
        self.input_tx.try_send(payload).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => VirtualInputError::QueueFull,
            mpsc::error::TrySendError::Closed(_) => VirtualInputError::Closed,
        })
    }

    /// Updates the virtual terminal dimensions and notifies the TUI event loop.
    ///
    /// Non-blocking and infallible; consecutive resizes coalesce to the latest
    /// dimensions even when the input byte queue is full.
    pub fn resize(&self, cols: u16, rows: u16) {
        if self.size.set(cols, rows) {
            self.resize_tx.send_replace(());
        }
    }

    /// Requests graceful teardown of the virtual terminal session.
    ///
    /// Non-blocking, infallible, and idempotent; unblocks any pending
    /// `TerminalSession::next_event()` immediately.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Returns the latest virtual terminal dimensions.
    #[must_use]
    pub fn size(&self) -> Size {
        self.size.get()
    }

    /// Returns `true` if [`Self::shutdown`] has been requested.
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.is_cancelled()
    }
}

/// Transport state backing an embedded virtual [`crate::tui::terminal::TerminalSession`].
pub(crate) struct VirtualTerminalTransport {
    terminal: Terminal<TerminalBackend<VirtualTerminalWriter>>,
    input_rx: mpsc::Receiver<Vec<u8>>,
    resize_rx: watch::Receiver<()>,
    shutdown: CancellationToken,
    parser: VtInputParser,
    queued_events: VecDeque<TerminalEvent>,
    escape_deadline: Option<Instant>,
    mouse_capture: bool,
    kitty_keyboard: bool,
    input_closed: bool,
    resize_closed: bool,
}

impl VirtualTerminalTransport {
    /// Initializes a virtual terminal transport and returns its host handle.
    pub(crate) fn enter(
        config: VirtualTerminalConfig,
        output: VirtualOutputSink,
    ) -> io::Result<(Self, VirtualTerminalHandle)> {
        let size = VirtualSize::new(config.cols, config.rows);
        let writer = VirtualTerminalWriter::new(output);
        let backend = TerminalBackend::new_virtual(writer, config.color_support, size.clone());
        let mut terminal = Terminal::new(backend)?;
        write_virtual_enter_sequences(
            terminal.backend_mut(),
            config.mouse_capture,
            config.kitty_keyboard,
        )?;

        let (input_tx, input_rx) = mpsc::channel(config.input_channel_capacity.max(1));
        let (resize_tx, resize_rx) = watch::channel(());
        let shutdown = CancellationToken::new();

        let handle = VirtualTerminalHandle {
            size,
            input_tx,
            resize_tx,
            shutdown: shutdown.clone(),
        };
        let transport = Self {
            terminal,
            input_rx,
            resize_rx,
            shutdown,
            parser: VtInputParser::new(),
            queued_events: VecDeque::new(),
            escape_deadline: None,
            mouse_capture: config.mouse_capture,
            kitty_keyboard: config.kitty_keyboard,
            input_closed: false,
            resize_closed: false,
        };
        Ok((transport, handle))
    }

    pub(crate) async fn next_event(&mut self) -> io::Result<Option<TerminalEvent>> {
        loop {
            if self.shutdown.is_cancelled() {
                return Ok(None);
            }
            if let Some(event) = self.queued_events.pop_front() {
                return Ok(Some(event));
            }
            if self.input_closed {
                return Ok(None);
            }

            let escape_sleep = self.escape_deadline;
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {
                    return Ok(None);
                }
                maybe_bytes = self.input_rx.recv(), if !self.input_closed => {
                    match maybe_bytes {
                        Some(bytes) => {
                            self.feed_bytes(&bytes);
                        }
                        None => {
                            self.input_closed = true;
                            self.flush_escape();
                            if let Some(event) = self.queued_events.pop_front() {
                                return Ok(Some(event));
                            }
                            return Ok(None);
                        }
                    }
                }
                changed = self.resize_rx.changed(), if !self.resize_closed => {
                    match changed {
                        Ok(()) => {
                            let _ = self.resize_rx.borrow_and_update();
                            return Ok(Some(TerminalEvent::Resize));
                        }
                        Err(_) => {
                            self.resize_closed = true;
                        }
                    }
                }
                _ = async {
                    if let Some(deadline) = escape_sleep {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if escape_sleep.is_some() => {
                    self.flush_escape();
                }
            }
        }
    }

    pub(crate) fn drain_queued_events(
        &mut self,
        max_events: usize,
    ) -> io::Result<Vec<TerminalEvent>> {
        if self.shutdown.is_cancelled() || max_events == 0 {
            return Ok(Vec::new());
        }
        let mut drained = Vec::new();
        while drained.len() < max_events {
            if let Some(event) = self.queued_events.pop_front() {
                drained.push(event);
                continue;
            }
            if !self.input_closed {
                match self.input_rx.try_recv() {
                    Ok(bytes) => {
                        self.feed_bytes(&bytes);
                        continue;
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        self.input_closed = true;
                        self.flush_escape();
                        if !self.queued_events.is_empty() {
                            continue;
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {}
                }
            }
            if !self.resize_closed {
                match self.resize_rx.has_changed() {
                    Ok(true) => {
                        let _ = self.resize_rx.borrow_and_update();
                        drained.push(TerminalEvent::Resize);
                        continue;
                    }
                    Ok(false) => {}
                    Err(_) => {
                        self.resize_closed = true;
                    }
                }
            }
            break;
        }
        Ok(drained)
    }

    pub(crate) fn draw(&mut self, draw: impl FnOnce(&mut Frame<'_>)) -> io::Result<()> {
        draw_synchronized(&mut self.terminal, draw)
    }

    pub(crate) fn size(&self) -> io::Result<Size> {
        self.terminal.size()
    }

    pub(crate) fn backend_mut(&mut self) -> &mut TerminalBackend<VirtualTerminalWriter> {
        self.terminal.backend_mut()
    }

    pub(crate) fn cleanup(&mut self, program_status: &mut ProgramStatusTracker) {
        program_status.clear(self.terminal.backend_mut());
        write_virtual_leave_sequences(
            self.terminal.backend_mut(),
            self.mouse_capture,
            self.kitty_keyboard,
        );
    }

    fn feed_bytes(&mut self, bytes: &[u8]) {
        self.parser.feed(bytes, &mut self.queued_events);
        self.refresh_escape_deadline();
    }

    fn flush_escape(&mut self) {
        self.parser.flush_pending_escape(&mut self.queued_events);
        self.escape_deadline = None;
    }

    /// Arms or refreshes the idle escape deadline after new input bytes arrive.
    ///
    /// Always resets the deadline on new input so a chunk that completes one
    /// escape sequence and immediately begins another gets a full timeout window.
    fn refresh_escape_deadline(&mut self) {
        if self.parser.has_pending_escape() {
            self.escape_deadline = Some(Instant::now() + ESCAPE_FLUSH_TIMEOUT);
        } else {
            self.escape_deadline = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        program_status::ProgramStatusReport,
        tui::{
            terminal::{ColorSupport, TerminalEvent, TerminalSession},
            text_interaction::MouseInput,
        },
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{
        layout::Position,
        style::{Color, Style},
        widgets::Paragraph,
    };
    use std::sync::Mutex;
    use tokio::sync::Notify;

    #[derive(Clone, Default)]
    struct OutputCapture {
        bytes: Arc<Mutex<Vec<u8>>>,
        flushed: Arc<Notify>,
    }

    impl OutputCapture {
        fn sink(&self) -> VirtualOutputSink {
            let bytes = Arc::clone(&self.bytes);
            let flushed = Arc::clone(&self.flushed);
            VirtualOutputSink::from_callback(move |chunk| {
                bytes
                    .lock()
                    .expect("capture lock")
                    .extend_from_slice(&chunk);
                flushed.notify_one();
            })
        }

        fn take_utf8(&self) -> String {
            let mut guard = self.bytes.lock().expect("capture lock");
            let taken = std::mem::take(&mut *guard);
            String::from_utf8(taken).expect("terminal ANSI output must be UTF-8")
        }

        async fn wait_until_contains(&self, needle: &str) {
            loop {
                let notified = self.flushed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if String::from_utf8_lossy(&self.bytes.lock().expect("capture lock"))
                    .contains(needle)
                {
                    return;
                }
                notified.await;
            }
        }
    }

    #[tokio::test]
    async fn virtual_terminal_emits_lifecycle_frames_tracks_resize_and_cleans_up_on_drop() {
        let capture = OutputCapture::default();
        let (mut session, handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), capture.sink())
                .expect("virtual terminal should enter");

        let enter_bytes = capture.take_utf8();
        assert!(
            enter_bytes.contains("\x1b[?1049h"),
            "expected EnterAlternateScreen, got {enter_bytes:?}"
        );
        assert!(
            enter_bytes.contains("\x1b[?2004h"),
            "expected EnableBracketedPaste, got {enter_bytes:?}"
        );
        assert!(
            enter_bytes.contains("\x1b[?25l"),
            "expected Hide cursor, got {enter_bytes:?}"
        );
        assert!(
            enter_bytes.contains("\x1b[?1000h"),
            "expected EnableMouseCapture, got {enter_bytes:?}"
        );
        assert_eq!(session.size().expect("initial size"), Size::new(80, 24));
        assert_eq!(handle.size(), Size::new(80, 24));

        session
            .draw(|frame| {
                frame.render_widget(Paragraph::new("merry-virtual"), frame.area());
            })
            .expect("initial draw");
        let frame_bytes = capture.take_utf8();
        assert!(frame_bytes.starts_with("\x1b[?2026h"));
        assert!(frame_bytes.ends_with("\x1b[?2026l"));
        assert!(
            frame_bytes.contains("merry-virtual"),
            "expected rendered text in frame output, got {frame_bytes:?}"
        );

        session.copy_text("hello").expect("osc52 copy");
        let copy_bytes = capture.take_utf8();
        assert!(
            copy_bytes.contains("\x1b]52;c;aGVsbG8="),
            "expected OSC 52 clipboard sequence, got {copy_bytes:?}"
        );

        handle.resize(120, 40);
        assert_eq!(session.size().expect("resized size"), Size::new(120, 40));
        assert_eq!(
            session.next_event().await.expect("resize event"),
            Some(TerminalEvent::Resize)
        );
        session
            .draw(|frame| {
                assert_eq!(frame.area(), ratatui::layout::Rect::new(0, 0, 120, 40));
                frame.render_widget(Paragraph::new("resized-pane"), frame.area());
            })
            .expect("resized draw");
        assert!(capture.take_utf8().contains("resized-pane"));

        session.report_program_status(ProgramStatusReport::working());
        let status_bytes = capture.take_utf8();
        assert_eq!(status_bytes, "\x1b]7501;state=working:app=merry\x1b\\");

        drop(session);
        let leave_bytes = capture.take_utf8();
        assert!(
            leave_bytes.contains("\x1b]7501;state=clear\x1b\\"),
            "expected OSC 7501 state=clear on drop, got {leave_bytes:?}"
        );
        assert!(
            leave_bytes.contains("\x1b[?1049l"),
            "expected LeaveAlternateScreen on drop, got {leave_bytes:?}"
        );
        assert!(
            leave_bytes.contains("\x1b[?25h"),
            "expected Show cursor on drop, got {leave_bytes:?}"
        );
        assert!(
            leave_bytes.contains("\x1b[?2004l"),
            "expected DisableBracketedPaste on drop, got {leave_bytes:?}"
        );
    }

    #[tokio::test]
    async fn terminal_session_preserves_osc7577_on_drop_and_clears_only_explicitly() {
        use crate::coding::TuiFlagOverrides;
        use crate::program_resume::{ProgramResumeReport, ProgramResumeTracker};
        use std::ffi::OsStr;
        use std::path::Path;

        let capture = OutputCapture::default();
        let (mut session, _handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), capture.sink())
                .expect("virtual terminal should enter");
        session.set_program_resume_for_test(ProgramResumeTracker::from_vars(
            Some("xterm-ghostty"),
            Some(OsStr::new("tok-drop-test")),
        ));
        let _ = capture.take_utf8();

        session.report_program_resume(ProgramResumeReport::for_tui_new(
            TuiFlagOverrides::default(),
            Path::new("/repo"),
        ));
        let resume_bytes = capture.take_utf8();
        assert!(
            resume_bytes.starts_with("\x1b]7577;pid=") && resume_bytes.ends_with("\x1b\\"),
            "expected signed OSC 7577 resume sequence, got {resume_bytes:?}"
        );

        // Involuntary drop (e.g., disconnect/SIGTERM) must NOT clear OSC 7577.
        drop(session);
        let drop_bytes = capture.take_utf8();
        assert!(
            !drop_bytes.contains("\x1b]7577;"),
            "drop must preserve OSC 7577 resume record, got {drop_bytes:?}"
        );

        // Explicit voluntary clear DOES emit clear=1.
        let capture2 = OutputCapture::default();
        let (mut session2, _handle2) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), capture2.sink())
                .expect("virtual terminal should enter");
        session2.set_program_resume_for_test(ProgramResumeTracker::from_vars(
            Some("xterm-ghostty"),
            Some(OsStr::new("tok-clear-test")),
        ));
        let _ = capture2.take_utf8();
        session2.report_program_resume(ProgramResumeReport::for_tui_new(
            TuiFlagOverrides::default(),
            Path::new("/repo"),
        ));
        let _ = capture2.take_utf8();
        session2.clear_program_resume();
        let clear_bytes = capture2.take_utf8();
        assert!(
            clear_bytes.starts_with("\x1b]7577;pid=")
                && clear_bytes.contains(":clear=1:mac=")
                && clear_bytes.ends_with("\x1b\\"),
            "expected signed OSC 7577 clear sequence, got {clear_bytes:?}"
        );
    }

    #[tokio::test]
    async fn virtual_terminal_delivers_vt_input_events_and_drains_queued_batches() {
        let capture = OutputCapture::default();
        let (mut session, handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), capture.sink())
                .expect("virtual terminal should enter");

        // Split a 3-byte UTF-8 character across two send_input calls, followed by
        // Shift+Enter (CSI-u), SGR mouse wheel, and bracketed paste.
        handle.send_input(vec![0xe4, 0xbd]).expect("chunk 1");
        handle
            .send_input(b"\xa0\x1b[13;2u\x1b[<64;6;8M\x1b[200~a\r\nb\x1b[201~".to_vec())
            .expect("chunk 2");

        let first = session
            .next_event()
            .await
            .expect("first event")
            .expect("some event");
        let rest = session.drain_queued_events(16).expect("drain queued");
        let mut all = vec![first];
        all.extend(rest);

        assert_eq!(
            all,
            vec![
                TerminalEvent::Key(KeyEvent::new(KeyCode::Char('你'), KeyModifiers::NONE)),
                TerminalEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
                TerminalEvent::MouseScrollUp(Position::new(5, 7)),
                TerminalEvent::Paste("a\nb".to_owned()),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn virtual_terminal_flushes_lone_escape_after_timeout_and_refreshes_on_new_escape() {
        let capture = OutputCapture::default();
        let (mut session, handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), capture.sink())
                .expect("virtual terminal should enter");

        handle.send_input(b"\x1b".to_vec()).expect("send bare esc");
        let event = session.next_event().await.expect("esc event");
        assert_eq!(
            event,
            Some(TerminalEvent::Key(KeyEvent::new(
                KeyCode::Esc,
                KeyModifiers::NONE
            )))
        );

        // Start a split escape sequence, finish it + start a second escape near
        // the end of the first window, then finish the second escape past the
        // original deadline: the refreshed deadline must not prematurely flush Esc.
        let sender = handle.clone();
        let driver = tokio::spawn(async move {
            sender.send_input(b"\x1b".to_vec()).expect("esc 1");
            tokio::time::sleep(Duration::from_millis(25)).await;
            sender
                .send_input(b"[A\x1b".to_vec())
                .expect("complete Up + start esc 2");
            tokio::time::sleep(Duration::from_millis(20)).await;
            sender
                .send_input(b"[B".to_vec())
                .expect("complete Down within refreshed timeout");
        });

        assert_eq!(
            session.next_event().await.expect("first arrow"),
            Some(TerminalEvent::Key(KeyEvent::new(
                KeyCode::Up,
                KeyModifiers::NONE
            )))
        );
        assert_eq!(
            session.next_event().await.expect("second arrow"),
            Some(TerminalEvent::Key(KeyEvent::new(
                KeyCode::Down,
                KeyModifiers::NONE
            )))
        );
        driver.await.expect("driver join");
    }

    #[tokio::test]
    async fn virtual_terminal_config_disables_optional_mouse_kitty_and_osc7501_sequences() {
        let capture = OutputCapture::default();
        let config = VirtualTerminalConfig::new(80, 24)
            .with_mouse_capture(false)
            .with_kitty_keyboard(false)
            .with_program_status(false);
        let (mut session, _handle) =
            TerminalSession::enter_virtual(config, capture.sink()).expect("enter virtual");

        let enter_bytes = capture.take_utf8();
        assert!(enter_bytes.contains("\x1b[?1049h"));
        assert!(!enter_bytes.contains("\x1b[?1000h"));
        assert!(!enter_bytes.contains("\x1b[>1u"));

        session.report_program_status(ProgramStatusReport::working());
        assert!(
            capture.take_utf8().is_empty(),
            "disabled OSC 7501 must not emit status sequences"
        );

        drop(session);
        let leave_bytes = capture.take_utf8();
        assert!(leave_bytes.contains("\x1b[?1049l"));
        assert!(!leave_bytes.contains("\x1b[?1000l"));
        assert!(!leave_bytes.contains("\x1b[<u"));
        assert!(!leave_bytes.contains("7501;"));
    }

    #[tokio::test]
    async fn virtual_terminal_shutdown_unblocks_waiting_reader_and_is_idempotent() {
        let capture = OutputCapture::default();
        let (mut session, handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), capture.sink())
                .expect("virtual terminal should enter");

        let reader = tokio::spawn(async move { session.next_event().await });
        tokio::task::yield_now().await;

        assert!(!handle.is_shutdown());
        handle.shutdown();
        handle.shutdown();
        assert!(handle.is_shutdown());

        assert_eq!(
            handle.send_input(b"x".to_vec()),
            Err(VirtualInputError::Closed)
        );
        let result = reader.await.expect("reader join").expect("reader ok");
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn virtual_terminal_resize_and_shutdown_never_block_when_input_queue_is_full() {
        let capture = OutputCapture::default();
        let config = VirtualTerminalConfig::new(80, 24).with_input_channel_capacity(2);
        let (mut session, handle) =
            TerminalSession::enter_virtual(config, capture.sink()).expect("enter");

        handle.send_input(b"a".to_vec()).expect("slot 1");
        handle.send_input(b"b".to_vec()).expect("slot 2");
        assert_eq!(
            handle.send_input(b"c".to_vec()),
            Err(VirtualInputError::QueueFull)
        );

        handle.resize(100, 30);
        assert_eq!(session.size().expect("resized"), Size::new(100, 30));

        handle.shutdown();
        assert_eq!(session.next_event().await.expect("shutdown"), None);
    }

    #[tokio::test]
    async fn two_virtual_terminals_run_independently_in_the_same_process() {
        let capture_a = OutputCapture::default();
        let capture_b = OutputCapture::default();
        let (mut session_a, handle_a) = TerminalSession::enter_virtual(
            VirtualTerminalConfig::new(60, 20).with_color_support(ColorSupport::Ansi256),
            capture_a.sink(),
        )
        .expect("session a");
        let (mut session_b, handle_b) = TerminalSession::enter_virtual(
            VirtualTerminalConfig::new(100, 35).with_color_support(ColorSupport::TrueColor),
            capture_b.sink(),
        )
        .expect("session b");
        let _ = capture_a.take_utf8();
        let _ = capture_b.take_utf8();

        let style = Style::default().fg(Color::Rgb(255, 122, 200));
        session_a
            .draw(|frame| {
                frame.render_widget(Paragraph::new("pane-a").style(style), frame.area());
            })
            .expect("draw a");
        session_b
            .draw(|frame| {
                frame.render_widget(Paragraph::new("pane-b").style(style), frame.area());
            })
            .expect("draw b");

        let out_a = capture_a.take_utf8();
        let out_b = capture_b.take_utf8();
        assert!(out_a.contains("pane-a") && !out_a.contains("pane-b"));
        assert!(!out_a.contains("38;2;") && out_a.contains("38;5;"));
        assert!(out_b.contains("pane-b") && !out_b.contains("pane-a"));
        assert!(out_b.contains("38;2;255;122;200"));

        handle_a.send_input(b"\x1b[<0;3;4M".to_vec()).expect("in a");
        handle_b.send_input(b"q".to_vec()).expect("in b");
        assert_eq!(
            session_a.next_event().await.expect("ev a"),
            Some(TerminalEvent::Mouse(MouseInput::Down(Position::new(2, 3))))
        );
        assert_eq!(
            session_b.next_event().await.expect("ev b"),
            Some(TerminalEvent::Key(KeyEvent::new(
                KeyCode::Char('q'),
                KeyModifiers::NONE
            )))
        );
    }

    #[tokio::test]
    async fn virtual_terminal_drives_tui_dialog_loop_via_vt_bytes_and_clean_shutdown() {
        use crate::{
            tui::{theme::TuiTheme, trust_dialog},
            workspace_trust::PromptedChoice,
        };
        use std::path::Path;

        // Interactive VT keystroke path: Up arrow selects Read-write, Enter confirms.
        let capture = OutputCapture::default();
        let (mut session, handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), capture.sink())
                .expect("enter virtual");
        handle
            .send_input(b"\x1b[A\r".to_vec())
            .expect("send Up + Enter");
        let choice = trust_dialog::ask(&mut session, Path::new("/work/repo"), &TuiTheme::default())
            .await
            .expect("dialog ask");
        assert_eq!(
            choice,
            PromptedChoice::Open {
                writable: true,
                remember: false,
            }
        );
        let rendered = capture.take_utf8();
        assert!(rendered.contains("Trust"));

        // Host shutdown path: wait for initial frame render, then unblock dialog cleanly as Exit.
        let capture_shutdown = OutputCapture::default();
        let (mut session_shutdown, handle_shutdown) = TerminalSession::enter_virtual(
            VirtualTerminalConfig::new(80, 24),
            capture_shutdown.sink(),
        )
        .expect("enter virtual for shutdown");
        let _ = capture_shutdown.take_utf8();
        let wait_capture = capture_shutdown.clone();
        let task = tokio::spawn(async move {
            trust_dialog::ask(
                &mut session_shutdown,
                Path::new("/work/repo"),
                &TuiTheme::default(),
            )
            .await
        });
        wait_capture.wait_until_contains("Trust").await;
        handle_shutdown.shutdown();
        let shutdown_choice = task.await.expect("join").expect("dialog exit");
        assert_eq!(shutdown_choice, PromptedChoice::Exit);
    }
}
