//! Color blending, dimming, and quantization utilities backing theme motion palettes.

use ratatui::style::Color;

pub(crate) fn dim_color(color: Color) -> Color {
    match color {
        Color::Black => Color::Black,
        Color::Red => Color::Rgb(45, 16, 24),
        Color::Green => Color::Rgb(18, 42, 28),
        Color::Yellow => Color::Rgb(48, 40, 18),
        Color::Blue => Color::Rgb(18, 30, 48),
        Color::Magenta => Color::Rgb(42, 20, 44),
        Color::Cyan => Color::Rgb(16, 42, 45),
        Color::LightRed => Color::Rgb(58, 20, 28),
        Color::LightGreen => Color::Rgb(22, 54, 34),
        Color::LightYellow => Color::Rgb(62, 52, 22),
        Color::LightBlue => Color::Rgb(22, 38, 62),
        Color::LightMagenta => Color::Rgb(54, 26, 58),
        Color::LightCyan => Color::Rgb(20, 54, 58),
        Color::Gray => Color::DarkGray,
        Color::DarkGray => Color::Black,
        Color::White => Color::DarkGray,
        Color::Rgb(red, green, blue) => Color::Rgb(red / 4, green / 4, blue / 4),
        Color::Indexed(index) => Color::Indexed(index),
        Color::Reset => Color::Reset,
    }
}

/// Resolves a modern RGB triple for named ANSI or truecolor values for smooth interpolation.
pub(crate) fn color_rgb(color: Color) -> Option<(u8, u8, u8)> {
    match color {
        Color::Rgb(red, green, blue) => Some((red, green, blue)),
        Color::Black => Some((24, 24, 28)),
        Color::Red => Some((210, 90, 100)),
        Color::Green => Some((105, 195, 130)),
        Color::Yellow => Some((225, 195, 110)),
        Color::Blue => Some((110, 150, 235)),
        Color::Magenta => Some((215, 120, 200)),
        Color::Cyan => Some((100, 195, 220)),
        Color::Gray => Some((195, 192, 204)),
        Color::DarkGray => Some((118, 114, 128)),
        Color::LightRed => Some((248, 120, 132)),
        Color::LightGreen => Some((134, 230, 160)),
        Color::LightYellow => Some((250, 220, 132)),
        Color::LightBlue => Some((147, 180, 255)),
        Color::LightMagenta => Some((240, 148, 224)),
        Color::LightCyan => Some((125, 211, 252)),
        Color::White => Some((236, 234, 240)),
        Color::Indexed(_) | Color::Reset => None,
    }
}

/// Linearly blends two colors in RGB space (`t` clamped to `0.0..=1.0`).
pub(crate) fn blend_color(from: Color, to: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let (Some(a), Some(b)) = (color_rgb(from), color_rgb(to)) else {
        return if t >= 0.5 { to } else { from };
    };
    Color::Rgb(
        blend_channel(a.0, b.0, t),
        blend_channel(a.1, b.1, t),
        blend_channel(a.2, b.2, t),
    )
}

fn blend_channel(from: u8, to: u8, t: f32) -> u8 {
    let mixed = f32::from(from).mul_add(1.0 - t, f32::from(to) * t);
    let rounded = mixed.round().clamp(0.0, 255.0);
    if rounded <= 0.0 {
        0
    } else if rounded >= 255.0 {
        255
    } else {
        u8::try_from(rounded as u16).unwrap_or(255)
    }
}

/// Quantizes an RGB color to the nearest xterm-256 palette entry for non-truecolor terminals.
pub(crate) fn quantize_for_256(color: Color) -> Color {
    let Color::Rgb(red, green, blue) = color else {
        return color;
    };
    // Compare nearest 6x6x6 color cube entry against nearest 24-step grayscale ramp entry.
    let cube_idx = |channel: u8| -> u8 {
        const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
        STEPS
            .iter()
            .enumerate()
            .min_by_key(|(_, step)| channel.abs_diff(**step))
            .map_or(0, |(idx, _)| idx as u8)
    };
    const CUBE_VALS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let cr = cube_idx(red);
    let cg = cube_idx(green);
    let cb = cube_idx(blue);
    let cube_index = 16 + 36 * cr + 6 * cg + cb;
    let cube_dist = rgb_dist_sq(
        (red, green, blue),
        (
            CUBE_VALS[usize::from(cr)],
            CUBE_VALS[usize::from(cg)],
            CUBE_VALS[usize::from(cb)],
        ),
    );

    let avg = ((u16::from(red) + u16::from(green) + u16::from(blue) + 1) / 3) as u8;
    let gray_step = (avg.saturating_sub(8).saturating_add(5) / 10).min(23);
    let gray_val = 8 + gray_step * 10;
    let gray_index = 232 + gray_step;
    let gray_dist = rgb_dist_sq((red, green, blue), (gray_val, gray_val, gray_val));

    if gray_dist < cube_dist {
        Color::Indexed(gray_index)
    } else {
        Color::Indexed(cube_index)
    }
}

fn rgb_dist_sq(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
    let dr = i32::from(a.0) - i32::from(b.0);
    let dg = i32::from(a.1) - i32::from(b.1);
    let db = i32::from(a.2) - i32::from(b.2);
    (dr * dr + dg * dg + db * db) as u32
}
