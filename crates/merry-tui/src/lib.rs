//! Reusable interactive terminal UI library and virtual terminal driver for Merry.
//!
//! This crate owns Merry's `ratatui`-based interactive TUI, its transport-agnostic
//! [`TerminalSession`] (real TTY stdio or virtual VT/ANSI byte stream), explicit
//! [`TuiConfig`] / [`TuiProviderConfig`] / [`TuiProcessConfig`] configuration,
//! and the [`TuiSession`] virtual-terminal runner handle.
//!
//! It consumes lower Merry runtime, provider, MCP, and process capabilities
//! strictly through the [`merry`] facade (plus optional `merry-web`) and stays
//! completely free of CLI argument parsing (`clap`) and process-global logging
//! initialization.

#[doc(hidden)]
pub mod apply_patch_argument;
#[doc(hidden)]
pub mod cli_error;
#[doc(hidden)]
pub mod coding;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod herdr;
#[doc(hidden)]
pub mod mcp_tools;
#[doc(hidden)]
pub mod permission_prompt;
#[doc(hidden)]
pub mod program_status;
#[doc(hidden)]
pub mod provider_config;
#[doc(hidden)]
pub mod provider_management;
#[doc(hidden)]
pub mod runtime_config;
#[doc(hidden)]
pub mod runtime_selection;
mod session;
#[doc(hidden)]
pub mod session_id;
#[cfg(test)]
pub(crate) mod testing;
#[doc(hidden)]
pub mod text;
#[doc(hidden)]
pub mod tool_display;
#[doc(hidden)]
pub mod tui;
#[cfg(feature = "web")]
#[doc(hidden)]
pub mod web;
#[doc(hidden)]
pub mod workspace_trust;

pub use cli_error::CliError as TuiError;
pub use coding::{AutoFallback, PermissionMode, RuntimeRoleProviderConfig, SandboxMode};
pub use config::{
    BrandMarkMode, ConfiguredProviderKind, CopyButtonPosition, HeaderItemKind, ProviderAlias,
    TextSizingMode, TuiKeymapToml, TuiThemeToml, TuiUiConfig, validate_tui_config,
};
pub use program_status::{ProgramStatusKind, ProgramStatusReport, ProgramStatusTracker};
pub use session::TuiSession;
pub use tui::{
    LaunchMode,
    config::{
        RunnerProcessBackend, TuiConfig, TuiFlagOverrides, TuiProcessConfig, TuiProviderConfig,
    },
    run_with_config as run,
    terminal::{ColorSupport, TerminalSession},
    theme::{ThemePreset, TuiTheme},
    virtual_terminal::{
        VirtualInputError, VirtualOutputSink, VirtualSize, VirtualTerminalConfig,
        VirtualTerminalHandle,
    },
};

/// Internal product-surface modules shared with `merry-cli`.
///
/// External applications embedding Merry's TUI should use the typed root API
/// (`TuiConfig`, `TuiProviderConfig`, `TuiProcessConfig`, `TerminalSession`,
/// `TuiSession`, `run`) instead of depending on these desktop wiring modules.
#[doc(hidden)]
pub mod cli_support {
    #[cfg(feature = "web")]
    pub use crate::web;
    pub use crate::{
        apply_patch_argument, cli_error, coding, config, herdr, mcp_tools, permission_prompt,
        program_status, provider_config, provider_management, runtime_config, runtime_selection,
        session_id, text, tool_display, tui, workspace_trust,
    };
}
