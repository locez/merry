//! Shared TUI motion primitives: constant-velocity horizontal liquid shimmer,
//! continuous multi-stop gradient flows (`Running` purple-pink ribbon and
//! `Merry` blue-purple-pink-white prism), downward optical-pulse vertical
//! rails, and streaming caret breathing.
//!
//! All animations derive from a single injectable [`MotionClock`] so frame
//! rendering stays deterministic under unit tests and honors `[tui] animations`.

use crate::tui::theme::{
    DARK_MERRY_IDLE_STOPS, DARK_MERRY_PRISM_STOPS, DARK_RUNNING_FLOW_STOPS,
    DARK_SHIMMER_DIM_TARGET, DARK_SHIMMER_HIGHLIGHT, LIGHT_MERRY_IDLE_STOPS,
    LIGHT_MERRY_PRISM_STOPS, LIGHT_RUNNING_FLOW_STOPS, LIGHT_SHIMMER_DIM_TARGET,
    LIGHT_SHIMMER_HIGHLIGHT, SemanticColor, ThemeMotionMode, TuiTheme, blend_color,
};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

/// Active-run refresh period (~30 fps) paired with DECSET 2026 sync updates.
pub(crate) const ACTIVE_MOTION_INTERVAL: Duration = Duration::from_millis(33);

/// Relaxed horizontal drift speed and wide silk wavelength for `Running` commands.
pub(crate) const RUNNING_FLOW_CHARS_PER_SEC: f32 = 22.0;
pub(crate) const RUNNING_FLOW_WAVELENGTH: f32 = 48.0;

/// Horizontal shimmer velocity (chars/sec) for `Merry Working…` and `Thinking…`.
const SHIMMER_CHARS_PER_SEC: f32 = 46.0;
const SHIMMER_BAND_WIDTH: f32 = 6.5;
const SHIMMER_REST_CHARS: f32 = 4.0;
const BRAND_FLOW_WAVELENGTH: f32 = 24.0;

/// Running command sheen blend bounds over `command_style` syntax colors.
const SHEEN_TROUGH_ALPHA: f32 = 0.15;
const SHEEN_CREST_DELTA: f32 = 0.35;

/// Downward vertical pulse speed (rows/sec) for multi-row live Thinking rails.
/// Fast enough (~12.5 rows/sec) that 30fps luminance interpolation feels fluid
/// rather than stepping cell-by-cell.
const RAIL_ROWS_PER_SEC: f32 = 12.5;
const RAIL_LEAD_ROWS: f32 = 1.1;
const RAIL_TAIL_ROWS: f32 = 2.8;
const RAIL_REST_ROWS: f32 = 0.6;

/// Monotonic millisecond clock powering every animated visual cue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MotionClock {
    millis: u64,
}

impl MotionClock {
    pub(crate) fn now() -> Self {
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        let elapsed = ORIGIN.get_or_init(Instant::now).elapsed().as_millis();
        Self {
            millis: u64::try_from(elapsed).unwrap_or(u64::MAX),
        }
    }

    #[cfg(test)]
    pub(crate) const fn from_millis(millis: u64) -> Self {
        Self { millis }
    }

    pub(crate) const fn millis(self) -> u64 {
        self.millis
    }

    /// Fractional phase in `[0.0, 1.0)` computed with integer modulo first so
    /// large timestamps never lose precision when converted to `f32`.
    fn phase(self, period_ms: u64) -> f32 {
        let period = period_ms.max(1);
        ((self.millis % period) as f32) / (period as f32)
    }
}

/// Returns the active Braille spinner glyph for `elapsed`.
pub(crate) fn spinner_glyph(elapsed: Duration) -> &'static str {
    const FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
    let index = (elapsed.as_millis() / 65) as usize % FRAMES.len();
    FRAMES[index]
}

/// Applies a crisp horizontal flowing spotlight across plain text at the shared
/// constant character velocity, honoring the active theme's [`ThemeMotionMode`].
pub(crate) fn shimmer_text(
    text: &str,
    base_style: Style,
    mode: ThemeMotionMode,
    clock: MotionClock,
    enabled: bool,
) -> Vec<Span<'static>> {
    if !enabled || text.is_empty() {
        return vec![Span::styled(text.to_owned(), base_style)];
    }
    shimmer_styled_spans(
        vec![Span::styled(text.to_owned(), base_style)],
        mode,
        clock,
        enabled,
    )
}

