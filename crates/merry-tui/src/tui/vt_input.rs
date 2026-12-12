//! Stateful VT/ANSI byte-stream input parser for embedded virtual terminals.
//!
//! Decodes raw terminal input byte chunks (UTF-8 characters, C0 control keys,
//! Alt chords, SS3/CSI navigation & function keys, Kitty CSI-u enhanced keys,
//! xterm `modifyOtherKeys`, SGR mouse events, and bracketed paste) into
//! [`TerminalEvent`] values across arbitrary chunk boundaries.

use crate::tui::{
    keymap::normalize_command_key,
    terminal::{TerminalEvent, map_mouse_event},
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::collections::VecDeque;

const PASTE_END_SEQ: &[u8] = b"\x1b[201~";
const MAX_CSI_PARAM_BYTES: usize = 128;
const MAX_CSI_INTERMEDIATE_BYTES: usize = 16;
const MAX_CONTROL_STRING_BYTES: usize = 4096;
pub(crate) const MAX_PASTE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Default)]
enum ParserState {
    #[default]
    Ground,
    /// Saw a bare `0x1b` (ESC); waiting for the next byte or escape timeout.
    Escape,
    /// Inside a CSI sequence (`ESC [`), collecting parameter and intermediate bytes.
    Csi {
        params: Vec<u8>,
        intermediates: Vec<u8>,
        malformed: bool,
    },
    /// Inside an SS3 sequence (`ESC O`), expecting a single final byte.
    Ss3,
    /// Inside an ignored control string (OSC/DCS/APC/PM/SOS), waiting for BEL or ST.
    ControlString { saw_escape: bool, bytes_seen: usize },
    /// Inside bracketed paste (`ESC [ 200 ~`), accumulating bytes until `ESC [ 201 ~`.
    BracketedPaste {
        buffer: Vec<u8>,
        /// Length of the currently matched prefix of [`PASTE_END_SEQ`].
        end_match_len: usize,
    },
}

/// Stateful incremental VT/ANSI input decoder.
///
/// Retains partial UTF-8 sequences, split escape sequences, and active
/// bracketed-paste buffers across [`Self::feed`] calls.
#[derive(Debug, Default)]
pub(crate) struct VtInputParser {
    state: ParserState,
    utf8_buf: [u8; 4],
    utf8_len: usize,
    utf8_expected: usize,
    utf8_alt: bool,
}

impl VtInputParser {
    /// Creates a new parser in the ground state.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Feeds raw VT input bytes and appends all decoded events to `out`.
    pub(crate) fn feed(&mut self, bytes: &[u8], out: &mut VecDeque<TerminalEvent>) {
        for &byte in bytes {
            self.process_byte(byte, out);
        }
    }

    /// Returns `true` when the parser holds an incomplete escape sequence that
    /// should be flushed after an idle escape timeout.
    pub(crate) fn has_pending_escape(&self) -> bool {
        matches!(
            self.state,
            ParserState::Escape | ParserState::Csi { .. } | ParserState::Ss3
        )
    }

    /// Flushes a timed-out incomplete escape sequence into `out` and resets to
    /// the ground state.
    pub(crate) fn flush_pending_escape(&mut self, out: &mut VecDeque<TerminalEvent>) {
        match std::mem::take(&mut self.state) {
            ParserState::Escape => {
                out.push_back(emit_key(
                    KeyCode::Esc,
                    KeyModifiers::NONE,
                    KeyEventKind::Press,
                ));
            }
            ParserState::Csi {
                params,
                intermediates,
                malformed: false,
            } if params.is_empty() && intermediates.is_empty() => {
                out.push_back(emit_key(
                    KeyCode::Char('['),
                    KeyModifiers::ALT,
                    KeyEventKind::Press,
                ));
            }
            ParserState::Ss3 => {
                out.push_back(emit_key(
                    KeyCode::Char('O'),
                    KeyModifiers::ALT | KeyModifiers::SHIFT,
                    KeyEventKind::Press,
                ));
            }
            ParserState::Csi { .. } => {
                // Truncated/stalled CSI sequence: recover cleanly to Ground.
            }
            other => {
                self.state = other;
            }
        }
    }

