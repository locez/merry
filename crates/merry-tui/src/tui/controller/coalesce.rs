//! Coalescing for queued terminal events (wheel bursts, mouse drags/moves, resizes).

use crate::tui::terminal::TerminalEvent;
use ratatui::layout::Position;

/// Terminals such as Ghostty default to `mouse-scroll-multiplier = 3`, sending
/// 3-4 wheel sequences per physical detent. Bursts up to this size map to one
/// configured notch so a single wheel click does not jump 15-20 lines.
const WHEEL_BURST_NOTCH_EVENTS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui::controller) enum CoalescedTerminalEvent {
    Event(TerminalEvent),
    MouseScroll {
        position: Position,
        up: bool,
        lines: usize,
    },
}

/// Coalesces already-queued wheel bursts, mouse drags, and resize events within
/// one event-loop batch while preserving ordering around keys, clicks, and pastes.
pub(in crate::tui::controller) fn coalesce_terminal_events(
    events: Vec<TerminalEvent>,
    wheel_lines: usize,
) -> Vec<CoalescedTerminalEvent> {
    let wheel_lines = wheel_lines.max(1);
    let mut out: Vec<CoalescedTerminalEvent> = Vec::with_capacity(events.len());
    let mut index = 0;

    while index < events.len() {
        match &events[index] {
            TerminalEvent::MouseScrollUp(_) | TerminalEvent::MouseScrollDown(_) => {
                let mut net: isize = 0;
                let mut last_position = Position::default();
                while index < events.len() {
                    match events[index] {
                        TerminalEvent::MouseScrollUp(position) => {
                            net = net.saturating_add(1);
                            last_position = position;
                            index += 1;
                        }
                        TerminalEvent::MouseScrollDown(position) => {
                            net = net.saturating_sub(1);
                            last_position = position;
                            index += 1;
                        }
                        _ => break,
                    }
                }
                let magnitude = net.unsigned_abs();
                if magnitude > 0 {
                    let lines = if magnitude <= WHEEL_BURST_NOTCH_EVENTS {
                        wheel_lines
                    } else {
                        wheel_lines
                            .saturating_add(magnitude - WHEEL_BURST_NOTCH_EVENTS)
                            .min(wheel_lines.saturating_mul(4))
                    };
                    out.push(CoalescedTerminalEvent::MouseScroll {
                        position: last_position,
                        up: net > 0,
                        lines,
                    });
                }
            }
            TerminalEvent::Mouse(
                mouse @ (crate::tui::text_interaction::MouseInput::Drag(_)
                | crate::tui::text_interaction::MouseInput::Move(_)),
            ) => {
                let kind = std::mem::discriminant(mouse);
                let mut latest = events[index].clone();
                index += 1;
                while let Some(TerminalEvent::Mouse(next)) = events.get(index)
                    && std::mem::discriminant(next) == kind
                {
                    latest = events[index].clone();
                    index += 1;
                }
                out.push(CoalescedTerminalEvent::Event(latest));
            }
            TerminalEvent::Resize => {
                index += 1;
                while index < events.len() && matches!(events[index], TerminalEvent::Resize) {
                    index += 1;
                }
                out.push(CoalescedTerminalEvent::Event(TerminalEvent::Resize));
            }
            _ => {
                out.push(CoalescedTerminalEvent::Event(events[index].clone()));
                index += 1;
            }
        }
    }

    out
}