/// Sweeps a smooth horizontal spotlight across pre-styled spans at a constant
/// character velocity (`SHIMMER_CHARS_PER_SEC`). Under [`ThemeMotionMode::AnsiSafe`],
/// modulates `BOLD`/`DIM` without ever calling `blend_color`.
pub(crate) fn shimmer_styled_spans(
    spans: Vec<Span<'static>>,
    mode: ThemeMotionMode,
    clock: MotionClock,
    enabled: bool,
) -> Vec<Span<'static>> {
    if !enabled {
        return spans;
    }
    let total_chars: usize = spans.iter().map(|span| span.content.chars().count()).sum();
    if total_chars == 0 {
        return spans;
    }

    let sweep_chars = (total_chars as f32) + SHIMMER_BAND_WIDTH * 2.0;
    let cycle_chars = sweep_chars + SHIMMER_REST_CHARS;
    let period_ms = ((cycle_chars / SHIMMER_CHARS_PER_SEC) * 1_000.0)
        .round()
        .max(1.0) as u64;
    let center = clock.phase(period_ms) * cycle_chars - SHIMMER_BAND_WIDTH;

    let mut out = Vec::with_capacity(total_chars.min(128));
    let mut char_index: usize = 0;
    let (highlight, dim_target) = match mode {
        ThemeMotionMode::LightRgb => (LIGHT_SHIMMER_HIGHLIGHT, LIGHT_SHIMMER_DIM_TARGET),
        ThemeMotionMode::DarkRgb | ThemeMotionMode::AnsiSafe => {
            (DARK_SHIMMER_HIGHLIGHT, DARK_SHIMMER_DIM_TARGET)
        }
    };

    for span in spans {
        let resting_fg = (mode != ThemeMotionMode::AnsiSafe)
            .then(|| blend_color(span.style.fg.unwrap_or(highlight), dim_target, 0.24));
        for ch in span.content.chars() {
            let intensity = shimmer_intensity(char_index as f32, center);
            let style = match resting_fg {
                None if intensity > 0.45 => span.style.add_modifier(Modifier::BOLD),
                None if intensity <= 0.04 => span.style.add_modifier(Modifier::DIM),
                None => span.style,
                Some(rest) if intensity > 0.04 => {
                    let lifted = span
                        .style
                        .fg(blend_color(rest, highlight, intensity * 0.92));
                    if intensity > 0.45 {
                        lifted.add_modifier(Modifier::BOLD)
                    } else {
                        lifted
                    }
                }
                Some(rest) => span.style.fg(rest),
            };
            out.push(Span::styled(ch.to_string(), style));
            char_index += 1;
        }
    }

    merge_adjacent_spans(out)
}

/// Flows a luminous running-command sheen across wrapped lines, preserving each
/// token's `command_style` hue (`alpha` ~0.15 in trough, ~0.50 at crest) on RGB
/// themes and using `BOLD`/`DIM` waves on [`ThemeMotionMode::AnsiSafe`].
pub(crate) fn flow_running_lines(
    lines: Vec<Line<'static>>,
    theme: &TuiTheme,
    clock: MotionClock,
    enabled: bool,
) -> Vec<Line<'static>> {
    if !enabled {
        return lines;
    }
    let mut offset = 0usize;
    let dim_muted = theme.color(SemanticColor::Muted);
    let fallback_fg = theme
        .color(SemanticColor::Assistant)
        .unwrap_or(Color::Reset);
    lines
        .into_iter()
        .map(|line| {
            let line_chars: usize = line.spans.iter().map(|s| s.content.chars().count()).sum();
            let spans = flow_wave_spans(
                line.spans,
                WaveSpec {
                    mode: theme.motion_mode(),
                    stops: running_flow_stops(theme.motion_mode()),
                    wavelength: RUNNING_FLOW_WAVELENGTH,
                    chars_per_sec: RUNNING_FLOW_CHARS_PER_SEC,
                    start_col: offset,
                    dim_muted,
                    sheen_fallback_fg: Some(fallback_fg),
                },
                clock,
            );
            offset = offset.saturating_add(line_chars);
            Line::from(spans)
        })
        .collect()
}

