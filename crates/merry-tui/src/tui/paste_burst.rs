//! Paste-burst coalescing for stdio terminals without native bracketed paste.
//!
//! On Windows, `crossterm` reads Win32 `INPUT_RECORD`s and never emits
//! `Event::Paste`, so pasted `\r`/`\n` arrive as `Enter` keys.
//! [`PasteBurstBuffer`] coalesces rapid keystreams into [`TerminalEvent::Paste`]
//! while preserving typing, fast rolls, `Tab`, repeats, and shortcuts.

use crate::tui::{terminal::TerminalEvent, vt_input::MAX_PASTE_BYTES};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::{Stream, StreamExt};
use std::{collections::VecDeque, io, time::Duration};
use tokio::time::Instant;

type EventItem = io::Result<Option<TerminalEvent>>;

const SINGLE_KEY_HOLD: Duration = Duration::from_millis(8);
const BURST_IDLE: Duration = Duration::from_millis(40);
const MIN_PLAIN_PASTE_LEN: usize = 4;

/// Stateful paste-burst coalescer and ready queue for stdio terminals.
#[derive(Debug, Default)]
pub(crate) struct PasteBurstBuffer {
    enabled: bool,
    max_paste_bytes: usize,
    stream_closed: bool,
    keys: Vec<KeyEvent>,
    raw: String,
    truncated: bool,
    count: usize,
    has_nl: bool,
    deadline: Option<Instant>,
    ready: VecDeque<TerminalEvent>,
}

impl PasteBurstBuffer {
    pub(crate) fn for_stdio() -> Self {
        Self {
            enabled: cfg!(windows),
            max_paste_bytes: MAX_PASTE_BYTES,
            ..Self::default()
        }
    }

    fn is_paste(&self) -> bool {
        self.count >= 2 && (self.has_nl || self.count >= MIN_PLAIN_PASTE_LEN)
    }

    fn push(&mut self, event: TerminalEvent, now: Instant) {
        self.flush_if_expired(now);
        if let TerminalEvent::Key(key) = event
            && let Some((ch, is_nl)) = classify_paste_key(key, self.count > 0, self.is_paste())
        {
            self.count = self.count.saturating_add(1);
            self.has_nl |= is_nl;
            let hold = if self.is_paste() {
                BURST_IDLE
            } else {
                SINGLE_KEY_HOLD
            };
            self.deadline = Some(now + hold);
            if !self.truncated && self.raw.len() + ch.len_utf8() <= self.max_paste_bytes {
                self.raw.push(ch);
            } else {
                self.truncated = true;
            }
            if self.is_paste() {
                self.keys.clear();
            } else {
                self.keys.push(key);
            }
            return;
        }
        self.flush();
        self.ready.push_back(event);
    }

