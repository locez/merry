//! UI appearance, theme preset, color/key-binding specification, and keymap
//! configuration contracts shared by `merry-app`, `merry-tui`, and `merry-cli`.
//!
//! These types are intentionally independent of `ratatui` and `crossterm` so
//! headless configuration loading and validation work without UI dependencies.

use super::ConfigError;
use serde::{Deserialize, Serialize};

pub const DEFAULT_MOUSE_SCROLL_LINES: usize = 3;
pub const MAX_MOUSE_SCROLL_LINES: usize = 10;
pub const DEFAULT_MAX_READING_WIDTH: u16 = 104;
pub const MIN_MAX_READING_WIDTH: u16 = 40;
pub const MAX_MAX_READING_WIDTH: u16 = 240;

/// Named built-in TUI theme presets selectable in `config.toml` or Settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemePreset {
    /// Matte charcoal paired with soft sakura-rose accents and ice-mint highlights.
    #[default]
    Sakura,
    /// Terminal-following ANSI 16-color accents over transparent dark surfaces.
    Terminal,
    /// Deep indigo night surfaces with cool sky-blue and violet accents.
    TokyoNight,
    /// Warm velvety dark mocha surfaces with soft pastel accents.
    CatppuccinMocha,
    /// Calm arctic slate surfaces with frost-cyan and glacier-blue accents.
    Nord,
    /// Clean daylight paper surfaces with high-contrast ink typography.
    PaperLight,
    /// Forest-green dark surfaces with warm parchment text and botanical accents.
    Everforest,
    /// Deep ink-charcoal surfaces with warm parchment text and indigo-orchid accents.
    StarlightInk,
}

impl ThemePreset {
    /// Human-readable display label for the theme preset.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sakura => "Sakura",
            Self::Terminal => "Terminal",
            Self::TokyoNight => "Tokyo Night",
            Self::CatppuccinMocha => "Catppuccin Mocha",
            Self::Nord => "Nord",
            Self::PaperLight => "Paper Light",
            Self::Everforest => "Everforest",
            Self::StarlightInk => "Starlight Ink",
        }
    }

    /// Returns the next built-in theme preset in cycling order.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Sakura => Self::Terminal,
            Self::Terminal => Self::TokyoNight,
            Self::TokyoNight => Self::CatppuccinMocha,
            Self::CatppuccinMocha => Self::Nord,
            Self::Nord => Self::PaperLight,
            Self::PaperLight => Self::Everforest,
            Self::Everforest => Self::StarlightInk,
            Self::StarlightInk => Self::Sakura,
        }
    }

    /// Returns the previous built-in theme preset in cycling order.
    #[must_use]
    pub const fn previous(self) -> Self {
        match self {
            Self::Sakura => Self::StarlightInk,
            Self::Terminal => Self::Sakura,
            Self::TokyoNight => Self::Terminal,
            Self::CatppuccinMocha => Self::TokyoNight,
            Self::Nord => Self::CatppuccinMocha,
            Self::PaperLight => Self::Nord,
            Self::Everforest => Self::PaperLight,
            Self::StarlightInk => Self::Everforest,
        }
    }
}

/// Renderer-neutral color specification parsed from `[tui.theme]` overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiColorSpec {
    Reset,
    Black,
    Red,
    LightRed,
    Green,
    LightGreen,
    Yellow,
    LightYellow,
    Blue,
    LightBlue,
    Magenta,
    LightMagenta,
    Cyan,
    LightCyan,
    Gray,
    DarkGray,
    White,
    Rgb(u8, u8, u8),
}

/// Parses an ANSI semantic name, `"default"`/`"reset"`, `#RRGGBB`, or `#RGB` hex color.
pub fn parse_color_spec(value: &str) -> Result<UiColorSpec, ConfigError> {
    if let Some(hex) = value.strip_prefix('#') {
        return parse_hex_color_spec(value, hex);
    }
    match value {
        "default" | "reset" => Ok(UiColorSpec::Reset),
        "black" => Ok(UiColorSpec::Black),
        "red" => Ok(UiColorSpec::Red),
        "light_red" => Ok(UiColorSpec::LightRed),
        "green" => Ok(UiColorSpec::Green),
        "light_green" => Ok(UiColorSpec::LightGreen),
        "yellow" => Ok(UiColorSpec::Yellow),
        "light_yellow" => Ok(UiColorSpec::LightYellow),
        "blue" => Ok(UiColorSpec::Blue),
        "light_blue" => Ok(UiColorSpec::LightBlue),
        "magenta" => Ok(UiColorSpec::Magenta),
        "light_magenta" => Ok(UiColorSpec::LightMagenta),
        "cyan" => Ok(UiColorSpec::Cyan),
        "light_cyan" => Ok(UiColorSpec::LightCyan),
        "gray" => Ok(UiColorSpec::Gray),
        "dark_gray" => Ok(UiColorSpec::DarkGray),
        "white" => Ok(UiColorSpec::White),
        other => Err(ConfigError::Invalid(format!(
            "unsupported TUI color {other:?} (expected a named color, \"default\", or #RRGGBB / #RGB hex)"
        ))),
    }
}

