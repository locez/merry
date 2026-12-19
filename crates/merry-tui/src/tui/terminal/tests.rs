use super::{ColorSupport, TerminalBackend, TerminalEvent, draw_synchronized, map_mouse_event};
use crate::tui::text_interaction::MouseInput;
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    Terminal,
    layout::{Position, Rect},
    style::{Color, Style},
    widgets::Paragraph,
};

#[derive(Clone, Default)]
struct SharedBuf {
    bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    write_count: std::sync::Arc<std::sync::Mutex<usize>>,
    flushes: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
}

impl std::io::Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut bytes = self.bytes.lock().expect("lock");
        bytes.extend_from_slice(buf);
        *self.write_count.lock().expect("lock") += 1;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let len = self.bytes.lock().expect("lock").len();
        self.flushes.lock().expect("lock").push(len);
        Ok(())
    }
}

impl SharedBuf {
    fn take_utf8(&self) -> String {
        let mut bytes = self.bytes.lock().expect("lock");
        let taken = std::mem::take(&mut *bytes);
        *self.write_count.lock().expect("lock") = 0;
        self.flushes.lock().expect("lock").clear();
        String::from_utf8(taken).expect("utf-8")
    }

    fn take_trace(&self) -> (String, usize, Vec<usize>) {
        let mut bytes = self.bytes.lock().expect("lock");
        let taken = std::mem::take(&mut *bytes);
        let write_count = std::mem::take(&mut *self.write_count.lock().expect("lock"));
        let flushes = std::mem::take(&mut *self.flushes.lock().expect("lock"));
        (
            String::from_utf8(taken).expect("utf-8"),
            write_count,
            flushes,
        )
    }
}

fn mouse(kind: MouseEventKind) -> MouseEvent {
    MouseEvent {
        kind,
        column: 7,
        row: 9,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn maps_mouse_wheel_to_timeline_scroll_events() {
    assert_eq!(
        map_mouse_event(mouse(MouseEventKind::ScrollUp)),
        Some(TerminalEvent::MouseScrollUp(Position::new(7, 9)))
    );
    assert_eq!(
        map_mouse_event(mouse(MouseEventKind::ScrollDown)),
        Some(TerminalEvent::MouseScrollDown(Position::new(7, 9)))
    );
    assert_eq!(map_mouse_event(mouse(MouseEventKind::ScrollLeft)), None);
    assert_eq!(map_mouse_event(mouse(MouseEventKind::ScrollRight)), None);
}

#[test]
fn maps_left_button_presses_to_click_actions() {
    assert_eq!(
        map_mouse_event(mouse(MouseEventKind::Down(MouseButton::Left))),
        Some(TerminalEvent::Mouse(MouseInput::Down(Position::new(7, 9))))
    );
    assert_eq!(
        map_mouse_event(mouse(MouseEventKind::Drag(MouseButton::Left))),
        Some(TerminalEvent::Mouse(MouseInput::Drag(Position::new(7, 9))))
    );
    assert_eq!(
        map_mouse_event(mouse(MouseEventKind::Up(MouseButton::Left))),
        Some(TerminalEvent::Mouse(MouseInput::Up(Position::new(7, 9))))
    );
}

#[test]
fn maps_pointer_motion_for_hover_and_ignores_non_left_drag_events() {
    assert_eq!(
        map_mouse_event(mouse(MouseEventKind::Moved)),
        Some(TerminalEvent::Mouse(MouseInput::Move(Position::new(7, 9))))
    );
    assert_eq!(
        map_mouse_event(mouse(MouseEventKind::Drag(MouseButton::Right))),
        None
    );
}

#[test]
fn modified_and_non_left_mouse_events_do_not_start_application_actions() {
    for modifiers in [
        KeyModifiers::SHIFT,
        KeyModifiers::ALT,
        KeyModifiers::CONTROL,
    ] {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let mut event = mouse(kind);
            event.modifiers = modifiers;
            assert_eq!(map_mouse_event(event), None);
        }
    }
    for kind in [
        MouseEventKind::Down(MouseButton::Right),
        MouseEventKind::Down(MouseButton::Middle),
    ] {
        assert_eq!(map_mouse_event(mouse(kind)), None);
    }
}

#[test]
fn synchronized_draw_wraps_frame_output_in_decset_2026_markers() {
    let shared = SharedBuf::default();
    let backend = TerminalBackend::new(shared.clone(), ColorSupport::TrueColor);
    let options = ratatui::TerminalOptions {
        viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 20, 4)),
    };
    let mut terminal = Terminal::with_options(backend, options).expect("terminal");
    draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("merry"), frame.area());
    })
    .expect("synchronized draw");

    let written = shared.take_utf8();
    assert!(
        written.starts_with("\x1b[?2026h"),
        "expected BeginSynchronizedUpdate prefix, got {written:?}"
    );
    assert!(
        written.ends_with("\x1b[?2026l"),
        "expected EndSynchronizedUpdate suffix, got {written:?}"
    );
    assert!(written.contains("merry"), "expected frame text in output");
}

