use crate::coding::{AutoFallback, PermissionMode, SandboxMode};
use crate::config::CliDefaults;
use crate::runtime_selection::ProviderOverrideArgs as RuntimeProviderOverrideArgs;
use crate::workspace_trust::TrustWorkspace;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

/// Clap `ValueEnum` wrapper for [`SandboxMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub(crate) enum CliSandboxMode {
    /// Confine each action to the workspace sandbox.
    Workspace,
    /// Run actions in the host process environment.
    Off,
}

impl From<CliSandboxMode> for SandboxMode {
    fn from(mode: CliSandboxMode) -> Self {
        match mode {
            CliSandboxMode::Workspace => Self::Workspace,
            CliSandboxMode::Off => Self::Off,
        }
    }
}

impl From<SandboxMode> for CliSandboxMode {
    fn from(mode: SandboxMode) -> Self {
        match mode {
            SandboxMode::Workspace => Self::Workspace,
            SandboxMode::Off => Self::Off,
        }
    }
}

/// Clap `ValueEnum` wrapper for [`PermissionMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub(crate) enum CliPermissionMode {
    /// The approval-review model decides first.
    Auto,
    /// The person at the terminal decides.
    Ask,
    /// Configured actions run without a review round.
    AlwaysApprove,
    /// Refuse every permission request. The working model receives the denial.
    Deny,
}

impl From<CliPermissionMode> for PermissionMode {
    fn from(mode: CliPermissionMode) -> Self {
        match mode {
            CliPermissionMode::Auto => Self::Auto,
            CliPermissionMode::Ask => Self::Ask,
            CliPermissionMode::AlwaysApprove => Self::AlwaysApprove,
            CliPermissionMode::Deny => Self::Deny,
        }
    }
}

impl From<PermissionMode> for CliPermissionMode {
    fn from(mode: PermissionMode) -> Self {
        match mode {
            PermissionMode::Auto => Self::Auto,
            PermissionMode::Ask => Self::Ask,
            PermissionMode::AlwaysApprove => Self::AlwaysApprove,
            PermissionMode::Deny => Self::Deny,
        }
    }
}

/// Clap `ValueEnum` wrapper for [`AutoFallback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub(crate) enum CliAutoFallback {
    /// Ask the person at the terminal.
    Ask,
    /// Return the denial to the working model. That model decides when the turn ends.
    Deny,
}

impl From<CliAutoFallback> for AutoFallback {
    fn from(fallback: CliAutoFallback) -> Self {
        match fallback {
            CliAutoFallback::Ask => Self::Ask,
            CliAutoFallback::Deny => Self::Deny,
        }
    }
}

impl From<AutoFallback> for CliAutoFallback {
    fn from(fallback: AutoFallback) -> Self {
        match fallback {
            AutoFallback::Ask => Self::Ask,
            AutoFallback::Deny => Self::Deny,
        }
    }
}

/// Clap `ValueEnum` wrapper for [`TrustWorkspace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum CliTrustWorkspace {
    /// The directory is readable and writable.
    Yes,
    /// The directory is read-only. The sandbox stays on.
    No,
}

impl From<CliTrustWorkspace> for TrustWorkspace {
    fn from(choice: CliTrustWorkspace) -> Self {
        match choice {
            CliTrustWorkspace::Yes => Self::Yes,
            CliTrustWorkspace::No => Self::No,
        }
    }
}

/// Shared CLI flags for overriding provider, model, reasoning effort, and
/// service tier on headless commands (`merry run`, `merry cmd`).
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct CliProviderOverrideArgs {
    #[arg(
        long,
        value_name = "ALIAS",
        help = "Override the configured provider alias"
    )]
    pub(crate) provider: Option<String>,

    #[arg(long, value_name = "MODEL", help = "Override the model name")]
    pub(crate) model: Option<String>,

    #[arg(
        long,
        value_name = "EFFORT",
        help = "Override reasoning effort (e.g. low, medium, high)"
    )]
    pub(crate) reasoning_effort: Option<String>,

    #[arg(
        long,
        value_name = "TIER",
        help = "Override active provider service tier / speed (e.g. ultrafast, fast, priority, flex, default, standard)"
    )]
    pub(crate) service_tier: Option<String>,
}

impl CliProviderOverrideArgs {
    pub(crate) fn to_runtime_overrides(&self) -> RuntimeProviderOverrideArgs {
        RuntimeProviderOverrideArgs {
            provider: self.provider.clone(),
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            service_tier: self.service_tier.clone(),
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "merry",
    version,
    about = "Rust-first agent runtime with a streaming terminal interface."
)]
pub(crate) struct Cli {
    #[arg(
        long,
        value_enum,
        value_name = "MODE",
        help = "Workspace sandbox or host execution [default: workspace]"
    )]
    pub(crate) sandbox: Option<CliSandboxMode>,

    #[arg(
        long,
        conflicts_with = "permission_mode",
        help = "Run configured actions without a permission review round"
    )]
    pub(crate) always_approve: bool,

    #[arg(
        long,
        value_enum,
        value_name = "MODE",
        help = "Who reviews permission requests [default: auto]"
    )]
    pub(crate) permission_mode: Option<CliPermissionMode>,

    #[arg(
        long,
        value_enum,
        value_name = "FALLBACK",
        help = "After auto denies or cannot decide: ask the person, or return the denial to the model [default: ask]"
    )]
    pub(crate) auto_fallback: Option<CliAutoFallback>,

    #[arg(
        long,
        value_enum,
        value_name = "CHOICE",
        help = "Remember whether the workspace sandbox may write this directory: yes or no. Ignored with --sandbox off"
    )]
    pub(crate) trust_workspace: Option<CliTrustWorkspace>,

    #[command(subcommand)]
    pub(crate) command: Option<CliCommand>,
}