/// Flows a running-activity ribbon across a single row of spans (subagent cards,
/// task dock rows), honoring the active theme's [`ThemeMotionMode`].
pub(crate) fn flow_running_spans(
    spans: Vec<Span<'static>>,
    theme: &TuiTheme,
    dim_muted: Option<Color>,
    clock: MotionClock,
    enabled: bool,
) -> Vec<Span<'static>> {
    if !enabled {
        return spans;
    }
    flow_wave_spans(
        spans,
        WaveSpec {
            mode: theme.motion_mode(),
            stops: running_flow_stops(theme.motion_mode()),
            wavelength: RUNNING_FLOW_WAVELENGTH,
            chars_per_sec: RUNNING_FLOW_CHARS_PER_SEC,
            start_col: 0,
            dim_muted,
            sheen_fallback_fg: None,
        },
        clock,
    )
}

struct WaveSpec {
    mode: ThemeMotionMode,
    stops: &'static [Color],
    wavelength: f32,
    chars_per_sec: f32,
    start_col: usize,
    dim_muted: Option<Color>,
    sheen_fallback_fg: Option<Color>,
}

fn running_flow_stops(mode: ThemeMotionMode) -> &'static [Color] {
    match mode {
        ThemeMotionMode::LightRgb => LIGHT_RUNNING_FLOW_STOPS,
        ThemeMotionMode::DarkRgb | ThemeMotionMode::AnsiSafe => DARK_RUNNING_FLOW_STOPS,
    }
}

fn flow_wave_spans(
    spans: Vec<Span<'static>>,
    spec: WaveSpec,
    clock: MotionClock,
) -> Vec<Span<'static>> {
    let wave = spec.wavelength.max(1.0);
    let speed = spec.chars_per_sec.max(1.0);
    let period_ms = ((wave / speed) * 1_000.0).round().max(1.0) as u64;
    let shift = clock.phase(period_ms);

    if spec.mode != ThemeMotionMode::AnsiSafe && spec.stops.is_empty() {
        return spans;
    }

    let total_chars: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let mut out = Vec::with_capacity(total_chars.min(128));
    let mut col = spec.start_col;

    for span in spans {
        let is_muted = spec.dim_muted.is_some() && span.style.fg == spec.dim_muted;
        for ch in span.content.chars() {
            let phase = ((col as f32 / wave) - shift).rem_euclid(1.0);
            let crest = 0.5 - 0.5 * (phase * std::f32::consts::TAU).cos();
            let style = if ch.is_whitespace() {
                span.style
            } else if spec.mode == ThemeMotionMode::AnsiSafe {
                if crest >= 0.65 {
                    span.style.add_modifier(Modifier::BOLD)
                } else if crest <= 0.20 {
                    span.style.add_modifier(Modifier::DIM)
                } else {
                    span.style
                }
            } else {
                let wave_color = sample_cyclic_gradient(spec.stops, phase);
                let fg = if let Some(muted) = spec.dim_muted.filter(|_| is_muted) {
                    blend_color(muted, wave_color, 0.25)
                } else if let Some(fallback_fg) = spec.sheen_fallback_fg {
                    let alpha = SHEEN_TROUGH_ALPHA + SHEEN_CREST_DELTA * crest;
                    blend_color(span.style.fg.unwrap_or(fallback_fg), wave_color, alpha)
                } else {
                    wave_color
                };
                span.style.fg(fg)
            };
            out.push(Span::styled(ch.to_string(), style));
            col += 1;
        }
    }

    merge_adjacent_spans(out)
}