#[test]
fn detects_apple_terminal_as_ansi256_and_truecolor_terminals_accurately() {
    // Legacy Apple Terminal (pre-Tahoe) sets TERM_PROGRAM=Apple_Terminal without COLORTERM.
    assert_eq!(
        ColorSupport::from_env_vars(
            None,
            Some("Apple_Terminal"),
            Some("xterm-256color"),
            None,
            None
        ),
        ColorSupport::Ansi256
    );
    // Newer Apple Terminal advertising COLORTERM=truecolor keeps 24-bit color.
    assert_eq!(
        ColorSupport::from_env_vars(
            Some("truecolor"),
            Some("Apple_Terminal"),
            Some("xterm-256color"),
            None,
            None
        ),
        ColorSupport::TrueColor
    );
    assert_eq!(
        ColorSupport::from_env_vars(Some("24bit"), None, Some("xterm-256color"), None, None),
        ColorSupport::TrueColor
    );
    assert_eq!(
        ColorSupport::from_env_vars(None, Some("iTerm.app"), Some("xterm-256color"), None, None),
        ColorSupport::TrueColor
    );
    assert_eq!(
        ColorSupport::from_env_vars(None, Some("ghostty"), Some("xterm-256color"), None, None),
        ColorSupport::TrueColor
    );
    assert_eq!(
        ColorSupport::from_env_vars(None, None, Some("xterm-direct"), None, None),
        ColorSupport::TrueColor
    );
    assert_eq!(
        ColorSupport::from_env_vars(None, None, Some("xterm-256color"), Some("1"), None),
        ColorSupport::TrueColor
    );
    assert_eq!(
        ColorSupport::from_env_vars(None, None, Some("xterm-256color"), None, Some("wt-1")),
        ColorSupport::TrueColor
    );
    // Plain 256-color terminals and SSH sessions without COLORTERM safely degrade to 256-color.
    assert_eq!(
        ColorSupport::from_env_vars(None, None, Some("xterm-256color"), None, None),
        ColorSupport::Ansi256
    );
    assert_eq!(
        ColorSupport::from_env_vars(None, Some("tmux"), Some("tmux-256color"), None, None),
        ColorSupport::Ansi256
    );
}

#[test]
fn ansi256_backend_quantizes_rgb_cells_and_never_emits_truecolor_sgr() {
    let shared = SharedBuf::default();
    let backend = TerminalBackend::new(shared.clone(), ColorSupport::Ansi256);
    let options = ratatui::TerminalOptions {
        viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 20, 2)),
    };
    let mut terminal = Terminal::with_options(backend, options).expect("terminal");

    let style = Style::default()
        .fg(Color::Rgb(255, 122, 200))
        .bg(Color::Rgb(35, 38, 39));
    draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("merry").style(style), frame.area());
    })
    .expect("ansi256 draw");

    let frame1 = shared.take_utf8();
    assert!(
        !frame1.contains("38;2;") && !frame1.contains("48;2;"),
        "Ansi256 backend must never emit 24-bit RGB SGR codes: {frame1:?}"
    );
    assert!(
        frame1.contains("38;5;") && frame1.contains("48;5;235"),
        "expected quantized 256-color foreground and background SGR codes, got {frame1:?}"
    );

    // Second diff frame with updated RGB colors also emits only 256-color SGR codes.
    let style2 = Style::default()
        .fg(Color::Rgb(216, 180, 255))
        .bg(Color::Rgb(54, 30, 48));
    draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("hello").style(style2), frame.area());
    })
    .expect("second ansi256 draw");

    let frame2 = shared.take_utf8();
    assert!(
        !frame2.contains("38;2;") && !frame2.contains("48;2;"),
        "Ansi256 diff frame must never emit 24-bit RGB SGR codes: {frame2:?}"
    );
    assert!(
        frame2.contains("hello"),
        "expected updated text in diff frame"
    );
}