    fn process_byte(&mut self, byte: u8, out: &mut VecDeque<TerminalEvent>) {
        if self.utf8_expected > 0 {
            if is_utf8_continuation(byte) {
                self.utf8_buf[self.utf8_len] = byte;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_expected {
                    let alt = self.utf8_alt;
                    let len = self.utf8_len;
                    self.reset_utf8();
                    if let Ok(text) = std::str::from_utf8(&self.utf8_buf[..len])
                        && let Some(ch) = text.chars().next()
                    {
                        let modifiers = if alt {
                            KeyModifiers::ALT
                        } else {
                            KeyModifiers::NONE
                        };
                        out.push_back(emit_key(KeyCode::Char(ch), modifiers, KeyEventKind::Press));
                    }
                }
                return;
            }
            // Interrupted incomplete UTF-8 sequence: drop partial bytes and re-process `byte`.
            self.reset_utf8();
        }

        match &mut self.state {
            ParserState::Ground => self.process_ground(byte, out),
            ParserState::Escape => self.process_escape(byte, out),
            ParserState::Csi { .. } => self.process_csi(byte, out),
            ParserState::Ss3 => self.process_ss3(byte, out),
            ParserState::ControlString { .. } => self.process_control_string(byte),
            ParserState::BracketedPaste { .. } => self.process_bracketed_paste(byte, out),
        }
    }

    fn reset_utf8(&mut self) {
        self.utf8_len = 0;
        self.utf8_expected = 0;
        self.utf8_alt = false;
    }

    fn start_utf8(&mut self, lead: u8, alt: bool) -> bool {
        let Some(expected) = utf8_sequence_len(lead) else {
            return false;
        };
        self.utf8_buf[0] = lead;
        self.utf8_len = 1;
        self.utf8_expected = expected;
        self.utf8_alt = alt;
        true
    }

    fn process_ground(&mut self, byte: u8, out: &mut VecDeque<TerminalEvent>) {
        if byte == 0x1b {
            self.state = ParserState::Escape;
            return;
        }
        if byte < 0x80 {
            if let Some(event) = decode_ascii_byte(byte, KeyModifiers::NONE) {
                out.push_back(event);
            }
            return;
        }
        let _ = self.start_utf8(byte, false);
    }

    fn process_escape(&mut self, byte: u8, out: &mut VecDeque<TerminalEvent>) {
        match byte {
            b'[' => {
                self.state = ParserState::Csi {
                    params: Vec::new(),
                    intermediates: Vec::new(),
                    malformed: false,
                };
            }
            b'O' => {
                self.state = ParserState::Ss3;
            }
            b']' | b'P' | b'_' | b'^' | b'X' => {
                self.state = ParserState::ControlString {
                    saw_escape: false,
                    bytes_seen: 0,
                };
            }
            0x1b => {
                // Consecutive ESC bytes: emit the first immediately and keep waiting on the second.
                out.push_back(emit_key(
                    KeyCode::Esc,
                    KeyModifiers::NONE,
                    KeyEventKind::Press,
                ));
            }
            byte if byte < 0x80 => {
                self.state = ParserState::Ground;
                if let Some(event) = decode_ascii_byte(byte, KeyModifiers::ALT) {
                    out.push_back(event);
                }
            }
            byte => {
                self.state = ParserState::Ground;
                if !self.start_utf8(byte, true) {
                    out.push_back(emit_key(
                        KeyCode::Esc,
                        KeyModifiers::NONE,
                        KeyEventKind::Press,
                    ));
                }
            }
        }
    }