    fn flush_if_expired(&mut self, now: Instant) {
        if self.deadline.is_some_and(|d| now >= d) {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.count == 0 {
            return;
        }
        let is_paste = self.is_paste();
        let (raw, keys) = (
            std::mem::take(&mut self.raw),
            std::mem::take(&mut self.keys),
        );
        (self.count, self.has_nl, self.truncated, self.deadline) = (0, false, false, None);
        if is_paste {
            let text = crate::text::normalize_line_endings_owned(raw);
            self.ready.push_back(TerminalEvent::Paste(text));
        } else {
            self.ready.extend(keys.into_iter().map(TerminalEvent::Key));
        }
    }

    /// Awaits the next ready [`TerminalEvent`] from `stream` (cancellation-safe).
    pub(crate) async fn next_event<S: Stream<Item = EventItem> + Unpin>(
        &mut self,
        stream: &mut S,
    ) -> EventItem {
        loop {
            self.flush_if_expired(Instant::now());
            if let Some(ev) = self.ready.pop_front() {
                return Ok(Some(ev));
            }
            if self.stream_closed {
                return Ok(None);
            }
            let deadline = self.deadline;
            tokio::select! {
                biased;
                maybe = stream.next() => {
                    let Some(res) = maybe else {
                        self.stream_closed = true;
                        self.flush();
                        return Ok(self.ready.pop_front());
                    };
                    if let Some(ev) = res? {
                        if !self.enabled { return Ok(Some(ev)); }
                        self.push(ev, Instant::now());
                    }
                }
                _ = async { if let Some(d) = deadline { tokio::time::sleep_until(d).await; } },
                    if deadline.is_some() => self.flush(),
            }
        }
    }

    /// Drains up to `max` already-queued events without awaiting I/O.
    pub(crate) fn drain_queued(
        &mut self,
        max: usize,
        mut next: impl FnMut() -> EventItem,
    ) -> io::Result<Vec<TerminalEvent>> {
        let mut out = Vec::new();
        self.flush_if_expired(Instant::now());
        let (max_pulls, mut pulls) = (max.saturating_mul(4).max(16), 0);
        while out.len() < max {
            if let Some(ev) = self.ready.pop_front() {
                out.push(ev);
            } else if pulls < max_pulls
                && let Some(ev) = next()?
            {
                pulls += 1;
                if self.enabled {
                    self.push(ev, Instant::now());
                } else {
                    out.push(ev);
                }
            } else {
                break;
            }
        }
        Ok(out)
    }
}

fn classify_paste_key(key: KeyEvent, in_burst: bool, in_paste: bool) -> Option<(char, bool)> {
    let mods = key.modifiers;
    if key.kind != KeyEventKind::Press
        || mods.intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
    {
        return None;
    }
    match key.code {
        KeyCode::Enter if mods.is_empty() || (in_burst && mods == KeyModifiers::CONTROL) => {
            Some(('\r', true))
        }
        KeyCode::Tab if in_paste && mods.is_empty() => Some(('\t', false)),
        KeyCode::Char('j' | 'J') if in_burst && mods == KeyModifiers::CONTROL => Some(('\n', true)),
        KeyCode::Char(ch) if !ch.is_control() => (!mods
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            || mods.contains(KeyModifiers::CONTROL | KeyModifiers::ALT))
        .then_some((ch, false)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TerminalEvent::{Key, Paste, Resize};
    use crossterm::event::{KeyCode as C, KeyModifiers as M};
    use futures_util::stream::poll_fn;
    use std::task::Poll;
    use tokio::sync::mpsc;

    type Ev = TerminalEvent;
    const ALTGR: M = M::CONTROL.union(M::ALT);
    fn buf(enabled: bool) -> PasteBurstBuffer {
        PasteBurstBuffer {
            enabled,
            ..PasteBurstBuffer::for_stdio()
        }
    }
    fn km(c: C, m: M) -> Ev {
        Key(KeyEvent::new(c, m))
    }
    fn ch(c: char) -> Ev {
        km(C::Char(c), M::NONE)
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    fn feed(b: &mut PasteBurstBuffer, t0: Instant, step: u64, evs: &[Ev], w: Duration) -> Vec<Ev> {
        for (i, ev) in evs.iter().enumerate() {
            b.push(ev.clone(), t0 + ms(i as u64 * step));
        }
        b.flush_if_expired(t0 + ms(evs.len().saturating_sub(1) as u64 * step) + w);
        b.ready.drain(..).collect()
    }
    fn strict(items: impl Into<VecDeque<EventItem>>) -> impl Stream<Item = EventItem> + Unpin {
        let (mut q, mut ended) = (items.into(), false);
        poll_fn(move |_| {
            assert!(!ended, "non-fused stream polled after EOF");
            Poll::Ready(q.pop_front().or_else(|| {
                ended = true;
                None
            }))
        })
    }

    #[tokio::test(start_paused = true)]
    async fn disabled_passthrough_and_drain_queued_overflow() {
        let (mut unix, enter) = (buf(false), km(C::Enter, M::NONE));
        let mut s = strict([Ok(None), Ok(Some(ch('a'))), Ok(Some(enter.clone()))]);
        for exp in [Some(ch('a')), Some(enter.clone()), None, None] {
            assert_eq!(unix.next_event(&mut s).await.unwrap(), exp);
        }
        let mut q = VecDeque::from([ch('x'), Resize]);
        let a = unix.drain_queued(1, || Ok(q.pop_front())).unwrap();
        let c = unix.drain_queued(4, || Ok(q.pop_front())).unwrap();
        assert_eq!((a, c), (vec![ch('x')], vec![Resize]));

        let mut win = buf(true);
        let mut os = VecDeque::from([Resize, ch('x'), enter, ch('y')]);
        let got = win.drain_queued(16, || Ok(os.pop_front())).unwrap();
        assert_eq!(got, [Resize]);
        assert!(win.deadline.is_some());
        win.flush();
        win.push(Resize, Instant::now());
        let first = win.drain_queued(1, || Ok(None)).unwrap();
        let rest = win.drain_queued(4, || Ok(None)).unwrap();
        assert_eq!((first, rest), (vec![Paste("x\ny".into())], vec![Resize]));
    }

    #[test]
    fn normalizes_multiline_crlf_altgr_tab_and_control_enter_pastes() {
        let (e, cj, ce) = (
            km(C::Enter, M::NONE),
            km(C::Char('j'), M::CONTROL),
            km(C::Enter, M::CONTROL),
        );
        let crlf = [ch('h'), ch('i'), e.clone(), cj];
        let (lb, rb, tab) = (
            km(C::Char('{'), ALTGR),
            km(C::Char('}'), ALTGR),
            km(C::Tab, M::NONE),
        );
        let altgr = [lb, ce, tab, ch('你'), e.clone(), rb];
        for (evs, exp) in [
            (&[ch('a'), e.clone(), ch('b')][..], "a\nb"),
            (&[e.clone(), ch('x')], "\nx"),
            (&[ch('a'), e.clone()], "a\n"),
            (&[e.clone(), e], "\n\n"),
            (&crlf, "hi\n"),
            (&altgr, "{\n\t你\n}"),
        ] {
            let got = feed(&mut buf(true), Instant::now(), 1, evs, BURST_IDLE);
            assert_eq!(got, [Paste(exp.into())]);
        }
    }

    #[test]
    fn preserves_typing_ime_rolls_tab_repeats_and_shortcuts() {
        let (mut b, t0, enter) = (buf(true), Instant::now(), km(C::Enter, M::NONE));
        let roll = feed(&mut b, t0, 12, &[ch('j'), enter.clone()], SINGLE_KEY_HOLD);
        assert_eq!(roll, [ch('j'), enter.clone()]);
        let tab = km(C::Tab, M::NONE);
        let seq = [ch('/'), ch('s'), ch('e'), tab.clone(), tab];
        assert_eq!(feed(&mut b, t0 + ms(100), 2, &seq, Duration::ZERO), seq);

        let t2 = t0 + ms(200);
        for c in "帮我看看这个".chars() {
            b.push(ch(c), t2);
        }
        let e = km(C::Enter, M::NONE);
        let ime = feed(&mut b, t2 + ms(45), 0, &[e], SINGLE_KEY_HOLD);
        assert_eq!(ime, [Paste("帮我看看这个".into()), enter]);

        let t3 = t0 + ms(400);
        let jj = feed(&mut b, t3, 4, &[ch('j'), ch('j')], SINGLE_KEY_HOLD);
        let rep = Key(KeyEvent::new_with_kind(
            C::Char('j'),
            M::NONE,
            KeyEventKind::Repeat,
        ));
        let (se, cj, esc) = (
            km(C::Enter, M::SHIFT),
            km(C::Char('j'), M::CONTROL),
            km(C::Esc, M::NONE),
        );
        let extras = [rep, se, cj, esc];
        let got = feed(&mut b, t3 + ms(80), 0, &extras, Duration::ZERO);
        assert_eq!((jj, got), (vec![ch('j'), ch('j')], extras.to_vec()));
    }

    #[test]
    fn merges_chunked_paste_and_truncates_cleanly_at_utf8_boundary() {
        let (mut b, mut now, enter) = (buf(true), Instant::now(), km(C::Enter, M::NONE));
        for _ in 0..3 {
            for c in "abcd".chars() {
                b.push(ch(c), now);
            }
            now += ms(30);
        }
        let got = feed(&mut b, now, 0, &[km(C::Enter, M::NONE)], BURST_IDLE);
        assert_eq!(got, [Paste("abcdabcdabcd\n".into())]);

        let mut cap = buf(true);
        cap.max_paste_bytes = 4;
        let evs = [ch('a'), ch('b'), ch('中'), ch('c'), ch('d'), enter];
        let got = feed(&mut cap, now, 1, &evs, BURST_IDLE);
        assert_eq!(got, [Paste("ab".into())]);
    }

    #[tokio::test(start_paused = true)]
    async fn async_next_event_handles_cancel_ignored_none_errors_and_strict_eof() {
        let (mut s, mut b) = (strict([Ok(Some(ch('a'))), Ok(Some(ch('b')))]), buf(true));
        for exp in [Some(ch('a')), Some(ch('b')), None] {
            assert_eq!(b.next_event(&mut s).await.unwrap(), exp);
        }

        let (tx, mut rx) = mpsc::unbounded_channel();
        let (mut s, mut b, start) = (poll_fn(|cx| rx.poll_recv(cx)), buf(true), Instant::now());
        tx.send(Ok(Some(ch('a')))).unwrap();
        tx.send(Ok(Some(km(C::Enter, M::NONE)))).unwrap();
        tokio::select! {
            biased;
            _ = tokio::time::sleep(ms(15)) => {}
            _ = b.next_event(&mut s) => panic!("must not flush early"),
        }
        let deadline = b.deadline.unwrap();
        tx.send(Ok(None)).unwrap();
        let ev = b.next_event(&mut s).await.unwrap();
        assert_eq!(ev, Some(Paste("a\n".into())));
        assert_eq!(Instant::now() - start, deadline - start);

        let mut err = strict([Err(io::Error::new(io::ErrorKind::BrokenPipe, "boom"))]);
        let kind = b.next_event(&mut err).await.unwrap_err().kind();
        assert_eq!(kind, io::ErrorKind::BrokenPipe);
    }
}
