use crate::{
    program_resume::{ProgramResumeReport, ProgramResumeTracker},
    program_status::{ProgramStatusReport, ProgramStatusTracker},
    tui::{
        copy_controls::MAX_CLIPBOARD_BYTES,
        paste_burst::PasteBurstBuffer,
        text_interaction::MouseInput,
        theme::quantize_for_256,
        virtual_terminal::{
            VirtualOutputSink, VirtualSize, VirtualTerminalConfig, VirtualTerminalHandle,
            VirtualTerminalTransport,
        },
    },
};
use crossterm::{
    Command,
    cursor::{Hide, SetCursorStyle, Show},
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyEvent, KeyEventKind, KeyboardEnhancementFlags, MouseButton,
        MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        disable_raw_mode, enable_raw_mode,
    },
};
use futures_util::StreamExt;
use ratatui::{
    Frame, Terminal,
    backend::{Backend, ClearType, CrosstermBackend, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
};
use std::{
    io::{self, Stdout, Write, stdout},
    time::Duration,
};

/// Color depth supported by the attached terminal emulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSupport {
    /// Terminal supports 24-bit RGB SGR sequences (`38;2;r;g;b` / `48;2;r;g;b`).
    TrueColor,
    /// Terminal supports at most 256-color indexed SGR sequences (`38;5;n` / `48;5;n`).
    Ansi256,
}

impl ColorSupport {
    /// Detects terminal color capability from the current process environment.
    pub(crate) fn detect_from_env() -> Self {
        Self::from_env_vars(
            std::env::var("COLORTERM").ok().as_deref(),
            std::env::var("TERM_PROGRAM").ok().as_deref(),
            std::env::var("TERM").ok().as_deref(),
            std::env::var("KITTY_WINDOW_ID").ok().as_deref(),
            std::env::var("WT_SESSION").ok().as_deref(),
        )
    }

    /// Resolves terminal color support from explicit environment values.
    ///
    /// Checks explicit truecolor markers (`COLORTERM=truecolor|24bit`) first so
    /// newer terminals (including Apple Terminal on macOS Tahoe) keep 24-bit
    /// color, while older Apple Terminal (`TERM_PROGRAM=Apple_Terminal` without
    /// `COLORTERM`) and other 256-color terminals safely quantize RGB cells.
    pub(crate) fn from_env_vars(
        colorterm: Option<&str>,
        term_program: Option<&str>,
        term: Option<&str>,
        kitty_window_id: Option<&str>,
        wt_session: Option<&str>,
    ) -> Self {
        if let Some(colorterm) = colorterm {
            let lower = colorterm.to_ascii_lowercase();
            if lower.contains("truecolor") || lower.contains("24bit") {
                return Self::TrueColor;
            }
        }
        if kitty_window_id.is_some_and(|value| !value.is_empty())
            || wt_session.is_some_and(|value| !value.is_empty())
        {
            return Self::TrueColor;
        }
        if let Some(program) = term_program {
            let lower = program.to_ascii_lowercase();
            if lower == "apple_terminal" {
                return Self::Ansi256;
            }
            if matches!(
                lower.as_str(),
                "iterm.app"
                    | "ghostty"
                    | "wezterm"
                    | "hyper"
                    | "vscode"
                    | "warpterminal"
                    | "rio"
                    | "tabby"
                    | "contour"
                    | "zed"
            ) {
                return Self::TrueColor;
            }
        }
        if let Some(term) = term {
            let lower = term.to_ascii_lowercase();
            if lower.contains("direct")
                || lower.contains("truecolor")
                || lower.contains("24bit")
                || lower.contains("kitty")
                || lower.contains("ghostty")
                || lower.contains("wezterm")
                || lower.contains("alacritty")
            {
                return Self::TrueColor;
            }
        }
        Self::Ansi256
    }
}

enum TerminalSizeSource {
    System,
    Virtual { size: VirtualSize, cursor: Position },
}