fn parse_hex_color_spec(raw: &str, hex: &str) -> Result<UiColorSpec, ConfigError> {
    let invalid = || {
        ConfigError::Invalid(format!(
            "invalid hex TUI color {raw:?} (expected #RRGGBB or #RGB)"
        ))
    };
    if !hex.is_ascii() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    match hex.len() {
        6 => {
            let red = u8::from_str_radix(&hex[0..2], 16).map_err(|_| invalid())?;
            let green = u8::from_str_radix(&hex[2..4], 16).map_err(|_| invalid())?;
            let blue = u8::from_str_radix(&hex[4..6], 16).map_err(|_| invalid())?;
            Ok(UiColorSpec::Rgb(red, green, blue))
        }
        3 => {
            let expand = |digit: &str| -> Result<u8, ConfigError> {
                let nibble = u8::from_str_radix(digit, 16).map_err(|_| invalid())?;
                Ok((nibble << 4) | nibble)
            };
            Ok(UiColorSpec::Rgb(
                expand(&hex[0..1])?,
                expand(&hex[1..2])?,
                expand(&hex[2..3])?,
            ))
        }
        _ => Err(invalid()),
    }
}

/// Renderer-neutral key binding parsed from `[tui.keymap]` or `tui-preferences.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyBindingSpec {
    Enter,
    AltEnter,
    Esc,
    Up,
    Down,
    PageUp,
    PageDown,
    CtrlChar(char),
    AltChar(char),
}

/// Parses and validates a key-binding string accepted by `[tui.keymap]`.
pub fn parse_key_binding_spec(value: &str) -> Result<KeyBindingSpec, ConfigError> {
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "enter" => Ok(KeyBindingSpec::Enter),
        "esc" => Ok(KeyBindingSpec::Esc),
        "alt+enter" | "option+enter" => Ok(KeyBindingSpec::AltEnter),
        "up" => Ok(KeyBindingSpec::Up),
        "down" => Ok(KeyBindingSpec::Down),
        "pageup" | "page_up" | "pgup" => Ok(KeyBindingSpec::PageUp),
        "pagedown" | "page_down" | "pgdown" => Ok(KeyBindingSpec::PageDown),
        other => parse_modified_letter_spec(other),
    }
}

fn parse_modified_letter_spec(value: &str) -> Result<KeyBindingSpec, ConfigError> {
    enum Mod {
        Ctrl,
        Alt,
    }
    let (modifier, letter) = if let Some(letter) = value.strip_prefix("ctrl+") {
        (Mod::Ctrl, letter)
    } else if let Some(letter) = value
        .strip_prefix("alt+")
        .or_else(|| value.strip_prefix("option+"))
    {
        (Mod::Alt, letter)
    } else {
        return Err(ConfigError::Invalid(format!(
            "unsupported TUI key binding {value:?}"
        )));
    };
    let mut letters = letter.chars();
    match (letters.next(), letters.next()) {
        (Some(letter), None) if letter.is_ascii_lowercase() => match modifier {
            Mod::Ctrl => Ok(KeyBindingSpec::CtrlChar(letter)),
            Mod::Alt => Ok(KeyBindingSpec::AltChar(letter)),
        },
        _ => Err(ConfigError::Invalid(format!(
            "unsupported TUI key binding {value:?}"
        ))),
    }
}