#[test]
fn truecolor_backend_preserves_24bit_rgb_sgr_sequences() {
    let shared = SharedBuf::default();
    let backend = TerminalBackend::new(shared.clone(), ColorSupport::TrueColor);
    let options = ratatui::TerminalOptions {
        viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 20, 2)),
    };
    let mut terminal = Terminal::with_options(backend, options).expect("terminal");

    let style = Style::default()
        .fg(Color::Rgb(255, 122, 200))
        .bg(Color::Rgb(35, 38, 39));
    draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("merry").style(style), frame.area());
    })
    .expect("truecolor draw");

    let written = shared.take_utf8();
    assert!(
        written.contains("38;2;255;122;200") && written.contains("48;2;35;38;39"),
        "TrueColor backend should preserve 24-bit RGB SGR sequences, got {written:?}"
    );
}

#[test]
fn full_sakura_tui_frame_under_ansi256_emits_zero_truecolor_sequences() {
    let mut state = crate::tui::state::TuiState::new(
        "/Users/demo/ask".into(),
        "deepseek-flash".to_owned(),
        crate::tui::keymap::Keymap::default(),
        crate::tui::theme::TuiTheme::default(),
    );
    state.push_timeline_item(crate::tui::state::TimelineItem::User {
        text: "merry resume".to_owned(),
    });
    state.push_timeline_item(crate::tui::state::TimelineItem::Assistant {
        text: "Use `merry resume`:\n```rust\nfn main() { println!(\"ok\"); }\n```".to_owned(),
    });

    let shared = SharedBuf::default();
    let backend = TerminalBackend::new(shared.clone(), ColorSupport::Ansi256);
    let options = ratatui::TerminalOptions {
        viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 80, 24)),
    };
    let mut terminal = Terminal::with_options(backend, options).expect("terminal");
    draw_synchronized(&mut terminal, |frame| {
        crate::tui::render::render(frame, &state);
    })
    .expect("full TUI ansi256 draw");

    let written = shared.take_utf8();
    assert!(
        !written.contains("38;2;") && !written.contains("48;2;"),
        "full TUI frame under Ansi256 must not emit any 24-bit RGB SGR codes"
    );
    assert!(
        written.contains("38;5;") && written.contains("48;5;"),
        "expected quantized 256-color SGR codes in full TUI frame"
    );
    assert!(written.contains("deepseek-flash"));
    assert!(written.contains("merry resume"));
}

