use super::*;
use crate::tui::text_interaction::MouseInput;
use ratatui::layout::Position;

fn parse_all(bytes: &[u8]) -> Vec<TerminalEvent> {
    let mut parser = VtInputParser::new();
    let mut out = VecDeque::new();
    parser.feed(bytes, &mut out);
    out.into_iter().collect()
}

fn parse_byte_by_byte(bytes: &[u8]) -> (VtInputParser, Vec<TerminalEvent>) {
    let mut parser = VtInputParser::new();
    let mut out = VecDeque::new();
    for &b in bytes {
        parser.feed(&[b], &mut out);
    }
    (parser, out.into_iter().collect())
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> TerminalEvent {
    TerminalEvent::Key(KeyEvent::new(code, modifiers))
}

#[test]
fn decodes_utf8_split_across_arbitrary_byte_chunks_and_recovers_from_invalid_bytes() {
    let input = "Hi 你好 🚀!".as_bytes();
    let (parser, events) = parse_byte_by_byte(input);
    assert!(!parser.has_pending_escape());
    assert_eq!(
        events,
        vec![
            key(KeyCode::Char('H'), KeyModifiers::SHIFT),
            key(KeyCode::Char('i'), KeyModifiers::NONE),
            key(KeyCode::Char(' '), KeyModifiers::NONE),
            key(KeyCode::Char('你'), KeyModifiers::NONE),
            key(KeyCode::Char('好'), KeyModifiers::NONE),
            key(KeyCode::Char(' '), KeyModifiers::NONE),
            key(KeyCode::Char('🚀'), KeyModifiers::NONE),
            key(KeyCode::Char('!'), KeyModifiers::NONE),
        ]
    );

    // Truncated UTF-8 lead byte followed by ASCII must recover cleanly.
    let recovered = parse_all(&[0xe4, 0xbd, b'x']);
    assert_eq!(recovered, vec![key(KeyCode::Char('x'), KeyModifiers::NONE)]);
}

#[test]
fn decodes_control_keys_alt_chords_and_navigation_csi_with_modifiers() {
    let stream = concat!(
        "\r\t\x7f\x08\x03\x0a",
        "\x1bt\x1b\r\x1b\x7f",
        "\x1b[A\x1b[1;2B\x1b[1;5C\x1b[1;3D",
        "\x1b[H\x1b[F\x1b[Z",
        "\x1b[5~\x1b[6~\x1b[3~\x1b[3;5~",
        "\x1bOA\x1bOP\x1b[15~",
        "\x1b[1;2;99A\x1b[5;2;99~", // extraneous CSI params are rejected
    );
    let (_, events) = parse_byte_by_byte(stream.as_bytes());
    assert_eq!(
        events,
        vec![
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Tab, KeyModifiers::NONE),
            key(KeyCode::Backspace, KeyModifiers::NONE),
            key(KeyCode::Backspace, KeyModifiers::NONE),
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            key(KeyCode::Char('j'), KeyModifiers::CONTROL),
            key(KeyCode::Char('t'), KeyModifiers::ALT),
            key(KeyCode::Enter, KeyModifiers::ALT),
            key(KeyCode::Backspace, KeyModifiers::ALT),
            key(KeyCode::Up, KeyModifiers::NONE),
            key(KeyCode::Down, KeyModifiers::SHIFT),
            key(KeyCode::Right, KeyModifiers::CONTROL),
            key(KeyCode::Left, KeyModifiers::ALT),
            key(KeyCode::Home, KeyModifiers::NONE),
            key(KeyCode::End, KeyModifiers::NONE),
            key(KeyCode::BackTab, KeyModifiers::SHIFT),
            key(KeyCode::PageUp, KeyModifiers::NONE),
            key(KeyCode::PageDown, KeyModifiers::NONE),
            key(KeyCode::Delete, KeyModifiers::NONE),
            key(KeyCode::Delete, KeyModifiers::CONTROL),
            key(KeyCode::Up, KeyModifiers::NONE),
            key(KeyCode::F(1), KeyModifiers::NONE),
            key(KeyCode::F(5), KeyModifiers::NONE),
        ]
    );
}