/// Computes the glyph and color for one cell of a downward-flowing vertical
/// Thinking rail.
///
/// Keeps a uniform thin hairline (`│`) across every row and animates through
/// color luminance on RGB themes or `BOLD`/`DIM` waves on [`ThemeMotionMode::AnsiSafe`].
pub(crate) fn flow_rail_cell(
    row: u16,
    total_rows: u16,
    (base, accent, trail): (Color, Color, Color),
    mode: ThemeMotionMode,
    clock: MotionClock,
    enabled: bool,
) -> (&'static str, Style) {
    if !enabled {
        return ("│", Style::default().fg(accent));
    }
    let span = f32::from(total_rows.max(2));
    let cycle_rows = span + RAIL_LEAD_ROWS + RAIL_TAIL_ROWS + RAIL_REST_ROWS;
    let period_ms = ((cycle_rows / RAIL_ROWS_PER_SEC) * 1_000.0)
        .round()
        .max(1.0) as u64;
    let head = clock.phase(period_ms) * cycle_rows - RAIL_LEAD_ROWS;
    // Positive `delta` means `head` has already passed `row` (trailing wake).
    let delta = head - f32::from(row);

    let intensity = if delta < 0.0 {
        let ahead = -delta;
        if ahead >= RAIL_LEAD_ROWS {
            0.0
        } else {
            let ratio = ahead / RAIL_LEAD_ROWS;
            let c = (ratio * std::f32::consts::FRAC_PI_2).cos();
            c * c
        }
    } else if delta < RAIL_TAIL_ROWS {
        let decay = 1.0 - (delta / RAIL_TAIL_ROWS);
        decay * decay
    } else {
        0.0
    };

    if mode == ThemeMotionMode::AnsiSafe {
        let style = if intensity >= 0.72 {
            Style::default().fg(accent).add_modifier(Modifier::BOLD)
        } else if intensity >= 0.25 {
            Style::default().fg(trail)
        } else {
            Style::default().fg(base).add_modifier(Modifier::DIM)
        };
        return ("│", style);
    }

    let highlight = match mode {
        ThemeMotionMode::LightRgb => LIGHT_SHIMMER_HIGHLIGHT,
        ThemeMotionMode::DarkRgb | ThemeMotionMode::AnsiSafe => DARK_SHIMMER_HIGHLIGHT,
    };

    let color = if intensity >= 0.72 {
        let t = (intensity - 0.72) / 0.28;
        blend_color(accent, highlight, 0.35 + t * 0.65)
    } else if intensity >= 0.25 {
        let t = (intensity - 0.25) / 0.47;
        blend_color(trail, accent, t)
    } else if intensity > 0.02 {
        blend_color(base, trail, intensity / 0.25)
    } else {
        base
    };

    ("│", Style::default().fg(color))
}

/// Renders Merry's idle brand mark (`Merry  `) with its theme-calibrated prism
/// gradient (or bold ANSI accent under [`ThemeMotionMode::AnsiSafe`]).
pub(crate) fn brand_idle_spans(theme: &TuiTheme) -> Vec<Span<'static>> {
    let mut spans = static_brand_word(theme);
    spans.push(Span::styled("  ", status_bg_style(theme)));
    spans
}

/// Renders the unified active brand + phase phrase (`Merry Working…`,
/// `Merry Thinking…`, `Merry Responding…`) with a continuous theme-calibrated
/// prism wave (or `BOLD`/`DIM` pulse under [`ThemeMotionMode::AnsiSafe`]).
pub(crate) fn brand_status_spans(
    phase: &str,
    theme: &TuiTheme,
    clock: MotionClock,
    enabled: bool,
) -> Vec<Span<'static>> {
    let focus = theme
        .color(SemanticColor::Focus)
        .unwrap_or(Color::LightMagenta);
    let bg = status_bg_style(theme);

    if !enabled {
        let mut spans = static_brand_word(theme);
        spans.push(Span::styled(" ", bg));
        spans.push(Span::styled(
            phase.to_owned(),
            bg.fg(focus).add_modifier(Modifier::BOLD),
        ));
        return spans;
    }

    let base_style = if theme.motion_mode() == ThemeMotionMode::AnsiSafe {
        bg.fg(focus)
    } else {
        bg.add_modifier(Modifier::BOLD)
    };
    let stops = match theme.motion_mode() {
        ThemeMotionMode::LightRgb => LIGHT_MERRY_PRISM_STOPS,
        ThemeMotionMode::DarkRgb | ThemeMotionMode::AnsiSafe => DARK_MERRY_PRISM_STOPS,
    };
    flow_wave_spans(
        vec![
            Span::styled("Merry ".to_owned(), base_style),
            Span::styled(phase.to_owned(), base_style),
        ],
        WaveSpec {
            mode: theme.motion_mode(),
            stops,
            wavelength: BRAND_FLOW_WAVELENGTH,
            chars_per_sec: SHIMMER_CHARS_PER_SEC,
            start_col: 0,
            dim_muted: None,
            sheen_fallback_fg: None,
        },
        clock,
    )
}

