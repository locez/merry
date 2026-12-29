pub use merry_app::config::ThemePreset;
use merry_app::config::{UiColorSpec, parse_color_spec};
use ratatui::style::{Color, Style};

mod motion_palette;
mod presets;

pub(crate) use motion_palette::{
    DARK_MERRY_IDLE_STOPS, DARK_MERRY_PRISM_STOPS, DARK_RUNNING_FLOW_STOPS,
    DARK_SHIMMER_DIM_TARGET, DARK_SHIMMER_HIGHLIGHT, LIGHT_MERRY_IDLE_STOPS,
    LIGHT_MERRY_PRISM_STOPS, LIGHT_RUNNING_FLOW_STOPS, LIGHT_SHIMMER_DIM_TARGET,
    LIGHT_SHIMMER_HIGHLIGHT, blend_color, dim_color, quantize_for_256,
};

/// In-memory motion color strategy paired with each theme preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThemeMotionMode {
    DarkRgb,
    LightRgb,
    AnsiSafe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SemanticColor {
    // ─── Surfaces, backgrounds, and borders ───────────────────────────────
    Background,
    Surface,
    SurfaceSubtle,
    HeaderBackground,
    StatusBackground,
    UserBackground,
    CodeBackground,
    InlineCodeBackground,
    SelectionBackground,
    ChipBackground,
    Border,
    BorderFocus,
    DiffAddBackground,
    DiffDeleteBackground,

    // ─── Typography and accents ───────────────────────────────────────────
    Status,
    Muted,
    TextSecondary,
    Focus,
    Assistant,
    Heading,
    Link,
    Selection,
    ToolKeyword,
    Command,
    DiffAdd,
    DiffDelete,
    Warning,
    Error,
    Risk,
    Success,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiTheme {
    colors: Vec<(SemanticColor, Color)>,
    motion_mode: ThemeMotionMode,
    is_transparent: bool,
}

impl Default for TuiTheme {
    fn default() -> Self {
        Self::from_preset(ThemePreset::default())
    }
}

impl TuiTheme {
    pub(crate) fn from_preset(preset: ThemePreset) -> Self {
        match preset {
            ThemePreset::Sakura => Self::sakura(),
            ThemePreset::Terminal => Self::terminal(),
            ThemePreset::TokyoNight => Self::tokyo_night(),
            ThemePreset::CatppuccinMocha => Self::catppuccin_mocha(),
            ThemePreset::Nord => Self::nord(),
            ThemePreset::PaperLight => Self::paper_light(),
            ThemePreset::Everforest => Self::everforest(),
            ThemePreset::StarlightInk => Self::starlight_ink(),
        }
    }

    /// Clears canvas, status bar, and modal surface backgrounds to inherit
    /// terminal transparency while preserving layered card tints (`SurfaceSubtle`,
    /// `UserBackground`, `HeaderBackground`, code, and diff surfaces).
    ///
    /// Expects an opaque base theme when called with `transparent == false`.
    pub(crate) fn with_transparent_background(mut self, transparent: bool) -> Self {
        self.is_transparent = transparent;
        if transparent {
            for slot in [
                SemanticColor::Background,
                SemanticColor::StatusBackground,
                SemanticColor::Surface,
            ] {
                self.set_color(slot, Color::Reset);
            }
        }
        self
    }

    pub(crate) fn motion_mode(&self) -> ThemeMotionMode {
        self.motion_mode
    }

    pub(crate) fn is_transparent(&self) -> bool {
        self.is_transparent
    }

    #[cfg(test)]
    pub(crate) fn all_slots(&self) -> &[(SemanticColor, Color)] {
        &self.colors
    }

    #[cfg(test)]
    pub(crate) fn from_config(
        config: &crate::config::TuiThemeToml,
    ) -> Result<Self, crate::config::ConfigError> {
        let base = Self::from_config_opaque(config)?;
        Ok(base.with_transparent_background(config.transparent.unwrap_or(false)))
    }

    /// Resolves `config.toml` preset and explicit slot overrides without applying
    /// the `transparent` toggle so live Settings toggles can switch cleanly in both directions.
    pub(crate) fn from_config_opaque(
        config: &crate::config::TuiThemeToml,
    ) -> Result<Self, crate::config::ConfigError> {
        let mut theme = Self::from_preset(config.preset.unwrap_or_default());

        // Apply primary accents first so derived defaults stay coherent when
        // users only customize `status`, `focus`, or `command`.
        if let Some(color) = config.status.as_deref() {
            let parsed = parse_color(color)?;
            theme.set_color(SemanticColor::Status, parsed);
            theme.set_color(SemanticColor::HeaderBackground, dim_color(parsed));
        }
        if let Some(color) = config.muted.as_deref() {
            theme.set_color(SemanticColor::Muted, parse_color(color)?);
        }
        if let Some(color) = config.text_secondary.as_deref() {
            theme.set_color(SemanticColor::TextSecondary, parse_color(color)?);
        }
        if let Some(color) = config.focus.as_deref() {
            let parsed = parse_color(color)?;
            theme.set_color(SemanticColor::Focus, parsed);
            theme.set_color(SemanticColor::UserBackground, dim_color(parsed));
            theme.set_color(SemanticColor::SelectionBackground, dim_color(parsed));
            theme.set_color(SemanticColor::BorderFocus, parsed);
            theme.set_color(SemanticColor::Heading, parsed);
        }
        if let Some(color) = config.assistant.as_deref() {
            theme.set_color(SemanticColor::Assistant, parse_color(color)?);
        }
        if let Some(color) = config.selection.as_deref() {
            theme.set_color(SemanticColor::Selection, parse_color(color)?);
        }
        if let Some(color) = config.tool_keyword.as_deref() {
            theme.set_color(SemanticColor::ToolKeyword, parse_color(color)?);
        }
        if let Some(color) = config.command.as_deref() {
            let parsed = parse_color(color)?;
            theme.set_color(SemanticColor::Command, parsed);
            theme.set_color(SemanticColor::Link, parsed);
        }
        if let Some(color) = config.diff_add.as_deref() {
            theme.set_color(SemanticColor::DiffAdd, parse_color(color)?);
        }
        if let Some(color) = config.diff_delete.as_deref() {
            theme.set_color(SemanticColor::DiffDelete, parse_color(color)?);
        }
        if let Some(color) = config.warning.as_deref() {
            theme.set_color(SemanticColor::Warning, parse_color(color)?);
        }
        if let Some(color) = config.error.as_deref() {
            theme.set_color(SemanticColor::Error, parse_color(color)?);
        }
        if let Some(color) = config.risk.as_deref() {
            theme.set_color(SemanticColor::Risk, parse_color(color)?);
        }
        if let Some(color) = config.success.as_deref() {
            theme.set_color(SemanticColor::Success, parse_color(color)?);
        }

        // Apply explicit overrides for surfaces, borders, and specialized roles.
        if let Some(color) = config.background.as_deref() {
            theme.set_color(SemanticColor::Background, parse_color(color)?);
        }
        if let Some(color) = config.surface.as_deref() {
            theme.set_color(SemanticColor::Surface, parse_color(color)?);
        }
        if let Some(color) = config.surface_subtle.as_deref() {
            theme.set_color(SemanticColor::SurfaceSubtle, parse_color(color)?);
        }
        if let Some(color) = config.header_bg.as_deref() {
            theme.set_color(SemanticColor::HeaderBackground, parse_color(color)?);
        }
        if let Some(color) = config.status_bg.as_deref() {
            theme.set_color(SemanticColor::StatusBackground, parse_color(color)?);
        }
        if let Some(color) = config.user_bg.as_deref() {
            theme.set_color(SemanticColor::UserBackground, parse_color(color)?);
        }
        if let Some(color) = config.code_bg.as_deref() {
            theme.set_color(SemanticColor::CodeBackground, parse_color(color)?);
        }
        if let Some(color) = config.inline_code_bg.as_deref() {
            theme.set_color(SemanticColor::InlineCodeBackground, parse_color(color)?);
        }
        if let Some(color) = config.selection_bg.as_deref() {
            theme.set_color(SemanticColor::SelectionBackground, parse_color(color)?);
        }
        if let Some(color) = config.chip_bg.as_deref() {
            theme.set_color(SemanticColor::ChipBackground, parse_color(color)?);
        }
        if let Some(color) = config.border.as_deref() {
            theme.set_color(SemanticColor::Border, parse_color(color)?);
        }
        if let Some(color) = config.border_focus.as_deref() {
            theme.set_color(SemanticColor::BorderFocus, parse_color(color)?);
        }
        if let Some(color) = config.heading.as_deref() {
            theme.set_color(SemanticColor::Heading, parse_color(color)?);
        }
        if let Some(color) = config.link.as_deref() {
            theme.set_color(SemanticColor::Link, parse_color(color)?);
        }
        if let Some(color) = config.diff_add_bg.as_deref() {
            theme.set_color(SemanticColor::DiffAddBackground, parse_color(color)?);
        }
        if let Some(color) = config.diff_delete_bg.as_deref() {
            theme.set_color(SemanticColor::DiffDeleteBackground, parse_color(color)?);
        }
        Ok(theme)
    }

    pub(crate) fn color(&self, slot: SemanticColor) -> Option<Color> {
        self.colors
            .iter()
            .find_map(|(candidate, color)| (*candidate == slot).then_some(*color))
    }

    /// Returns a concrete background color, omitting `Color::Reset` when unset.
    pub(crate) fn bg_color(&self, slot: SemanticColor) -> Option<Color> {
        self.color(slot).filter(|color| *color != Color::Reset)
    }

    /// Returns a background-only `Style` for `slot`, or `Style::default()` when transparent/unset.
    pub(crate) fn bg_style(&self, slot: SemanticColor) -> Style {
        self.bg_color(slot)
            .map_or_else(Style::default, |color| Style::default().bg(color))
    }

    fn set_color(&mut self, slot: SemanticColor, color: Color) {
        if let Some((_, existing)) = self
            .colors
            .iter_mut()
            .find(|(candidate, _)| *candidate == slot)
        {
            *existing = color;
        } else {
            self.colors.push((slot, color));
        }
    }
}

/// Parses an ANSI semantic name, `"default"`/`"reset"`, `#RRGGBB`, or `#RGB` hex color.
pub(crate) fn parse_color(value: &str) -> Result<Color, crate::config::ConfigError> {
    let spec = parse_color_spec(value)?;
    Ok(match spec {
        UiColorSpec::Reset => Color::Reset,
        UiColorSpec::Black => Color::Black,
        UiColorSpec::Red => Color::Red,
        UiColorSpec::LightRed => Color::LightRed,
        UiColorSpec::Green => Color::Green,
        UiColorSpec::LightGreen => Color::LightGreen,
        UiColorSpec::Yellow => Color::Yellow,
        UiColorSpec::LightYellow => Color::LightYellow,
        UiColorSpec::Blue => Color::Blue,
        UiColorSpec::LightBlue => Color::LightBlue,
        UiColorSpec::Magenta => Color::Magenta,
        UiColorSpec::LightMagenta => Color::LightMagenta,
        UiColorSpec::Cyan => Color::Cyan,
        UiColorSpec::LightCyan => Color::LightCyan,
        UiColorSpec::Gray => Color::Gray,
        UiColorSpec::DarkGray => Color::DarkGray,
        UiColorSpec::White => Color::White,
        UiColorSpec::Rgb(r, g, b) => Color::Rgb(r, g, b),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_shorthand_reset_and_named_colors() {
        assert_eq!(
            parse_color("#28242a").unwrap(),
            Color::Rgb(0x28, 0x24, 0x2a)
        );
        assert_eq!(
            parse_color("#FF79C6").unwrap(),
            Color::Rgb(0xff, 0x79, 0xc6)
        );
        assert_eq!(parse_color("#f7c").unwrap(), Color::Rgb(0xff, 0x77, 0xcc));
        assert_eq!(parse_color("default").unwrap(), Color::Reset);
        assert_eq!(parse_color("reset").unwrap(), Color::Reset);
        assert_eq!(parse_color("light_magenta").unwrap(), Color::LightMagenta);
    }

    #[test]
    fn rejects_malformed_hex_colors() {
        for bad in ["#", "#12", "#1234", "#1234567", "#zzzzzz", "ff00aa"] {
            assert!(parse_color(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn explicit_surface_hex_overrides_derived_accent_defaults() {
        let theme = TuiTheme::from_config(&crate::config::TuiThemeToml {
            focus: Some("#ff79c6".to_owned()),
            user_bg: Some("#101018".to_owned()),
            surface: Some("#242029".to_owned()),
            inline_code_bg: Some("#332c38".to_owned()),
            ..crate::config::TuiThemeToml::default()
        })
        .expect("hex theme should parse");

        assert_eq!(
            theme.color(SemanticColor::Focus),
            Some(Color::Rgb(0xff, 0x79, 0xc6))
        );
        assert_eq!(
            theme.color(SemanticColor::UserBackground),
            Some(Color::Rgb(0x10, 0x10, 0x18))
        );
        assert_eq!(
            theme.color(SemanticColor::Surface),
            Some(Color::Rgb(0x24, 0x20, 0x29))
        );
        assert_eq!(
            theme.color(SemanticColor::InlineCodeBackground),
            Some(Color::Rgb(0x33, 0x2c, 0x38))
        );
        // Unset derived slot follows `focus`.
        assert_eq!(
            theme.color(SemanticColor::Heading),
            Some(Color::Rgb(0xff, 0x79, 0xc6))
        );
    }

    #[test]
    fn quantizes_rgb_for_256_color_terminals() {
        assert_eq!(
            quantize_for_256(Color::Rgb(128, 128, 128)),
            Color::Indexed(244)
        );
        assert_eq!(
            quantize_for_256(Color::Rgb(35, 38, 39)),
            Color::Indexed(235)
        );
        assert_eq!(
            quantize_for_256(Color::Rgb(42, 44, 48)),
            Color::Indexed(236)
        );
        assert_eq!(quantize_for_256(Color::LightMagenta), Color::LightMagenta);
    }

    #[test]
    fn sakura_is_default_and_all_presets_define_every_slot() {
        assert_eq!(
            TuiTheme::from_preset(ThemePreset::Sakura),
            TuiTheme::default()
        );

        let presets = [
            ThemePreset::Sakura,
            ThemePreset::Terminal,
            ThemePreset::TokyoNight,
            ThemePreset::CatppuccinMocha,
            ThemePreset::Nord,
            ThemePreset::PaperLight,
            ThemePreset::Everforest,
            ThemePreset::StarlightInk,
        ];
        let mut cursor = ThemePreset::Sakura;
        for expected in presets {
            assert_eq!(cursor, expected);
            let theme = TuiTheme::from_preset(expected);
            assert_eq!(
                theme.colors.len(),
                30,
                "preset {expected:?} should define every semantic slot"
            );
            assert_eq!(expected.next().previous(), expected);
            cursor = cursor.next();
        }
        assert_eq!(cursor, ThemePreset::Sakura);

        // Terminal preset preserves terminal-following background and named ANSI accents.
        let terminal = TuiTheme::from_preset(ThemePreset::Terminal);
        assert_eq!(terminal.bg_color(SemanticColor::Background), None);
        assert_eq!(
            terminal.color(SemanticColor::Status),
            Some(Color::LightMagenta)
        );

        // Paper Light uses a light surface background and dark readable ink.
        let light = TuiTheme::from_preset(ThemePreset::PaperLight);
        assert_eq!(
            light.bg_color(SemanticColor::Background),
            Some(Color::Rgb(247, 246, 242))
        );
        assert_eq!(
            light.color(SemanticColor::Assistant),
            Some(Color::Rgb(36, 41, 47))
        );

        // Everforest keeps an opaque forest-green canvas with warm parchment text.
        let everforest = TuiTheme::from_preset(ThemePreset::Everforest);
        assert_eq!(
            everforest.bg_color(SemanticColor::Background),
            Some(Color::Rgb(45, 53, 59))
        );
        assert_eq!(
            everforest.color(SemanticColor::Assistant),
            Some(Color::Rgb(211, 198, 170))
        );

        // Starlight Ink keeps an opaque ink-charcoal canvas with warm parchment text.
        let starlight_ink = TuiTheme::from_preset(ThemePreset::StarlightInk);
        assert_eq!(
            starlight_ink.bg_color(SemanticColor::Background),
            Some(Color::Rgb(20, 21, 28))
        );
        assert_eq!(
            starlight_ink.color(SemanticColor::Assistant),
            Some(Color::Rgb(239, 231, 216))
        );
        assert_eq!(
            starlight_ink.bg_color(SemanticColor::InlineCodeBackground),
            None
        );
    }

    #[test]
    fn config_preset_layers_transparent_and_explicit_overrides() {
        let theme = TuiTheme::from_config(&crate::config::TuiThemeToml {
            preset: Some(ThemePreset::Sakura),
            transparent: Some(true),
            focus: Some("#44AAFF".to_owned()),
            header_bg: Some("#111111".to_owned()),
            user_bg: Some("#222222".to_owned()),
            ..crate::config::TuiThemeToml::default()
        })
        .expect("sakura preset with transparent and overrides should parse");

        let sakura = TuiTheme::from_preset(ThemePreset::Sakura);
        assert!(theme.is_transparent());
        for cleared in [
            SemanticColor::Background,
            SemanticColor::StatusBackground,
            SemanticColor::Surface,
        ] {
            assert_eq!(theme.bg_color(cleared), None, "{cleared:?}");
        }
        assert_eq!(
            theme.bg_color(SemanticColor::HeaderBackground),
            Some(Color::Rgb(0x11, 0x11, 0x11))
        );
        assert_eq!(
            theme.bg_color(SemanticColor::UserBackground),
            Some(Color::Rgb(0x22, 0x22, 0x22))
        );
        for kept in [
            SemanticColor::SurfaceSubtle,
            SemanticColor::CodeBackground,
            SemanticColor::DiffAddBackground,
            SemanticColor::DiffDeleteBackground,
        ] {
            assert_eq!(theme.bg_color(kept), sakura.bg_color(kept), "{kept:?}");
        }
        // Explicit foreground overrides survive transparency while unoverridden slots keep preset colors.
        assert_eq!(
            theme.color(SemanticColor::Focus),
            Some(Color::Rgb(0x44, 0xAA, 0xFF))
        );
        assert_eq!(
            theme.color(SemanticColor::Status),
            sakura.color(SemanticColor::Status)
        );
    }
}