    fn process_csi(&mut self, byte: u8, out: &mut VecDeque<TerminalEvent>) {
        match byte {
            0x30..=0x3f => {
                if let ParserState::Csi {
                    params,
                    intermediates,
                    malformed,
                } = &mut self.state
                {
                    if !intermediates.is_empty() || params.len() >= MAX_CSI_PARAM_BYTES {
                        *malformed = true;
                    } else {
                        params.push(byte);
                    }
                }
            }
            0x20..=0x2f => {
                if let ParserState::Csi {
                    intermediates,
                    malformed,
                    ..
                } = &mut self.state
                {
                    if intermediates.len() >= MAX_CSI_INTERMEDIATE_BYTES {
                        *malformed = true;
                    } else {
                        intermediates.push(byte);
                    }
                }
            }
            0x40..=0x7e => {
                let state = std::mem::take(&mut self.state);
                if let ParserState::Csi {
                    params,
                    intermediates,
                    malformed,
                } = state
                    && !malformed
                {
                    self.dispatch_csi(&params, &intermediates, byte, out);
                }
            }
            0x1b => {
                // New ESC interrupts an incomplete CSI sequence cleanly.
                self.state = ParserState::Escape;
            }
            0x18 | 0x1a => {
                // CAN / SUB abort the current control sequence per ECMA-48.
                self.state = ParserState::Ground;
            }
            byte if byte >= 0x80 => {
                self.state = ParserState::Ground;
                let _ = self.start_utf8(byte, false);
            }
            _ => {
                // Ignore embedded C0 controls inside CSI.
            }
        }
    }

    fn dispatch_csi(
        &mut self,
        params: &[u8],
        intermediates: &[u8],
        final_byte: u8,
        out: &mut VecDeque<TerminalEvent>,
    ) {
        if !intermediates.is_empty() {
            return;
        }
        let Ok(param_str) = std::str::from_utf8(params) else {
            return;
        };

        // SGR mouse reports: CSI < Pb ; Px ; Py M|m
        if let Some(rest) = param_str.strip_prefix('<') {
            if matches!(final_byte, b'M' | b'm')
                && let Some(event) = decode_sgr_mouse(rest, final_byte)
            {
                out.push_back(event);
            }
            return;
        }

        // Ignore private/mode-prefixed CSI sequences (e.g. device attributes).
        if param_str.starts_with(['?', '>', '=']) {
            return;
        }

        match final_byte {
            b'~' => {
                if param_str == "200" {
                    self.state = ParserState::BracketedPaste {
                        buffer: Vec::new(),
                        end_match_len: 0,
                    };
                    return;
                }
                if let Some(event) = decode_csi_tilde(param_str) {
                    out.push_back(event);
                }
            }
            b'u' => {
                if let Some(event) = decode_csi_u(param_str) {
                    out.push_back(event);
                }
            }
            b'A' | b'B' | b'C' | b'D' | b'F' | b'H' | b'P' | b'Q' | b'R' | b'S' | b'Z' => {
                if let Some(event) = decode_csi_cursor_or_fn(param_str, final_byte) {
                    out.push_back(event);
                }
            }
            b'I' | b'O' => {
                // Focus gained / focus lost reports are intentionally ignored.
            }
            _ => {}
        }
    }

    fn process_ss3(&mut self, byte: u8, out: &mut VecDeque<TerminalEvent>) {
        self.state = ParserState::Ground;
        if byte == 0x1b {
            self.state = ParserState::Escape;
            return;
        }
        let code = match byte {
            b'A' => KeyCode::Up,
            b'B' => KeyCode::Down,
            b'C' => KeyCode::Right,
            b'D' => KeyCode::Left,
            b'H' => KeyCode::Home,
            b'F' => KeyCode::End,
            b'P' => KeyCode::F(1),
            b'Q' => KeyCode::F(2),
            b'R' => KeyCode::F(3),
            b'S' => KeyCode::F(4),
            b'M' => KeyCode::Enter,
            b'X' => KeyCode::Char('='),
            _ => return,
        };
        out.push_back(emit_key(code, KeyModifiers::NONE, KeyEventKind::Press));
    }

    fn process_control_string(&mut self, byte: u8) {
        let done = match &mut self.state {
            ParserState::ControlString {
                saw_escape,
                bytes_seen,
            } => {
                if (*saw_escape && byte == b'\\') || matches!(byte, 0x07 | 0x18 | 0x1a) {
                    true
                } else {
                    *saw_escape = byte == 0x1b;
                    *bytes_seen = bytes_seen.saturating_add(1);
                    *bytes_seen >= MAX_CONTROL_STRING_BYTES
                }
            }
            _ => false,
        };
        if done {
            self.state = ParserState::Ground;
        }
    }