fn status_bg_style(theme: &TuiTheme) -> Style {
    theme
        .bg_color(SemanticColor::StatusBackground)
        .map_or_else(Style::default, |color| Style::default().bg(color))
}

fn static_brand_word(theme: &TuiTheme) -> Vec<Span<'static>> {
    let bg = status_bg_style(theme);
    match theme.motion_mode() {
        ThemeMotionMode::AnsiSafe => {
            let accent = theme
                .color(SemanticColor::Status)
                .or_else(|| theme.color(SemanticColor::Focus))
                .unwrap_or(Color::LightMagenta);
            vec![Span::styled(
                "Merry",
                bg.fg(accent).add_modifier(Modifier::BOLD),
            )]
        }
        ThemeMotionMode::LightRgb => static_gradient_text(
            "Merry",
            LIGHT_MERRY_IDLE_STOPS,
            bg.add_modifier(Modifier::BOLD),
        ),
        ThemeMotionMode::DarkRgb => static_gradient_text(
            "Merry",
            DARK_MERRY_IDLE_STOPS,
            bg.add_modifier(Modifier::BOLD),
        ),
    }
}

fn static_gradient_text(text: &str, stops: &[Color], base_style: Style) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let denom = chars.len().saturating_sub(1).max(1) as f32;
    let spans = chars
        .into_iter()
        .enumerate()
        .map(|(index, ch)| {
            let color = sample_linear_gradient(stops, index as f32 / denom);
            Span::styled(ch.to_string(), base_style.fg(color))
        })
        .collect();
    merge_adjacent_spans(spans)
}

fn sample_linear_gradient(stops: &[Color], t: f32) -> Color {
    if stops.is_empty() {
        return Color::White;
    }
    if stops.len() == 1 {
        return stops[0];
    }
    let clamped = t.clamp(0.0, 1.0);
    let scaled = clamped * ((stops.len() - 1) as f32);
    let index = (scaled.floor() as usize).min(stops.len() - 2);
    let frac = scaled - (index as f32);
    blend_color(stops[index], stops[index + 1], frac)
}

fn sample_cyclic_gradient(stops: &[Color], phase: f32) -> Color {
    if stops.is_empty() {
        return Color::White;
    }
    if stops.len() == 1 {
        return stops[0];
    }
    let wrapped = phase.rem_euclid(1.0);
    let scaled = wrapped * (stops.len() as f32);
    let index = (scaled.floor() as usize) % stops.len();
    let next = (index + 1) % stops.len();
    let frac = scaled - scaled.floor();
    let smooth = frac * frac * (3.0 - 2.0 * frac);
    blend_color(stops[index], stops[next], smooth)
}

fn shimmer_intensity(position: f32, center: f32) -> f32 {
    let distance = (position - center).abs();
    if distance >= SHIMMER_BAND_WIDTH {
        return 0.0;
    }
    let ratio = distance / SHIMMER_BAND_WIDTH;
    let cosine = (ratio * std::f32::consts::FRAC_PI_2).cos();
    cosine * cosine
}

