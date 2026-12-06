//! Built-in `merry update` self-updater and 24-hour TUI update check.
//!
//! All network, archive, and binary-replacement dependencies are isolated behind
//! the opt-in `self-update` Cargo feature so distro, Nix, and default source
//! builds stay lean and fail closed.

use crate::cli_exit::CliExit;
use crate::config::MerryConfig;
#[cfg(feature = "self-update")]
use tokio::{sync::watch, task::JoinHandle};
#[cfg(feature = "self-update")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "self-update")]
mod archive;
#[cfg(feature = "self-update")]
mod cache;
#[cfg(feature = "self-update")]
mod enabled;
#[cfg(feature = "self-update")]
mod install;
#[cfg(feature = "self-update")]
mod network;
#[cfg(all(test, feature = "self-update"))]
mod tests;

/// Arguments for `merry update`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct Args {
    #[arg(
        long,
        help = "Check whether a newer Merry release is available without installing"
    )]
    pub(crate) check: bool,

    #[arg(
        long,
        value_name = "VERSION",
        help = "Install a specific release version (e.g. 0.1.5 or v0.1.5)"
    )]
    pub(crate) version: Option<String>,

    #[arg(
        long,
        help = "Reinstall the target version or bypass install-source warnings"
    )]
    pub(crate) force: bool,
}

/// Owned handle for the TUI's optional 24-hour background update check.
pub(crate) struct BackgroundUpdateCheck {
    #[cfg(feature = "self-update")]
    receiver: Option<watch::Receiver<Option<String>>>,
    #[cfg(feature = "self-update")]
    cancel: CancellationToken,
    #[cfg(feature = "self-update")]
    task: Option<JoinHandle<()>>,
}

impl BackgroundUpdateCheck {
    pub(crate) fn disabled() -> Self {
        Self {
            #[cfg(feature = "self-update")]
            receiver: None,
            #[cfg(feature = "self-update")]
            cancel: CancellationToken::new(),
            #[cfg(feature = "self-update")]
            task: None,
        }
    }

    pub(crate) fn take_receiver(&mut self) -> Option<tokio::sync::watch::Receiver<Option<String>>> {
        #[cfg(feature = "self-update")]
        {
            self.receiver.take()
        }
        #[cfg(not(feature = "self-update"))]
        {
            None
        }
    }

    pub(crate) async fn shutdown(self) {
        #[cfg(feature = "self-update")]
        {
            self.cancel.cancel();
            if let Some(task) = self.task
                && let Err(error) = task.await
            {
                tracing::debug!(error = %error, "background update check task ended with join error");
            }
        }
    }
}

/// Removes a leftover `merry.exe.old` staging file left by an earlier Windows
/// self-update. No-op on Unix or when self-update is disabled.
pub(crate) fn cleanup_stale_binary() {
    #[cfg(feature = "self-update")]
    install::cleanup_stale_binary();
}

/// Executes `merry update` on a dedicated runtime (for `main` short-circuit).
pub(crate) fn run_cli(args: &Args) -> CliExit {
    #[cfg(feature = "self-update")]
    {
        enabled::run_cli(args)
    }
    #[cfg(not(feature = "self-update"))]
    {
        let _ = args;
        CliExit::Unexpected(disabled_feature_message().to_owned())
    }
}

/// Executes `merry update` inside an existing Tokio runtime (for `cli_route`).
pub(crate) async fn run_cli_async(args: &Args) -> CliExit {
    #[cfg(feature = "self-update")]
    {
        enabled::run_cli_async(args).await
    }
    #[cfg(not(feature = "self-update"))]
    {
        let _ = args;
        CliExit::Unexpected(disabled_feature_message().to_owned())
    }
}

/// Starts the TUI's 24-hour cached background update check when enabled.
pub(crate) fn start_tui_update_check(config: Option<&MerryConfig>) -> BackgroundUpdateCheck {
    #[cfg(feature = "self-update")]
    {
        enabled::start_tui_update_check(config)
    }
    #[cfg(not(feature = "self-update"))]
    {
        let _ = config;
        BackgroundUpdateCheck::disabled()
    }
}

#[cfg(not(feature = "self-update"))]
fn disabled_feature_message() -> &'static str {
    "merry update is not enabled in this build (compiled without `--features self-update`).\n\
     Upgrade using your installation method (package manager, `cargo install --locked merry-cli`, \
     or prebuilt releases at https://github.com/locez/merry/releases)."
}

#[cfg(all(test, not(feature = "self-update")))]
mod disabled_tests {
    use super::*;

    #[tokio::test]
    async fn disabled_self_update_fails_closed_with_upgrade_guidance() {
        let args = Args {
            check: false,
            version: None,
            force: false,
        };
        for exit in [run_cli(&args), run_cli_async(&args).await] {
            match exit {
                CliExit::Unexpected(message) => {
                    assert!(message.contains("self-update"), "{message}");
                    assert!(message.contains("releases"), "{message}");
                }
                _ => panic!("expected CliExit::Unexpected when self-update feature is disabled"),
            }
        }
    }

    #[tokio::test]
    async fn disabled_tui_update_check_returns_inert_handle() {
        let mut handle = start_tui_update_check(None);
        assert!(handle.take_receiver().is_none());
        handle.shutdown().await;
    }
}