    fn process_bracketed_paste(&mut self, byte: u8, out: &mut VecDeque<TerminalEvent>) {
        let finished_bytes = match &mut self.state {
            ParserState::BracketedPaste {
                buffer,
                end_match_len,
            } => {
                if byte == PASTE_END_SEQ[*end_match_len] {
                    *end_match_len += 1;
                    if *end_match_len == PASTE_END_SEQ.len() {
                        Some(std::mem::take(buffer))
                    } else {
                        None
                    }
                } else {
                    if *end_match_len > 0 {
                        append_bounded(buffer, &PASTE_END_SEQ[..*end_match_len]);
                        *end_match_len = 0;
                    }
                    if byte == PASTE_END_SEQ[0] {
                        *end_match_len = 1;
                    } else {
                        append_bounded(buffer, &[byte]);
                    }
                    None
                }
            }
            _ => None,
        };
        if let Some(raw) = finished_bytes {
            self.state = ParserState::Ground;
            let decoded = String::from_utf8_lossy(&raw).into_owned();
            let normalized = crate::text::normalize_line_endings_owned(decoded);
            out.push_back(TerminalEvent::Paste(normalized));
        }
    }
}

fn append_bounded(buffer: &mut Vec<u8>, bytes: &[u8]) {
    let remaining = MAX_PASTE_BYTES.saturating_sub(buffer.len());
    if remaining == 0 {
        return;
    }
    let count = bytes.len().min(remaining);
    buffer.extend_from_slice(&bytes[..count]);
}