/// Staged writer backing [`TerminalBackend`], routing writes either directly to
/// `output` or into an in-memory synchronized-update buffer with static dispatch
/// and split-borrow compatibility alongside `quantized_scratch`.
struct FrameWriter<W: Write> {
    output: W,
    staging: Vec<u8>,
    /// `Some(prefix_len)` while a synchronized frame is actively staged.
    sync_prefix_len: Option<usize>,
}

impl<W: Write> FrameWriter<W> {
    fn new(output: W) -> Self {
        Self {
            output,
            staging: Vec::new(),
            sync_prefix_len: None,
        }
    }

    fn begin_sync_frame(&mut self, clear_screen: bool) {
        self.staging.clear();
        let _ = queue!(&mut self.staging, BeginSynchronizedUpdate);
        let prefix_len = self.staging.len();
        if clear_screen {
            let _ = queue!(
                &mut self.staging,
                crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
            );
        }
        self.sync_prefix_len = Some(prefix_len);
    }

    fn finish_sync_frame(&mut self) -> io::Result<()> {
        let Some(prefix_len) = self.sync_prefix_len.take() else {
            return Ok(());
        };
        if self.staging.len() <= prefix_len {
            self.staging.clear();
            return Ok(());
        }
        let result = queue!(&mut self.staging, EndSynchronizedUpdate)
            .and_then(|()| self.output.write_all(&self.staging))
            .and_then(|()| self.output.flush());
        self.staging.clear();
        result
    }

    fn abort_sync_frame(&mut self) {
        self.sync_prefix_len = None;
        self.staging.clear();
    }
}

impl<W: Write> Write for FrameWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.sync_prefix_len.is_some() {
            self.staging.extend_from_slice(buf);
            Ok(buf.len())
        } else {
            self.output.write(buf)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.sync_prefix_len.is_some() {
            Ok(())
        } else {
            self.output.flush()
        }
    }
}

/// Ratatui backend wrapper around [`CrosstermBackend`] that quantizes 24-bit
/// `Color::Rgb` cells to xterm-256 palette indices when the terminal does not
/// advertise TrueColor support, buffers synchronized frames into a single atomic
/// write, suppresses redundant cursor visibility/position churn, and supports
/// virtual dimensions without querying process stdio file descriptors.
pub(crate) struct TerminalBackend<W: Write> {
    writer: FrameWriter<W>,
    color_support: ColorSupport,
    size_source: TerminalSizeSource,
    quantized_scratch: Vec<(u16, u16, Cell)>,
    cursor_visible: Option<bool>,
    last_cursor_pos: Option<Position>,
    /// Set after a failed synchronized commit so the next frame clears stale
    /// terminal cells before redrawing the full viewport.
    needs_full_redraw: bool,
}

impl<W: Write> TerminalBackend<W> {
    fn new_with_size_source(
        output: W,
        color_support: ColorSupport,
        size_source: TerminalSizeSource,
    ) -> Self {
        Self {
            writer: FrameWriter::new(output),
            color_support,
            size_source,
            quantized_scratch: Vec::new(),
            cursor_visible: None,
            last_cursor_pos: None,
            needs_full_redraw: false,
        }
    }

    pub(crate) fn new(output: W, color_support: ColorSupport) -> Self {
        Self::new_with_size_source(output, color_support, TerminalSizeSource::System)
    }

    pub(crate) fn new_virtual(output: W, color_support: ColorSupport, size: VirtualSize) -> Self {
        Self::new_with_size_source(
            output,
            color_support,
            TerminalSizeSource::Virtual {
                size,
                cursor: Position::ORIGIN,
            },
        )
    }

    fn begin_synchronized_frame(&mut self) {
        let clear_screen = self.needs_full_redraw;
        if clear_screen {
            self.invalidate_cursor_cache();
        }
        self.writer.begin_sync_frame(clear_screen);
    }

    fn invalidate_cursor_cache(&mut self) {
        self.cursor_visible = None;
        self.last_cursor_pos = None;
    }