#[test]
fn synchronized_active_run_frame_is_single_atomic_flush_without_redundant_cursor_churn() {
    let mut state = crate::tui::state::TuiState::new(
        "/Users/demo/ask".into(),
        "grok-4.2".to_owned(),
        crate::tui::keymap::Keymap::default(),
        crate::tui::theme::TuiTheme::default().with_transparent_background(true),
    );
    state.push_timeline_item(crate::tui::state::TimelineItem::User {
        text: "你好".to_owned(),
    });
    state.push_timeline_item(crate::tui::state::TimelineItem::Thinking {
        text: "The user said hello.".to_owned(),
        started_at: tokio::time::Instant::now(),
        elapsed: None,
        expanded: true,
    });
    state.set_run_state(merry::events::AgentRunState::RunningModel);

    let shared = SharedBuf::default();
    let backend = TerminalBackend::new(shared.clone(), ColorSupport::TrueColor);
    let options = ratatui::TerminalOptions {
        viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 80, 24)),
    };
    let mut terminal = Terminal::with_options(backend, options).expect("terminal");

    // Frame 1: initial full draw (shows cursor on composer).
    draw_synchronized(&mut terminal, |frame| {
        crate::tui::render::render(frame, &state);
    })
    .expect("frame 1");
    let (f1, f1_writes, f1_flushes) = shared.take_trace();
    assert_eq!(f1_writes, 1);
    assert_eq!(f1_flushes, vec![f1.len()]);
    assert!(f1.starts_with("\x1b[?2026h"));
    assert!(f1.ends_with("\x1b[?2026l"));
    assert!(
        f1.contains("\x1b[?25h"),
        "initial frame must show the cursor once"
    );

    // Frame 2: agent outputs a thinking delta (composer untouched, cursor stays on composer).
    state.append_reasoning_delta(" Answering in Chinese.");
    draw_synchronized(&mut terminal, |frame| {
        crate::tui::render::render(frame, &state);
    })
    .expect("frame 2");
    let (f2, f2_writes, f2_flushes) = shared.take_trace();
    assert_eq!(
        f2_flushes,
        vec![f2.len()],
        "synchronized frame must flush once at EndSynchronizedUpdate, not mid-frame"
    );
    assert_eq!(
        f2_writes, 1,
        "synchronized frame must be written in a single atomic write"
    );
    assert!(f2.starts_with("\x1b[?2026h") && f2.ends_with("\x1b[?2026l"));
    assert!(
        !f2.contains("\x1b[?25h") && !f2.contains("\x1b[?25l"),
        "already-visible cursor must not re-emit DECTCEM Show/Hide every frame: {f2:?}"
    );
    assert!(
        f2.contains("\x1b[22;4H"),
        "cursor must be restored to composer position inside the atomic sync frame: {f2:?}"
    );

    // Frame 3: identical frame (no visual changes) emits zero bytes and zero flushes.
    let mut state = state.with_animations(false);
    draw_synchronized(&mut terminal, |frame| {
        crate::tui::render::render(frame, &state);
    })
    .expect("frame 3a");
    let _ = shared.take_trace();
    draw_synchronized(&mut terminal, |frame| {
        crate::tui::render::render(frame, &state);
    })
    .expect("frame 3b");
    let (f3, f3_writes, f3_flushes) = shared.take_trace();
    assert!(
        f3.is_empty() && f3_writes == 0 && f3_flushes.is_empty(),
        "no-op frame must emit zero bytes instead of churning sync/cursor escapes: {f3:?}"
    );

    // Frame 4 & 5: opening an overlay hides the cursor once; closing restores it once.
    state.open_settings();
    draw_synchronized(&mut terminal, |frame| {
        crate::tui::render::render(frame, &state);
    })
    .expect("overlay open");
    let (f4, f4_writes, f4_flushes) = shared.take_trace();
    assert_eq!(f4_writes, 1);
    assert_eq!(f4_flushes, vec![f4.len()]);
    assert!(
        f4.contains("\x1b[?25l"),
        "opening overlay must hide cursor once"
    );

    state.close_overlay();
    draw_synchronized(&mut terminal, |frame| {
        crate::tui::render::render(frame, &state);
    })
    .expect("overlay close");
    let (f5, f5_writes, f5_flushes) = shared.take_trace();
    assert_eq!(f5_writes, 1);
    assert_eq!(f5_flushes, vec![f5.len()]);
    assert!(
        f5.contains("\x1b[?25h"),
        "closing overlay must show cursor once"
    );
}

#[test]
fn panic_during_synchronized_draw_restores_buffering_for_session_teardown_and_recovery() {
    use crate::{
        program_status::ProgramStatusReport,
        tui::{
            terminal::TerminalSession,
            virtual_terminal::{VirtualOutputSink, VirtualTerminalConfig},
        },
    };
    use std::io::Write as _;
    use std::sync::{Arc, Mutex};

    // 1. Virtual TerminalSession::drop must still emit leave sequences & OSC 7501 clear
    //    when a render closure panics mid-frame and unwinds.
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink_buf = Arc::clone(&captured);
    let sink = VirtualOutputSink::from_callback(move |chunk| {
        sink_buf.lock().expect("lock").extend_from_slice(&chunk);
    });
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (mut session, _handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), sink)
                .expect("enter virtual");
        session.report_program_status(ProgramStatusReport::working());
        captured.lock().expect("lock").clear();
        let _ = session.draw(|_| panic!("simulated render panic"));
    }));
    assert!(unwind.is_err(), "render closure panic should unwind");
    let teardown =
        String::from_utf8(std::mem::take(&mut *captured.lock().expect("lock"))).expect("utf-8");
    assert!(
        teardown.contains("\x1b]7501;state=clear\x1b\\"),
        "drop after draw panic must emit OSC 7501 clear, got {teardown:?}"
    );
    assert!(
        teardown.contains("\x1b[?2026l")
            && teardown.contains("\x1b[?25h")
            && teardown.contains("\x1b[?1049l"),
        "drop after draw panic must emit leave sequences, got {teardown:?}"
    );

    // 2. If a panic is caught, TerminalBackend must leave buffering=false so direct
    //    writes pass through immediately and the next frame re-syncs cursor state.
    let shared = SharedBuf::default();
    let backend = TerminalBackend::new(shared.clone(), ColorSupport::TrueColor);
    let options = ratatui::TerminalOptions {
        viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 20, 4)),
    };
    let mut terminal = Terminal::with_options(backend, options).expect("terminal");
    draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("ok"), frame.area());
        frame.set_cursor_position(Position::new(2, 0));
    })
    .expect("initial draw");
    let _ = shared.take_trace();

    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = draw_synchronized(&mut terminal, |_| panic!("boom"));
    }));
    assert!(caught.is_err());
    assert!(
        shared.take_utf8().is_empty(),
        "aborted panic frame must not leak partial synchronized bytes"
    );

    terminal
        .backend_mut()
        .write_all(b"\x1b]7501;state=clear\x1b\\")
        .and_then(|()| terminal.backend_mut().flush())
        .expect("direct write after panic");
    assert_eq!(shared.take_utf8(), "\x1b]7501;state=clear\x1b\\");

    // Same visual content & cursor position must re-emit Show and MoveTo after panic abort.
    draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("ok"), frame.area());
        frame.set_cursor_position(Position::new(2, 0));
    })
    .expect("recovery draw");
    let recovered = shared.take_utf8();
    assert!(
        recovered.contains("\x1b[?25h") && recovered.contains("\x1b[1;3H"),
        "recovery frame after panic abort must re-emit cursor visibility and position: {recovered:?}"
    );
}