fn utf8_sequence_len(lead: u8) -> Option<usize> {
    match lead {
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

fn is_utf8_continuation(byte: u8) -> bool {
    (byte & 0xc0) == 0x80
}

fn emit_key(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> TerminalEvent {
    TerminalEvent::Key(normalize_command_key(KeyEvent::new_with_kind(
        code, modifiers, kind,
    )))
}

fn decode_ascii_byte(byte: u8, extra_mods: KeyModifiers) -> Option<TerminalEvent> {
    let (code, mods) = match byte {
        0x00 => (KeyCode::Char(' '), KeyModifiers::CONTROL | extra_mods),
        0x08 | 0x7f => (KeyCode::Backspace, extra_mods),
        0x09 => (KeyCode::Tab, extra_mods),
        0x0a => (KeyCode::Char('j'), KeyModifiers::CONTROL | extra_mods),
        0x0d => (KeyCode::Enter, extra_mods),
        0x01..=0x1a => {
            let letter = (b'a' + (byte - 1)) as char;
            (KeyCode::Char(letter), KeyModifiers::CONTROL | extra_mods)
        }
        0x1c => (KeyCode::Char('4'), KeyModifiers::CONTROL | extra_mods),
        0x1d => (KeyCode::Char(']'), KeyModifiers::CONTROL | extra_mods),
        0x1e => (KeyCode::Char('6'), KeyModifiers::CONTROL | extra_mods),
        0x1f => (KeyCode::Char('/'), KeyModifiers::CONTROL | extra_mods),
        b'A'..=b'Z' => (
            KeyCode::Char(byte as char),
            KeyModifiers::SHIFT | extra_mods,
        ),
        0x20..=0x7e => (KeyCode::Char(byte as char), extra_mods),
        _ => return None,
    };
    Some(emit_key(code, mods, KeyEventKind::Press))
}

fn decode_csi_modifiers(value: u32) -> KeyModifiers {
    let bits = value.saturating_sub(1);
    let mut modifiers = KeyModifiers::NONE;
    if bits & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    if bits & 8 != 0 {
        modifiers |= KeyModifiers::SUPER;
    }
    if bits & 16 != 0 {
        modifiers |= KeyModifiers::HYPER;
    }
    if bits & 32 != 0 {
        modifiers |= KeyModifiers::META;
    }
    modifiers
}

/// Parses optional CSI modifier & Kitty event-type parameter (`<mod>[:<event_type>]`).
/// Returns `None` for key release events (`event_type == 3`) or malformed values.
fn parse_csi_modifiers_and_kind(param: Option<&str>) -> Option<(KeyModifiers, KeyEventKind)> {
    let Some(param) = param.filter(|value| !value.is_empty()) else {
        return Some((KeyModifiers::NONE, KeyEventKind::Press));
    };
    let mut subparams = param.split(':');
    let mod_part = subparams.next().unwrap_or("");
    let mod_value = if mod_part.is_empty() {
        1
    } else {
        mod_part.parse::<u32>().ok()?
    };
    let event_type = match subparams.next() {
        None | Some("") | Some("1") => KeyEventKind::Press,
        Some("2") => KeyEventKind::Repeat,
        Some("3") => return None,
        Some(_) => return None,
    };
    Some((decode_csi_modifiers(mod_value), event_type))
}

fn decode_csi_cursor_or_fn(param_str: &str, final_byte: u8) -> Option<TerminalEvent> {
    let mut parts = param_str.split(';');
    let first = parts.next().unwrap_or("");
    let second = parts.next();
    if parts.next().is_some() {
        return None;
    }

    if final_byte == b'Z' {
        if !first.is_empty() && first != "1" {
            return None;
        }
        let (mut modifiers, kind) = parse_csi_modifiers_and_kind(second)?;
        modifiers |= KeyModifiers::SHIFT;
        return Some(emit_key(KeyCode::BackTab, modifiers, kind));
    }

    if !first.is_empty() && first != "1" {
        return None;
    }

    let (modifiers, kind) = parse_csi_modifiers_and_kind(second)?;
    let code = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        _ => return None,
    };
    Some(emit_key(code, modifiers, kind))
}

fn decode_csi_tilde(param_str: &str) -> Option<TerminalEvent> {
    let mut parts = param_str.split(';');
    let key_num = parts.next()?.parse::<u32>().ok()?;
    let second = parts.next();
    let third = parts.next();
    if parts.next().is_some() {
        return None;
    }

    // xterm modifyOtherKeys: CSI 27 ; <modifiers> ; <codepoint> ~
    if key_num == 27 {
        let (modifiers, kind) = parse_csi_modifiers_and_kind(second)?;
        let codepoint = third?.parse::<u32>().ok()?;
        let code = decode_unicode_keycode(codepoint, None, None, modifiers)?;
        return Some(emit_key(code, modifiers, kind));
    }

    if third.is_some() {
        return None;
    }

    let (modifiers, kind) = parse_csi_modifiers_and_kind(second)?;
    let code = match key_num {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        11 => KeyCode::F(1),
        12 => KeyCode::F(2),
        13 => KeyCode::F(3),
        14 => KeyCode::F(4),
        15 => KeyCode::F(5),
        17 => KeyCode::F(6),
        18 => KeyCode::F(7),
        19 => KeyCode::F(8),
        20 => KeyCode::F(9),
        21 => KeyCode::F(10),
        23 => KeyCode::F(11),
        24 => KeyCode::F(12),
        _ => return None,
    };
    Some(emit_key(code, modifiers, kind))
}

fn decode_csi_u(param_str: &str) -> Option<TerminalEvent> {
    let mut parts = param_str.split(';');
    let key_part = parts.next()?;
    let mod_part = parts.next();

    let mut key_sub = key_part.split(':');
    let codepoint = key_sub.next()?.parse::<u32>().ok()?;
    let shifted = key_sub
        .next()
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u32>().ok());
    let base = key_sub
        .next()
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u32>().ok());

    let (modifiers, kind) = parse_csi_modifiers_and_kind(mod_part)?;
    let code = decode_unicode_keycode(codepoint, shifted, base, modifiers)?;
    Some(emit_key(code, modifiers, kind))
}

