//! Provider-extensible `merry auth {login,status,logout}` CLI commands.
//!
//! All SIWC OAuth / loopback logic is isolated behind the `chatgpt-siwc` Cargo
//! feature so slim builds (`--no-default-features`) fail closed cleanly.

use crate::cli_exit::CliExit;

#[cfg(feature = "chatgpt-siwc")]
mod enabled;
#[cfg(all(test, feature = "chatgpt-siwc"))]
mod tests;

/// Supported OAuth provider targets for `merry auth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum AuthProvider {
    /// Sign in with ChatGPT (OpenAI plan usage)
    Chatgpt,
}

/// Top-level `merry auth` arguments.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) command: AuthCommand,
}

/// Subcommands under `merry auth`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub(crate) enum AuthCommand {
    /// Sign in to an OAuth provider and configure it for Merry
    Login(LoginArgs),
    /// Show sign-in status for supported OAuth providers
    Status(StatusArgs),
    /// Sign out of an OAuth provider and clear local session tokens
    Logout(LogoutArgs),
}

/// Arguments for `merry auth login`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct LoginArgs {
    #[arg(value_enum, help = "OAuth provider to sign in to")]
    pub(crate) provider: AuthProvider,

    #[arg(
        long,
        help = "Re-authenticate the existing account with explicit consent"
    )]
    pub(crate) reauth: bool,

    #[arg(
        long,
        help = "Do not launch a local browser; print the URL and accept a pasted callback URL"
    )]
    pub(crate) no_browser: bool,
}

/// Arguments for `merry auth status`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct StatusArgs {
    #[arg(value_enum, help = "Optional OAuth provider filter")]
    pub(crate) provider: Option<AuthProvider>,
}

/// Arguments for `merry auth logout`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct LogoutArgs {
    #[arg(value_enum, help = "OAuth provider to sign out of")]
    pub(crate) provider: AuthProvider,

    #[arg(
        long,
        help = "Also remove the stored client registration metadata (requires fresh dynamic registration next time)"
    )]
    pub(crate) forget: bool,
}

/// Runs `merry auth` on a dedicated Tokio runtime (called by `main` short-circuit).
pub(crate) fn run_cli(args: &Args) -> CliExit {
    #[cfg(feature = "chatgpt-siwc")]
    {
        enabled::run_cli(args)
    }
    #[cfg(not(feature = "chatgpt-siwc"))]
    {
        let _ = args;
        CliExit::Unexpected(disabled_feature_message().to_owned())
    }
}

/// Runs `merry auth` inside an existing Tokio runtime (for `cli_route`).
pub(crate) async fn run_cli_async(args: &Args) -> CliExit {
    #[cfg(feature = "chatgpt-siwc")]
    {
        enabled::run_cli_async(args).await
    }
    #[cfg(not(feature = "chatgpt-siwc"))]
    {
        let _ = args;
        CliExit::Unexpected(disabled_feature_message().to_owned())
    }
}

#[cfg(not(feature = "chatgpt-siwc"))]
fn disabled_feature_message() -> &'static str {
    "`merry auth` requires building Merry with the `chatgpt-siwc` feature"
}

#[cfg(all(test, not(feature = "chatgpt-siwc")))]
mod disabled_tests {
    use super::*;

    #[tokio::test]
    async fn auth_commands_fail_closed_when_chatgpt_siwc_feature_is_disabled() {
        for command in [
            AuthCommand::Login(LoginArgs {
                provider: AuthProvider::Chatgpt,
                reauth: false,
                no_browser: true,
            }),
            AuthCommand::Status(StatusArgs { provider: None }),
            AuthCommand::Logout(LogoutArgs {
                provider: AuthProvider::Chatgpt,
                forget: false,
            }),
        ] {
            let args = Args { command };
            for exit in [run_cli(&args), run_cli_async(&args).await] {
                match exit {
                    CliExit::Unexpected(msg) => assert!(msg.contains("chatgpt-siwc"), "{msg}"),
                    _ => panic!("expected CliExit::Unexpected"),
                }
            }
        }
    }
}