fn merge_adjacent_spans(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let mut merged: Vec<Span<'static>> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = merged.last_mut()
            && last.style == span.style
        {
            let mut combined = last.content.clone().into_owned();
            combined.push_str(span.content.as_ref());
            last.content = combined.into();
        } else {
            merged.push(span);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shimmer_preserves_exact_text_and_varies_across_clock_ticks() {
        let base = Style::default().fg(Color::White);
        let a = shimmer_text(
            "cargo test --workspace",
            base,
            ThemeMotionMode::DarkRgb,
            MotionClock::from_millis(120),
            true,
        );
        let b = shimmer_text(
            "cargo test --workspace",
            base,
            ThemeMotionMode::DarkRgb,
            MotionClock::from_millis(450),
            true,
        );
        let plain_a: String = a.iter().map(|span| span.content.as_ref()).collect();
        let plain_b: String = b.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(plain_a, "cargo test --workspace");
        assert_eq!(plain_b, "cargo test --workspace");
        assert_ne!(a, b);
    }

    #[test]
    fn large_timestamps_keep_subsecond_color_precision_without_f32_stalling() {
        let epoch_ms = 1_795_188_691_681_u64;

        let shimmer_frames: Vec<_> = (0..10)
            .map(|step| {
                shimmer_text(
                    "Running sleep 60",
                    Style::default().fg(Color::LightCyan),
                    ThemeMotionMode::DarkRgb,
                    MotionClock::from_millis(epoch_ms + step * 120),
                    true,
                )
            })
            .collect();
        assert!(
            shimmer_frames
                .iter()
                .any(|frame| frame != &shimmer_frames[0]),
            "shimmer color must advance smoothly even on large u64 clocks"
        );

        let rail_states: Vec<_> = (0..10)
            .map(|step| {
                flow_rail_cell(
                    1,
                    4,
                    (Color::DarkGray, Color::LightMagenta, Color::LightCyan),
                    ThemeMotionMode::DarkRgb,
                    MotionClock::from_millis(epoch_ms + step * 120),
                    true,
                )
            })
            .collect();
        assert!(
            rail_states.iter().all(|(sym, _)| *sym == "│")
                && rail_states
                    .iter()
                    .any(|(_, style)| *style != rail_states[0].1),
            "vertical rail should stay uniform thin │ while animating color smoothly: {rail_states:?}"
        );

        let theme = TuiTheme::default();
        let brand_frames: Vec<_> = (0..10)
            .map(|step| {
                brand_status_spans(
                    "Working…",
                    &theme,
                    MotionClock::from_millis(epoch_ms + step * 120),
                    true,
                )
            })
            .collect();
        assert!(
            brand_frames.iter().any(|frame| frame != &brand_frames[0]),
            "brand Merry Working… shimmer must advance smoothly even on large u64 clocks"
        );
    }

    #[test]
    fn disabled_animations_return_static_spans() {
        let base = Style::default().fg(Color::LightCyan);
        let spans = shimmer_text(
            "Thinking…",
            base,
            ThemeMotionMode::DarkRgb,
            MotionClock::from_millis(400),
            false,
        );
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].style, base);
    }

    #[test]
    fn brand_status_joins_merry_and_phase_into_one_phrase() {
        let theme = TuiTheme::default();
        let idle = brand_idle_spans(&theme);
        let idle_text: String = idle.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(idle_text, "Merry  ");
        assert_eq!(
            idle.first().and_then(|s| s.style.fg),
            Some(DARK_MERRY_IDLE_STOPS[0])
        );
        assert_eq!(
            idle.iter()
                .find(|s| s.content.as_ref() == "y")
                .and_then(|s| s.style.fg),
            Some(*DARK_MERRY_IDLE_STOPS.last().unwrap())
        );

        let active_a = brand_status_spans("Working…", &theme, MotionClock::from_millis(120), true);
        let active_b = brand_status_spans("Working…", &theme, MotionClock::from_millis(320), true);
        let active_text: String = active_a.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(active_text, "Merry Working…");
        assert_ne!(active_a, active_b);
    }

    #[test]
    fn running_gradient_flow_advances_across_wrapped_lines() {
        let theme = TuiTheme::default();
        let lines = vec![
            Line::from(vec![
                Span::styled("⠋ Running ", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(
                    "echo",
                    Style::default()
                        .fg(Color::Rgb(216, 180, 255))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" long-command-part-one"),
            ]),
            Line::from(vec![
                Span::raw("          "),
                Span::raw("part-two"),
                Span::styled(
                    "  12.0s",
                    Style::default().fg(theme.color(SemanticColor::Muted).unwrap()),
                ),
            ]),
        ];
        let a = flow_running_lines(lines.clone(), &theme, MotionClock::from_millis(100), true);
        let b = flow_running_lines(lines, &theme, MotionClock::from_millis(260), true);
        assert_ne!(a, b);
        let text_a: String = a
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect();
        assert!(text_a.contains("Running echo long-command-part-one"));
        assert!(text_a.contains("part-two  12.0s"));
    }
}