fn decode_unicode_keycode(
    codepoint: u32,
    shifted: Option<u32>,
    base: Option<u32>,
    modifiers: KeyModifiers,
) -> Option<KeyCode> {
    match codepoint {
        9 => {
            if modifiers.contains(KeyModifiers::SHIFT) {
                Some(KeyCode::BackTab)
            } else {
                Some(KeyCode::Tab)
            }
        }
        13 => Some(KeyCode::Enter),
        27 => Some(KeyCode::Esc),
        8 | 127 => Some(KeyCode::Backspace),
        57344..=57454 => decode_kitty_functional_keycode(codepoint),
        _ => {
            if modifiers == KeyModifiers::SHIFT {
                if let Some(shifted_cp) = shifted
                    && let Some(shifted_ch) = char::from_u32(shifted_cp)
                {
                    return Some(KeyCode::Char(shifted_ch));
                }
                if let Some(ch) = char::from_u32(codepoint)
                    && ch.is_ascii_lowercase()
                {
                    return Some(KeyCode::Char(ch.to_ascii_uppercase()));
                }
            }
            let ch = char::from_u32(codepoint)?;
            if modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
                && !ch.is_ascii()
                && let Some(base_cp) = base
                && let Some(base_ch) = char::from_u32(base_cp)
                && base_ch.is_ascii()
            {
                return Some(KeyCode::Char(base_ch));
            }
            Some(KeyCode::Char(ch))
        }
    }
}

fn decode_kitty_functional_keycode(codepoint: u32) -> Option<KeyCode> {
    match codepoint {
        57376..=57398 => Some(KeyCode::F((codepoint - 57376 + 13) as u8)),
        57399..=57408 => Some(KeyCode::Char((b'0' + (codepoint - 57399) as u8) as char)),
        57409 => Some(KeyCode::Char('.')),
        57410 => Some(KeyCode::Char('/')),
        57411 => Some(KeyCode::Char('*')),
        57412 => Some(KeyCode::Char('-')),
        57413 => Some(KeyCode::Char('+')),
        57414 => Some(KeyCode::Enter),
        57415 => Some(KeyCode::Char('=')),
        57417 => Some(KeyCode::Left),
        57418 => Some(KeyCode::Right),
        57419 => Some(KeyCode::Up),
        57420 => Some(KeyCode::Down),
        57421 => Some(KeyCode::PageUp),
        57422 => Some(KeyCode::PageDown),
        57423 => Some(KeyCode::Home),
        57424 => Some(KeyCode::End),
        57425 => Some(KeyCode::Insert),
        57426 => Some(KeyCode::Delete),
        _ => None,
    }
}

fn decode_sgr_mouse(params: &str, final_byte: u8) -> Option<TerminalEvent> {
    let mut parts = params.split(';');
    let cb = parts.next()?.parse::<u16>().ok()?;
    let cx = parts.next()?.parse::<u16>().ok()?;
    let cy = parts.next()?.parse::<u16>().ok()?;
    if parts.next().is_some() {
        return None;
    }

    let mut modifiers = KeyModifiers::NONE;
    if cb & 4 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 8 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 16 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }

    let is_motion = cb & 32 != 0;
    let is_wheel = cb & 64 != 0;
    let button_bits = cb & 0b11;

    let kind = if is_wheel {
        match button_bits {
            0 => MouseEventKind::ScrollUp,
            1 => MouseEventKind::ScrollDown,
            2 => MouseEventKind::ScrollLeft,
            3 => MouseEventKind::ScrollRight,
            _ => return None,
        }
    } else if final_byte == b'm' {
        match button_bits {
            0 => MouseEventKind::Up(MouseButton::Left),
            1 => MouseEventKind::Up(MouseButton::Middle),
            2 => MouseEventKind::Up(MouseButton::Right),
            _ => return None,
        }
    } else if is_motion {
        match button_bits {
            0 => MouseEventKind::Drag(MouseButton::Left),
            1 => MouseEventKind::Drag(MouseButton::Middle),
            2 => MouseEventKind::Drag(MouseButton::Right),
            3 => MouseEventKind::Moved,
            _ => return None,
        }
    } else {
        match button_bits {
            0 => MouseEventKind::Down(MouseButton::Left),
            1 => MouseEventKind::Down(MouseButton::Middle),
            2 => MouseEventKind::Down(MouseButton::Right),
            _ => return None,
        }
    };

    map_mouse_event(MouseEvent {
        kind,
        column: cx.saturating_sub(1),
        row: cy.saturating_sub(1),
        modifiers,
    })
}

#[cfg(test)]
#[path = "vt_input_tests.rs"]
mod tests;
