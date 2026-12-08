//! Shared application configuration, provider management, session metadata,
//! preferences, workspace trust, OSC 7501/7577 terminal protocols, and coding
//! host wiring for Merry's CLI and TUI product surfaces.
//!
//! This crate sits strictly above [`merry`] and stays completely free of CLI
//! argument parsing (`clap`) and terminal rendering (`ratatui`, `crossterm`,
//! `arboard`, `image`, `syntect`).

pub mod apply_patch_argument;
pub mod browser;
#[cfg(feature = "chatgpt-siwc")]
pub mod chatgpt_siwc_login;
#[cfg(feature = "chatgpt-siwc")]
pub mod chatgpt_siwc_store;
pub mod cli_error;
pub mod coding;
pub mod config;
pub mod mcp_tools;
pub mod permission_prompt;
pub mod preferences;
pub mod program_resume;
pub mod program_status;
pub mod provider_config;
pub mod provider_management;
pub mod runtime_config;
pub mod runtime_selection;
pub mod session_id;
pub mod session_list;
#[cfg(any(test, feature = "test-utils"))]
pub mod testing;
pub mod text;
pub mod tool_display;
pub mod workspace_permissions;
pub mod workspace_trust;