    fn finish_synchronized_frame(&mut self) -> io::Result<()> {
        let result = self.writer.finish_sync_frame();
        if result.is_ok() {
            self.needs_full_redraw = false;
        } else {
            self.invalidate_cursor_cache();
            self.needs_full_redraw = true;
        }
        result
    }

    fn abort_synchronized_frame(&mut self) {
        self.writer.abort_sync_frame();
        self.invalidate_cursor_cache();
    }
}

impl<W: Write> Write for TerminalBackend<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl<W: Write> Backend for TerminalBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        match self.color_support {
            ColorSupport::TrueColor => {
                let mut content = content.peekable();
                if content.peek().is_none() {
                    return Ok(());
                }
                self.last_cursor_pos = None;
                CrosstermBackend::new(&mut self.writer).draw(content)
            }
            ColorSupport::Ansi256 => {
                self.quantized_scratch.clear();
                self.quantized_scratch.extend(content.map(|(x, y, cell)| {
                    let mut quantized = cell.clone();
                    quantized.fg = quantize_for_256(quantized.fg);
                    quantized.bg = quantize_for_256(quantized.bg);
                    (x, y, quantized)
                }));
                if self.quantized_scratch.is_empty() {
                    return Ok(());
                }
                self.last_cursor_pos = None;
                let result = CrosstermBackend::new(&mut self.writer).draw(
                    self.quantized_scratch
                        .iter()
                        .map(|(x, y, cell)| (*x, *y, cell)),
                );
                self.quantized_scratch.clear();
                result
            }
        }
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.last_cursor_pos = None;
        CrosstermBackend::new(&mut self.writer).append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        if self.cursor_visible == Some(false) {
            return Ok(());
        }
        CrosstermBackend::new(&mut self.writer).hide_cursor()?;
        self.cursor_visible = Some(false);
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        if self.cursor_visible == Some(true) {
            return Ok(());
        }
        CrosstermBackend::new(&mut self.writer).show_cursor()?;
        self.cursor_visible = Some(true);
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        match &self.size_source {
            TerminalSizeSource::System => CrosstermBackend::new(io::sink()).get_cursor_position(),
            TerminalSizeSource::Virtual { cursor, .. } => Ok(*cursor),
        }
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let position = position.into();
        if let TerminalSizeSource::Virtual { cursor, .. } = &mut self.size_source {
            *cursor = position;
        }
        if self.last_cursor_pos == Some(position) {
            return Ok(());
        }
        CrosstermBackend::new(&mut self.writer).set_cursor_position(position)?;
        self.last_cursor_pos = Some(position);
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        if clear_type == ClearType::All {
            self.invalidate_cursor_cache();
        } else {
            self.last_cursor_pos = None;
        }
        CrosstermBackend::new(&mut self.writer).clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        match &self.size_source {
            TerminalSizeSource::System => CrosstermBackend::new(io::sink()).size(),
            TerminalSizeSource::Virtual { size, .. } => Ok(size.get()),
        }
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        match &self.size_source {
            TerminalSizeSource::System => CrosstermBackend::new(io::sink()).window_size(),
            TerminalSizeSource::Virtual { size, .. } => Ok(WindowSize {
                columns_rows: size.get(),
                pixels: Size::new(0, 0),
            }),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Write::flush(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalEvent {
    Key(KeyEvent),
    Mouse(MouseInput),
    MouseScrollUp(Position),
    MouseScrollDown(Position),
    Paste(String),
    Resize,
}

struct StdioTerminal {
    terminal: Terminal<TerminalBackend<Stdout>>,
    events: EventStream,
    paste_burst: PasteBurstBuffer,
}

enum TerminalTransport {
    Stdio(Box<StdioTerminal>),
    Virtual(Box<VirtualTerminalTransport>),
}

pub struct TerminalSession {
    transport: TerminalTransport,
    program_status: ProgramStatusTracker,
    program_resume: ProgramResumeTracker,
}

impl TerminalSession {
    /// Enters an interactive TUI terminal session on process stdio (raw mode + alt screen).
    pub fn enter() -> io::Result<Self> {
        enable_raw_mode()?;

        let mut stdout = stdout();
        if let Err(err) = write_enter_sequences(&mut stdout, true, true) {
            restore_terminal();
            return Err(err);
        }

        let backend = TerminalBackend::new(stdout, ColorSupport::detect_from_env());
        let terminal = match Terminal::new(backend) {
            Ok(terminal) => terminal,
            Err(err) => {
                restore_terminal();
                return Err(err);
            }
        };

        Ok(Self {
            transport: TerminalTransport::Stdio(Box::new(StdioTerminal {
                terminal,
                events: EventStream::new(),
                paste_burst: PasteBurstBuffer::for_stdio(),
            })),
            program_status: ProgramStatusTracker::for_tui_from_env(),
            program_resume: ProgramResumeTracker::for_tui_from_env(),
        })
    }

    /// Enters a virtual terminal session backed by an in-process ANSI/VT byte
    /// stream without touching raw mode or stdio file descriptors.
    pub fn enter_virtual(
        config: VirtualTerminalConfig,
        output: VirtualOutputSink,
    ) -> io::Result<(Self, VirtualTerminalHandle)> {
        let emit_program_status = config.emit_program_status();
        let (virtual_transport, handle) = VirtualTerminalTransport::enter(config, output)?;
        Ok((
            Self {
                transport: TerminalTransport::Virtual(Box::new(virtual_transport)),
                program_status: ProgramStatusTracker::new(emit_program_status),
                program_resume: ProgramResumeTracker::disabled(),
            },
            handle,
        ))
    }

    pub(crate) async fn next_event(&mut self) -> io::Result<Option<TerminalEvent>> {
        match &mut self.transport {
            TerminalTransport::Stdio(stdio) => {
                let mut mapped_stream =
                    (&mut stdio.events).map(|item| item.map(map_crossterm_event));
                stdio.paste_burst.next_event(&mut mapped_stream).await
            }
            TerminalTransport::Virtual(virtual_terminal) => virtual_terminal.next_event().await,
        }
    }

    /// Drains already-queued terminal events without awaiting I/O and without
    /// polling [`EventStream`] with a noop waker.
    ///
    /// Note: `crossterm::event::EventStream::poll_next` stores the first
    /// `cx.waker()` when `stream_wake_task_executed` transitions from `false` to
    /// `true`. Polling `EventStream` with `now_or_never()` registers a noop
    /// waker that silently swallows the wake for the real Tokio task, freezing
    /// the UI permanently on the next event. Calling `crossterm::event::poll(0)`
    /// together with `read()` directly reads the shared internal reader without
    /// touching `EventStream`'s wake task state.
    pub(crate) fn drain_queued_events(
        &mut self,
        max_events: usize,
    ) -> io::Result<Vec<TerminalEvent>> {
        match &mut self.transport {
            TerminalTransport::Stdio(stdio) => stdio
                .paste_burst
                .drain_queued(max_events, poll_next_crossterm_event),
            TerminalTransport::Virtual(virtual_terminal) => {
                virtual_terminal.drain_queued_events(max_events)
            }
        }
    }

    pub(crate) fn draw(&mut self, draw: impl FnOnce(&mut Frame<'_>)) -> io::Result<()> {
        match &mut self.transport {
            TerminalTransport::Stdio(stdio) => draw_synchronized(&mut stdio.terminal, draw),
            TerminalTransport::Virtual(virtual_terminal) => virtual_terminal.draw(draw),
        }
    }

    pub(crate) fn is_virtual(&self) -> bool {
        matches!(self.transport, TerminalTransport::Virtual(_))
    }

    pub(crate) fn size(&self) -> io::Result<Size> {
        match &self.transport {
            TerminalTransport::Stdio(stdio) => stdio.terminal.size(),
            TerminalTransport::Virtual(virtual_terminal) => virtual_terminal.size(),
        }
    }

    /// Asks the terminal to copy. The system clipboard is tried first; this remains the remote fallback.
    pub(crate) fn copy_text(&mut self, text: &str) -> io::Result<()> {
        match &mut self.transport {
            TerminalTransport::Stdio(stdio) => {
                write_clipboard_request(stdio.terminal.backend_mut(), text)
            }
            TerminalTransport::Virtual(virtual_terminal) => {
                write_clipboard_request(virtual_terminal.backend_mut(), text)
            }
        }
    }

    /// Emits a deduplicated OSC 7501 Program Status Protocol report on the
    /// active terminal stream.
    pub(crate) fn report_program_status(&mut self, report: ProgramStatusReport) {
        match &mut self.transport {
            TerminalTransport::Stdio(stdio) => {
                self.program_status
                    .report(stdio.terminal.backend_mut(), report);
            }
            TerminalTransport::Virtual(virtual_terminal) => {
                self.program_status
                    .report(virtual_terminal.backend_mut(), report);
            }
        }
    }

    /// Emits a deduplicated OSC 7577 Program Resume Protocol report on the
    /// active terminal stream when `OSC7577_TOKEN` was provided by the host.
    pub(crate) fn report_program_resume(&mut self, report: ProgramResumeReport) {
        match &mut self.transport {
            TerminalTransport::Stdio(stdio) => {
                self.program_resume
                    .report(stdio.terminal.backend_mut(), report);
            }
            TerminalTransport::Virtual(virtual_terminal) => {
                self.program_resume
                    .report(virtual_terminal.backend_mut(), report);
            }
        }
    }

    /// Emits an OSC 7577 `clear=1` report on voluntary user exit or when
    /// leaving a resumable session.
    ///
    /// Intentionally NOT invoked from [`Drop`], because signal termination
    /// (`SIGTERM`/`SIGHUP`) or terminal disconnect must preserve the saved
    /// resume record per the OSC 7577 specification.
    pub(crate) fn clear_program_resume(&mut self) {
        match &mut self.transport {
            TerminalTransport::Stdio(stdio) => {
                self.program_resume.clear(stdio.terminal.backend_mut());
            }
            TerminalTransport::Virtual(virtual_terminal) => {
                self.program_resume.clear(virtual_terminal.backend_mut());
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_program_resume_for_test(&mut self, tracker: ProgramResumeTracker) {
        self.program_resume = tracker;
    }
}

/// Emits standard alternate-screen, bracketed-paste (on Unix where `crossterm`
/// parses bracketed paste), cursor, mouse-capture, and Kitty keyboard protocol
/// enter sequences into `writer`.
///
/// On Windows stdio, `crossterm` reads Win32 `INPUT_RECORD`s via
/// `ReadConsoleInputW` and never emits `Event::Paste`; emitting
/// `EnableBracketedPaste` can fail on legacy conhost and cause modifier
/// interference on some Windows terminals, so Windows stdio relies on
/// [`PasteBurstBuffer`] instead (while [`write_virtual_enter_sequences`] still
/// enables bracketed paste for `VtInputParser`).
pub(crate) fn write_enter_sequences(
    writer: &mut impl Write,
    mouse_capture: bool,
    kitty_keyboard: bool,
) -> io::Result<()> {
    #[cfg(not(windows))]
    execute!(writer, EnterAlternateScreen, EnableBracketedPaste, Hide)?;
    #[cfg(windows)]
    execute!(writer, EnterAlternateScreen, Hide)?;
    if mouse_capture {
        execute!(writer, EnableMouseCapture)?;
    }
    if kitty_keyboard {
        // Best-effort Kitty keyboard protocol so modern terminals report
        // Cmd/Super, Shift+Enter, Ctrl+Shift+Z, and Ctrl+Backspace distinctly.
        let _ = execute!(
            writer,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
            SetCursorStyle::BlinkingBar
        );
    } else {
        let _ = execute!(writer, SetCursorStyle::BlinkingBar);
    }
    Ok(())
}

/// Emits pure ANSI/VT enter sequences into a virtual terminal byte stream on
/// all platforms without invoking platform console APIs (such as Win32
/// `SetConsoleMode` for `EnableMouseCapture`).
pub(crate) fn write_virtual_enter_sequences(
    writer: &mut impl Write,
    mouse_capture: bool,
    kitty_keyboard: bool,
) -> io::Result<()> {
    let mut ansi = String::with_capacity(96);
    push_ansi_command(&mut ansi, EnterAlternateScreen);
    push_ansi_command(&mut ansi, EnableBracketedPaste);
    push_ansi_command(&mut ansi, Hide);
    if mouse_capture {
        push_ansi_command(&mut ansi, EnableMouseCapture);
    }
    if kitty_keyboard {
        push_ansi_command(
            &mut ansi,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        );
    }
    push_ansi_command(&mut ansi, SetCursorStyle::BlinkingBar);
    writer.write_all(ansi.as_bytes())?;
    writer.flush()
}

/// Emits pure ANSI/VT restore sequences matching
/// [`write_virtual_enter_sequences`] into a virtual terminal byte stream.
pub(crate) fn write_virtual_leave_sequences(
    writer: &mut impl Write,
    mouse_capture: bool,
    kitty_keyboard: bool,
) {
    let mut ansi = String::with_capacity(96);
    if kitty_keyboard {
        push_ansi_command(&mut ansi, PopKeyboardEnhancementFlags);
    }
    push_ansi_command(&mut ansi, SetCursorStyle::DefaultUserShape);
    if mouse_capture {
        push_ansi_command(&mut ansi, DisableMouseCapture);
    }
    push_ansi_command(&mut ansi, EndSynchronizedUpdate);
    push_ansi_command(&mut ansi, Show);
    push_ansi_command(&mut ansi, DisableBracketedPaste);
    push_ansi_command(&mut ansi, LeaveAlternateScreen);
    let _ = writer
        .write_all(ansi.as_bytes())
        .and_then(|()| writer.flush());
}

fn push_ansi_command(buffer: &mut String, command: impl Command) {
    let _ = command.write_ansi(buffer);
}

/// Emits terminal restore sequences matching [`write_enter_sequences`].
pub(crate) fn write_leave_sequences(
    writer: &mut impl Write,
    mouse_capture: bool,
    kitty_keyboard: bool,
) {
    if kitty_keyboard {
        let _ = execute!(
            writer,
            PopKeyboardEnhancementFlags,
            SetCursorStyle::DefaultUserShape
        );
    } else {
        let _ = execute!(writer, SetCursorStyle::DefaultUserShape);
    }
    if mouse_capture {
        let _ = execute!(writer, DisableMouseCapture);
    }
    #[cfg(not(windows))]
    let _ = execute!(
        writer,
        EndSynchronizedUpdate,
        Show,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    #[cfg(windows)]
    let _ = execute!(writer, EndSynchronizedUpdate, Show, LeaveAlternateScreen);
}

/// RAII guard ensuring `TerminalBackend::buffering` is always cleared and
/// cursor tracking invalidated if `terminal.draw` returns an error or unwinds.
struct SyncFrameGuard<'a, W: Write> {
    terminal: &'a mut Terminal<TerminalBackend<W>>,
    active: bool,
}

impl<'a, W: Write> SyncFrameGuard<'a, W> {
    fn new(terminal: &'a mut Terminal<TerminalBackend<W>>) -> Self {
        terminal.backend_mut().begin_synchronized_frame();
        Self {
            terminal,
            active: true,
        }
    }

    fn finish(mut self) -> io::Result<()> {
        self.active = false;
        let result = self.terminal.backend_mut().finish_synchronized_frame();
        if result.is_err() {
            // `Terminal::draw` already swapped buffers before commit; reset the
            // backbuffer to blank so the next frame (paired with `Clear(All)`)
            // redraws all cells instead of diffing empty against the lost frame.
            self.terminal.swap_buffers();
        }
        result
    }
}

impl<W: Write> Drop for SyncFrameGuard<'_, W> {
    fn drop(&mut self) {
        if self.active {
            self.terminal.backend_mut().abort_synchronized_frame();
        }
    }
}

/// Wraps a ratatui frame in DECSET/DECRST 2026 synchronized update markers and
/// commits the whole frame in a single atomic write + flush without mid-frame
/// flushes or redundant cursor-visibility churn.
pub(crate) fn draw_synchronized<W: Write>(
    terminal: &mut Terminal<TerminalBackend<W>>,
    draw: impl FnOnce(&mut Frame<'_>),
) -> io::Result<()> {
    let guard = SyncFrameGuard::new(terminal);
    guard.terminal.draw(draw)?;
    guard.finish()
}

fn poll_next_crossterm_event() -> io::Result<Option<TerminalEvent>> {
    // Skip up to a few ignored events (e.g. KeyEventKind::Release on Windows)
    // in one call so callers see the next meaningful mapped event directly.
    for _ in 0..8 {
        if !crossterm::event::poll(Duration::ZERO)? {
            return Ok(None);
        }
        let event = crossterm::event::read()?;
        if let Some(mapped) = map_crossterm_event(event) {
            return Ok(Some(mapped));
        }
    }
    Ok(None)
}

fn map_crossterm_event(event: Event) -> Option<TerminalEvent> {
    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => Some(TerminalEvent::Key(
            crate::tui::keymap::normalize_command_key(key),
        )),
        Event::Mouse(mouse) => map_mouse_event(mouse),
        Event::Paste(text) => Some(TerminalEvent::Paste(
            crate::text::normalize_line_endings_owned(text),
        )),
        Event::Resize(_, _) => Some(TerminalEvent::Resize),
        _ => None,
    }
}

pub(crate) fn write_clipboard_request(writer: &mut impl io::Write, text: &str) -> io::Result<()> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Clipboard payload exceeds 1 MiB; inspect the full tool output in the trajectory instead",
        ));
    }
    execute!(
        writer,
        crossterm::clipboard::CopyToClipboard::to_clipboard_from(text)
    )
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        match &mut self.transport {
            TerminalTransport::Stdio(stdio) => {
                self.program_status.clear(stdio.terminal.backend_mut());
                let _ = disable_raw_mode();
                write_leave_sequences(stdio.terminal.backend_mut(), true, true);
            }
            TerminalTransport::Virtual(virtual_terminal) => {
                virtual_terminal.cleanup(&mut self.program_status);
            }
        }
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut stdout = stdout();
    write_leave_sequences(&mut stdout, true, true);
}

pub(crate) fn map_mouse_event(mouse: MouseEvent) -> Option<TerminalEvent> {
    let position = Position::new(mouse.column, mouse.row);
    match mouse.kind {
        MouseEventKind::ScrollUp => Some(TerminalEvent::MouseScrollUp(position)),
        MouseEventKind::ScrollDown => Some(TerminalEvent::MouseScrollDown(position)),
        MouseEventKind::Down(MouseButton::Left) if mouse.modifiers.is_empty() => {
            Some(TerminalEvent::Mouse(MouseInput::Down(position)))
        }
        MouseEventKind::Drag(MouseButton::Left) if mouse.modifiers.is_empty() => {
            Some(TerminalEvent::Mouse(MouseInput::Drag(position)))
        }
        MouseEventKind::Up(MouseButton::Left) if mouse.modifiers.is_empty() => {
            Some(TerminalEvent::Mouse(MouseInput::Up(position)))
        }
        MouseEventKind::Moved => Some(TerminalEvent::Mouse(MouseInput::Move(position))),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