/// Returns whether `key` is a recognized configurable `[tui.keymap]` action name.
#[must_use]
pub fn is_known_keymap_action(key: &str) -> bool {
    matches!(
        key,
        "submit"
            | "insert_newline"
            | "paste_image"
            | "toggle_plan"
            | "open_command_details"
            | "open_session_in_browser"
            | "review_previous_user_input"
            | "jump_to_latest_response"
            | "interrupt"
            | "cancel_input_or_quit"
            | "quit"
            | "scroll_up"
            | "scroll_down"
            | "history_previous"
            | "history_next"
            | "history_search"
            | "toggle_comment"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderItemKind {
    Workspace,
    Topic,
    Model,
    Context,
    Cache,
    Rate,
    Tokens,
}

impl HeaderItemKind {
    pub const ALL: [Self; 7] = [
        Self::Workspace,
        Self::Topic,
        Self::Model,
        Self::Context,
        Self::Cache,
        Self::Rate,
        Self::Tokens,
    ];

    pub const DEFAULT_ITEMS: [Self; 5] = [
        Self::Workspace,
        Self::Model,
        Self::Context,
        Self::Cache,
        Self::Rate,
    ];
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TextSizingMode {
    #[default]
    Off,
    Auto,
    On,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrandMarkMode {
    #[default]
    Emoji,
    Snowflake,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CopyButtonPosition {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

impl CopyButtonPosition {
    #[must_use]
    pub const fn is_left(self) -> bool {
        matches!(self, Self::TopLeft | Self::BottomLeft)
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TopLeft => "Top-left",
            Self::TopRight => "Top-right",
            Self::BottomLeft => "Bottom-left",
            Self::BottomRight => "Bottom-right",
        }
    }
}

#[derive(Debug, Deserialize, Clone, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TuiHeaderToml {
    pub(crate) items: Option<Vec<HeaderItemKind>>,
}

#[derive(Debug, Deserialize, Clone, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TuiThemeToml {
    pub preset: Option<ThemePreset>,
    pub transparent: Option<bool>,
    pub background: Option<String>,
    pub surface: Option<String>,
    pub surface_subtle: Option<String>,
    pub header_bg: Option<String>,
    pub status_bg: Option<String>,
    pub user_bg: Option<String>,
    pub code_bg: Option<String>,
    pub inline_code_bg: Option<String>,
    pub selection_bg: Option<String>,
    pub chip_bg: Option<String>,
    pub border: Option<String>,
    pub border_focus: Option<String>,
    pub diff_add_bg: Option<String>,
    pub diff_delete_bg: Option<String>,
    pub status: Option<String>,
    pub muted: Option<String>,
    pub text_secondary: Option<String>,
    pub focus: Option<String>,
    pub assistant: Option<String>,
    pub heading: Option<String>,
    pub link: Option<String>,
    pub selection: Option<String>,
    pub tool_keyword: Option<String>,
    pub command: Option<String>,
    pub diff_add: Option<String>,
    pub diff_delete: Option<String>,
    pub warning: Option<String>,
    pub error: Option<String>,
    pub risk: Option<String>,
    pub success: Option<String>,
}

impl TuiThemeToml {
    /// Validates every configured color override slot without requiring a renderer.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let slots = [
            self.background.as_deref(),
            self.surface.as_deref(),
            self.surface_subtle.as_deref(),
            self.header_bg.as_deref(),
            self.status_bg.as_deref(),
            self.user_bg.as_deref(),
            self.code_bg.as_deref(),
            self.inline_code_bg.as_deref(),
            self.selection_bg.as_deref(),
            self.chip_bg.as_deref(),
            self.border.as_deref(),
            self.border_focus.as_deref(),
            self.diff_add_bg.as_deref(),
            self.diff_delete_bg.as_deref(),
            self.status.as_deref(),
            self.muted.as_deref(),
            self.text_secondary.as_deref(),
            self.focus.as_deref(),
            self.assistant.as_deref(),
            self.heading.as_deref(),
            self.link.as_deref(),
            self.selection.as_deref(),
            self.tool_keyword.as_deref(),
            self.command.as_deref(),
            self.diff_add.as_deref(),
            self.diff_delete.as_deref(),
            self.warning.as_deref(),
            self.error.as_deref(),
            self.risk.as_deref(),
            self.success.as_deref(),
        ];
        for value in slots.into_iter().flatten() {
            let _ = parse_color_spec(value)?;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Clone, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TuiKeymapToml {
    pub submit: Option<String>,
    pub cancel_input_or_quit: Option<String>,
    pub insert_newline: Option<String>,
    pub paste_image: Option<String>,
    pub open_session_in_browser: Option<String>,
    pub toggle_plan: Option<String>,
    pub interrupt: Option<String>,
    pub quit: Option<String>,
    pub scroll_up: Option<String>,
    pub scroll_down: Option<String>,
    pub open_command_details: Option<String>,
    pub review_previous_user_input: Option<String>,
    pub jump_to_latest_response: Option<String>,
    pub history_previous: Option<String>,
    pub history_next: Option<String>,
    pub history_search: Option<String>,
    pub toggle_comment: Option<String>,
}

impl TuiKeymapToml {
    /// Validates every configured key-binding chord without requiring `crossterm`.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let bindings = [
            self.submit.as_deref(),
            self.cancel_input_or_quit.as_deref(),
            self.insert_newline.as_deref(),
            self.paste_image.as_deref(),
            self.open_session_in_browser.as_deref(),
            self.toggle_plan.as_deref(),
            self.interrupt.as_deref(),
            self.quit.as_deref(),
            self.scroll_up.as_deref(),
            self.scroll_down.as_deref(),
            self.open_command_details.as_deref(),
            self.review_previous_user_input.as_deref(),
            self.jump_to_latest_response.as_deref(),
            self.history_previous.as_deref(),
            self.history_next.as_deref(),
            self.history_search.as_deref(),
            self.toggle_comment.as_deref(),
        ];
        for binding in bindings.into_iter().flatten() {
            let _ = parse_key_binding_spec(binding)?;
        }
        Ok(())
    }
}

/// Pure UI appearance, layout, theme, and keymap settings for the interactive TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiUiConfig {
    pub show_successful_command_output: bool,
    /// Whether periodic feature and shortcut tips are shown in the interactive TUI.
    pub show_tips: bool,
    pub mouse_scroll_lines: usize,
    pub animations: bool,
    pub max_reading_width: u16,
    pub text_sizing: TextSizingMode,
    pub brand_mark: BrandMarkMode,
    pub copy_button_position: CopyButtonPosition,
    pub header_items: Vec<HeaderItemKind>,
    pub theme: TuiThemeToml,
    pub keymap: TuiKeymapToml,
}

impl Default for TuiUiConfig {
    fn default() -> Self {
        Self {
            show_successful_command_output: true,
            show_tips: true,
            mouse_scroll_lines: DEFAULT_MOUSE_SCROLL_LINES,
            animations: true,
            max_reading_width: DEFAULT_MAX_READING_WIDTH,
            text_sizing: TextSizingMode::Off,
            brand_mark: BrandMarkMode::Emoji,
            copy_button_position: CopyButtonPosition::default(),
            header_items: HeaderItemKind::DEFAULT_ITEMS.to_vec(),
            theme: TuiThemeToml::default(),
            keymap: TuiKeymapToml::default(),
        }
    }
}

/// Validates scroll bounds, reading width, theme color overrides, and keymap bindings.
pub fn validate_tui_config(config: &TuiUiConfig) -> Result<(), ConfigError> {
    if !(1..=MAX_MOUSE_SCROLL_LINES).contains(&config.mouse_scroll_lines) {
        return Err(ConfigError::Invalid(format!(
            "tui.mouse_scroll_lines must be between 1 and {MAX_MOUSE_SCROLL_LINES}, got {}",
            config.mouse_scroll_lines
        )));
    }
    if config.max_reading_width != 0
        && !(MIN_MAX_READING_WIDTH..=MAX_MAX_READING_WIDTH).contains(&config.max_reading_width)
    {
        return Err(ConfigError::Invalid(format!(
            "tui.max_reading_width must be 0 (unlimited) or between {MIN_MAX_READING_WIDTH} and {MAX_MAX_READING_WIDTH}, got {}",
            config.max_reading_width
        )));
    }
    config.theme.validate()?;
    config.keymap.validate()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_header_toml_accepts_topic_item_and_rejects_unknown_items() {
        let parsed: TuiHeaderToml =
            toml::from_str(r#"items = ["workspace", "topic", "model", "tokens"]"#)
                .expect("header config with topic should parse");
        assert_eq!(
            parsed.items,
            Some(vec![
                HeaderItemKind::Workspace,
                HeaderItemKind::Topic,
                HeaderItemKind::Model,
                HeaderItemKind::Tokens,
            ])
        );
        assert!(
            toml::from_str::<TuiHeaderToml>(r#"items = ["unknown_pill"]"#).is_err(),
            "unknown header items must be rejected"
        );
    }
}