#[test]
fn decodes_kitty_csi_u_enhanced_keys_and_filters_release_events() {
    let stream = concat!(
        "\x1b[13;2u",    // Shift+Enter
        "\x1b[27;2;13~", // xterm modifyOtherKeys Shift+Enter
        "\x1b[127;5u",   // Ctrl+Backspace
        "\x1b[122;6u",   // Ctrl+Shift+z
        "\x1b[99;9u",    // Super+c
        "\x1b[9;2u",     // Shift+Tab -> BackTab
        "\x1b[27u",      // Esc
        "\x1b[97:65;2u", // Shift+a with shifted codepoint 'A'
        "\x1b[97;2u",    // Shift+a without shifted codepoint -> 'A'
        "\x1b[99;5:3u",  // Ctrl+c Release -> ignored
        "\x1b[99;5:2u",  // Ctrl+c Repeat -> accepted
    );
    let (_, events) = parse_byte_by_byte(stream.as_bytes());
    assert_eq!(
        events,
        vec![
            key(KeyCode::Enter, KeyModifiers::SHIFT),
            key(KeyCode::Enter, KeyModifiers::SHIFT),
            key(KeyCode::Backspace, KeyModifiers::CONTROL),
            key(
                KeyCode::Char('z'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            key(KeyCode::Char('c'), KeyModifiers::SUPER),
            key(KeyCode::BackTab, KeyModifiers::SHIFT),
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Char('A'), KeyModifiers::SHIFT),
            key(KeyCode::Char('A'), KeyModifiers::SHIFT),
            TerminalEvent::Key(KeyEvent::new_with_kind(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
                KeyEventKind::Repeat,
            )),
        ]
    );
}

#[test]
fn decodes_sgr_mouse_press_drag_release_move_scroll_and_filters_modified_clicks() {
    let stream = concat!(
        "\x1b[<0;8;10M",  // Left down at (7, 9)
        "\x1b[<32;9;10M", // Left drag at (8, 9)
        "\x1b[<0;9;10m",  // Left up at (8, 9)
        "\x1b[<35;12;4M", // Hover move at (11, 3)
        "\x1b[<64;5;6M",  // Scroll up at (4, 5)
        "\x1b[<65;5;6M",  // Scroll down at (4, 5)
        "\x1b[<4;8;10M",  // Shift+Left down -> ignored by Merry mouse policy
        "\x1b[<2;8;10M",  // Right down -> ignored by Merry mouse policy
    );
    let (_, events) = parse_byte_by_byte(stream.as_bytes());
    assert_eq!(
        events,
        vec![
            TerminalEvent::Mouse(MouseInput::Down(Position::new(7, 9))),
            TerminalEvent::Mouse(MouseInput::Drag(Position::new(8, 9))),
            TerminalEvent::Mouse(MouseInput::Up(Position::new(8, 9))),
            TerminalEvent::Mouse(MouseInput::Move(Position::new(11, 3))),
            TerminalEvent::MouseScrollUp(Position::new(4, 5)),
            TerminalEvent::MouseScrollDown(Position::new(4, 5)),
        ]
    );
}

#[test]
fn decodes_bracketed_paste_split_across_chunks_with_crlf_and_partial_markers() {
    // Contains CRLF, UTF-8, a partial end marker `\x1b[200x`, and a literal `\x1b`
    // immediately before the true `\x1b[201~` end marker.
    let payload = "line1\r\nline2\r你好\x1b[200x\x1b";
    let framed = format!("\x1b[200~{payload}\x1b[201~a");
    let (parser, events) = parse_byte_by_byte(framed.as_bytes());
    assert!(!parser.has_pending_escape());
    assert_eq!(
        events,
        vec![
            TerminalEvent::Paste("line1\nline2\n你好\x1b[200x\x1b".to_owned()),
            key(KeyCode::Char('a'), KeyModifiers::NONE),
        ]
    );
}

#[test]
fn flushes_lone_escape_on_timeout_and_recovers_from_truncated_csi() {
    let mut parser = VtInputParser::new();
    let mut out = VecDeque::new();

    // Bare ESC waits for potential sequence bytes until timeout flush.
    parser.feed(b"\x1b", &mut out);
    assert!(out.is_empty());
    assert!(parser.has_pending_escape());

    parser.flush_pending_escape(&mut out);
    assert!(!parser.has_pending_escape());
    assert_eq!(
        out.drain(..).collect::<Vec<_>>(),
        vec![key(KeyCode::Esc, KeyModifiers::NONE)]
    );

    // Split arrow sequence across chunks resolves without flushing Esc.
    parser.feed(b"\x1b", &mut out);
    assert!(parser.has_pending_escape());
    parser.feed(b"[A", &mut out);
    assert!(!parser.has_pending_escape());
    assert_eq!(
        out.drain(..).collect::<Vec<_>>(),
        vec![key(KeyCode::Up, KeyModifiers::NONE)]
    );

    // Truncated CSI sequence clears on timeout flush so subsequent typing succeeds.
    parser.feed(b"\x1b[1;2", &mut out);
    assert!(parser.has_pending_escape());
    parser.flush_pending_escape(&mut out);
    assert!(!parser.has_pending_escape());
    assert!(out.is_empty());

    parser.feed(b"ok", &mut out);
    assert_eq!(
        out.drain(..).collect::<Vec<_>>(),
        vec![
            key(KeyCode::Char('o'), KeyModifiers::NONE),
            key(KeyCode::Char('k'), KeyModifiers::NONE),
        ]
    );
}

#[test]
fn ignores_osc_control_strings_focus_reports_and_aborts_on_can_sub() {
    let stream =
        b"\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\\x1b[I\x1b[O\x1b]unterminated\x18y\x1b]partial\x1az";
    let (_, events) = parse_byte_by_byte(stream);
    assert_eq!(
        events,
        vec![
            key(KeyCode::Char('y'), KeyModifiers::NONE),
            key(KeyCode::Char('z'), KeyModifiers::NONE),
        ]
    );
}
