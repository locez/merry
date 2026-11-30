//! Merry terminal client and headless agent entrypoint.

mod apply_patch_argument;
mod cli;
mod cli_error;
mod cli_exit;
mod cli_route;
mod cmd;
mod coding;
mod completions;
mod config;
mod headless_review;
mod herdr;
mod mcp_tools;
mod observability;
mod permission_prompt;
mod program_status;
mod provider_config;
mod provider_management;
mod run;
mod runtime_config;
mod runtime_selection;
mod session_id;
mod testing;
mod text;
mod tool_display;
mod tui;
#[cfg(feature = "web")]
mod web;
mod workspace_trust;

use clap::Parser;
use config::{MerryConfig, XdgPaths};
use std::env;

use cli::Cli;
use cli_exit::CliExit;
use runtime_config::{effective_log_settings, validate_loaded_config};

fn main() -> CliExit {
    merry::process::maybe_run_sandbox_helper();

    let argv = env::args_os().collect::<Vec<_>>();
    let mut cli = match Cli::try_parse_from(argv.clone()) {
        Ok(cli) => cli,
        Err(error) => return CliExit::Clap(error),
    };

    // Completion scripts come straight from the clap definition; they must
    // print even when no config exists yet or the current one fails to load.
    if let Some(cli::CliCommand::Completions(args)) = &cli.command {
        return completions::print_completions(args.shell);
    }

    let config_paths = match XdgPaths::from_env() {
        Ok(paths) => paths,
        Err(error) => return CliExit::Unexpected(error.to_string()),
    };
    let _config = match MerryConfig::load_optional(&config_paths) {
        Ok(config) => config,
        Err(error) => return CliExit::Unexpected(error.to_string()),
    };
    if let Err(error) = validate_loaded_config(_config.as_ref(), &config_paths) {
        return CliExit::Unexpected(error.to_string());
    }
    let explicit_flags = cli.explicit_flags();
    if let Some(config) = _config.as_ref() {
        let defaults = match config.cli_defaults() {
            Ok(defaults) => defaults,
            Err(error) => return CliExit::Unexpected(error.to_string()),
        };
        if let Err(error) = cli.apply_defaults(defaults) {
            return CliExit::Unexpected(error);
        }
    }
    let log_settings = match effective_log_settings(_config.as_ref(), &config_paths) {
        Ok(settings) => settings,
        Err(error) => return CliExit::Unexpected(error.to_string()),
    };

    let _observability_guard = match observability::init_observability(log_settings.as_ref()) {
        Ok(guard) => guard,
        Err(error) => return CliExit::Unexpected(error.to_string()),
    };

    if cli.is_product_surface() && cli.is_implicit_host_fallback() {
        let reason =
            if !cfg!(feature = "sandbox") && cfg!(any(target_os = "linux", target_os = "macos")) {
                "this build was compiled without the `sandbox` feature"
            } else {
                "this platform has no kernel workspace sandbox"
            };
        tracing::warn!("{reason}; defaulting to host mode (--sandbox off)");
        eprintln!(
            "merry: {reason}; running in host mode (--sandbox off). Pass --sandbox off explicitly to silence this notice."
        );
    }

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return CliExit::Unexpected(err.to_string()),
    };

    runtime.block_on(cli_route::run(cli, explicit_flags, _config))
}