#[test]
fn failed_synchronized_commit_invalidates_cursor_cache_for_subsequent_frames() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[derive(Clone)]
    struct FallibleWriter {
        inner: SharedBuf,
        fail_write: Arc<AtomicBool>,
        fail_flush: Arc<AtomicBool>,
    }

    impl std::io::Write for FallibleWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.fail_write.swap(false, Ordering::SeqCst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "injected write error",
                ));
            }
            self.inner.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush.swap(false, Ordering::SeqCst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected flush error",
                ));
            }
            self.inner.flush()
        }
    }

    let shared = SharedBuf::default();
    let fail_write = Arc::new(AtomicBool::new(false));
    let fail_flush = Arc::new(AtomicBool::new(false));
    let writer = FallibleWriter {
        inner: shared.clone(),
        fail_write: Arc::clone(&fail_write),
        fail_flush: Arc::clone(&fail_flush),
    };
    let backend = TerminalBackend::new(writer, ColorSupport::TrueColor);
    let options = ratatui::TerminalOptions {
        viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 20, 4)),
    };
    let mut terminal = Terminal::with_options(backend, options).expect("terminal");

    // Frame 1: visible cursor at (3, 0).
    draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("frame1"), frame.area());
        frame.set_cursor_position(Position::new(3, 0));
    })
    .expect("frame 1");
    let _ = shared.take_trace();

    // Frame 2: hide cursor, but write_all fails.
    fail_write.store(true, Ordering::SeqCst);
    let write_err = draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("overlay"), frame.area());
    })
    .expect_err("injected write error must propagate");
    assert_eq!(write_err.kind(), std::io::ErrorKind::WouldBlock);
    let _ = shared.take_trace();

    // Frame 3: same hidden-cursor overlay must clear stale cells, redraw
    // "overlay", and re-emit Hide because Frame 2 failed before commit.
    draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("overlay"), frame.area());
    })
    .expect("frame 3");
    let frame3 = shared.take_utf8();
    assert!(
        frame3.contains("\x1b[2J") && frame3.contains("overlay") && frame3.contains("\x1b[?25l"),
        "frame after write failure must clear, redraw cells, and re-emit Hide cursor: {frame3:?}"
    );

    // Frame 4: show cursor at (4, 0), but flush fails.
    fail_flush.store(true, Ordering::SeqCst);
    let flush_err = draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("back"), frame.area());
        frame.set_cursor_position(Position::new(4, 0));
    })
    .expect_err("injected flush error must propagate");
    assert_eq!(flush_err.kind(), std::io::ErrorKind::BrokenPipe);
    let _ = shared.take_trace();

    // Frame 5: same visible cursor at (4, 0) must clear, redraw "back", and
    // re-emit Show + MoveTo after flush failure.
    draw_synchronized(&mut terminal, |frame| {
        frame.render_widget(Paragraph::new("back"), frame.area());
        frame.set_cursor_position(Position::new(4, 0));
    })
    .expect("frame 5");
    let frame5 = shared.take_utf8();
    assert!(
        frame5.contains("\x1b[2J")
            && frame5.contains("back")
            && frame5.contains("\x1b[?25h")
            && frame5.contains("\x1b[1;5H"),
        "frame after flush failure must clear, redraw cells, and re-emit Show cursor + MoveTo: {frame5:?}"
    );
}