/// Permission and sandbox flags explicitly provided on the command line.
///
/// Captured before applying `[cli]` config defaults so the TUI can preserve
/// strict precedence: `defaults < config.toml < tui-preferences.toml < CLI flags`.
pub(crate) type ExplicitCliFlags = merry_app::coding::TuiFlagOverrides;

impl Cli {
    pub(crate) fn explicit_flags(&self) -> ExplicitCliFlags {
        ExplicitCliFlags {
            sandbox: self.sandbox.map(SandboxMode::from),
            permission_mode: if self.always_approve {
                Some(PermissionMode::AlwaysApprove)
            } else {
                self.permission_mode.map(PermissionMode::from)
            },
            auto_fallback: self.auto_fallback.map(AutoFallback::from),
        }
    }

    pub(crate) fn is_product_surface(&self) -> bool {
        matches!(
            &self.command,
            None | Some(CliCommand::Resume(_)) | Some(CliCommand::Run(_))
        )
    }

    pub(crate) fn sandbox_mode(&self) -> SandboxMode {
        self.sandbox.map(SandboxMode::from).unwrap_or_default()
    }

    pub(crate) fn is_implicit_host_fallback(&self) -> bool {
        !cfg!(all(
            feature = "sandbox",
            any(target_os = "linux", target_os = "macos")
        )) && self.sandbox.is_none()
    }

    pub(crate) fn permission_mode(&self) -> PermissionMode {
        if self.always_approve {
            PermissionMode::AlwaysApprove
        } else {
            self.permission_mode
                .map(PermissionMode::from)
                .unwrap_or_default()
        }
    }

    pub(crate) fn auto_fallback(&self) -> AutoFallback {
        self.auto_fallback
            .map(AutoFallback::from)
            .unwrap_or_default()
    }

    pub(crate) fn trust_workspace(&self) -> Option<TrustWorkspace> {
        self.trust_workspace.map(TrustWorkspace::from)
    }

    /// Applies `[cli]` defaults. Explicit flags win. `auto_fallback` applies
    /// only when the effective permission mode is `auto`.
    pub(crate) fn apply_defaults(&mut self, defaults: CliDefaults) -> Result<(), String> {
        if self.sandbox.is_none() {
            self.sandbox = defaults.sandbox().map(CliSandboxMode::from);
        }
        if !self.always_approve && self.permission_mode.is_none() {
            self.permission_mode = defaults.permission_mode().map(CliPermissionMode::from);
        }
        let fallback_on_command_line = self.auto_fallback.is_some();
        if self.auto_fallback.is_none() {
            self.auto_fallback = defaults.auto_fallback().map(CliAutoFallback::from);
        }
        if self.permission_mode() != PermissionMode::Auto {
            if fallback_on_command_line {
                return Err(
                    "auto_fallback is only valid when permission_mode is \"auto\"".to_owned(),
                );
            }
            self.auto_fallback = None;
        }
        Ok(())
    }
}

#[derive(Debug, clap::Args)]
pub(crate) struct ResumeArgs {
    #[arg(
        value_name = "SESSION_ID",
        help = "Saved session id to reopen directly (omit to open the session picker)"
    )]
    pub(crate) session_id: Option<String>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum CliCommand {
    #[command(about = "Resume a saved Merry TUI session")]
    Resume(ResumeArgs),
    #[command(about = "Complete a coding task with Merry's headless agent")]
    Run(crate::run::Args),
    #[command(about = "Generate a shell command plan from a natural-language request")]
    Cmd(crate::cmd::Args),
    #[command(about = "Print a shell completion script for merry to stdout")]
    Completions(crate::completions::Args),
    #[command(about = "Check for and install Merry CLI updates")]
    Update(crate::update::Args),
    #[command(about = "Manage sign-in sessions for supported OAuth providers")]
    Auth(crate::auth::Args),
    #[command(about = "Manage trusted remote HTTP MCP servers")]
    Mcp(crate::mcp::Args),
}

pub(crate) fn root_usage() -> String {
    let mut command = Cli::command();
    command_usage(&mut command)
}

pub(crate) fn run_usage() -> String {
    let mut command = Cli::command();
    let command = command
        .find_subcommand_mut("run")
        .expect("run subcommand should exist");
    command.set_bin_name("merry run");
    command_usage(command)
}

pub(crate) fn cmd_usage() -> String {
    let mut command = Cli::command();
    let command = command
        .find_subcommand_mut("cmd")
        .expect("cmd subcommand should exist");
    command.set_bin_name("merry cmd");
    command_usage(command)
}

pub(crate) fn mcp_add_usage() -> String {
    let mut command = Cli::command();
    let command = command
        .find_subcommand_mut("mcp")
        .expect("mcp subcommand should exist")
        .find_subcommand_mut("add")
        .expect("mcp add subcommand should exist");
    command.set_bin_name("merry mcp add");
    command_usage(command)
}

fn command_usage(command: &mut clap::Command) -> String {
    let mut buffer = Vec::new();
    command
        .write_help(&mut buffer)
        .expect("clap help should render");
    String::from_utf8(buffer).expect("clap help should be utf-8")
}

#[cfg(test)]
mod tests;
