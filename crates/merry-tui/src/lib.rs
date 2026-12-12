//! Reusable interactive terminal UI library and virtual terminal driver for Merry.
//!
//! This crate owns Merry's `ratatui`-based interactive TUI, its transport-agnostic
//! [`TerminalSession`] (real TTY stdio or virtual VT/ANSI byte stream), explicit
//! [`TuiConfig`] / [`TuiProviderConfig`] / [`TuiProcessConfig`] configuration,
//! and the [`TuiSession`] virtual-terminal runner handle.
//!
//! It consumes lower Merry runtime, provider, MCP, and process capabilities
//! through [`merry`] and shared application configuration through [`merry_app`]
//! (plus optional `merry-web`), staying free of CLI argument parsing (`clap`),
//! process-global logging initialization, and platform ACL FFI.

mod session;
mod tui;
#[cfg(feature = "web")]
mod web;

#[cfg(test)]
pub(crate) use merry_app::testing;
pub(crate) use merry_app::{
    apply_patch_argument, cli_error, coding, config, mcp_tools, permission_prompt, program_resume,
    program_status, provider_config, provider_management, runtime_config, runtime_selection,
    session_id, text, tool_display, workspace_permissions, workspace_trust,
};

pub use merry_app::cli_error::CliError as TuiError;
pub use merry_app::coding::{
    AutoFallback, PermissionMode, RuntimeRoleProviderConfig, SandboxMode, TuiFlagOverrides,
};
pub use merry_app::config::{
    BrandMarkMode, ConfiguredProviderKind, CopyButtonPosition, HeaderItemKind, ProviderAlias,
    TextSizingMode, ThemePreset, TuiKeymapToml, TuiThemeToml, TuiUiConfig, validate_tui_config,
};
pub use merry_app::program_resume::{ProgramResumeReport, ProgramResumeTracker};
pub use merry_app::program_status::{ProgramStatusKind, ProgramStatusReport, ProgramStatusTracker};
pub use session::TuiSession;
pub use tui::{
    DesktopRunOptions, LaunchMode, ModelCardsHost,
    config::{RunnerProcessBackend, TuiConfig, TuiProcessConfig, TuiProviderConfig},
    run as run_desktop, run_with_config as run,
    terminal::{ColorSupport, TerminalSession},
    theme::TuiTheme,
    trust_dialog::prompt_owned as prompt_workspace_trust,
    virtual_terminal::{
        VirtualInputError, VirtualOutputSink, VirtualSize, VirtualTerminalConfig,
        VirtualTerminalHandle,
    },
};
