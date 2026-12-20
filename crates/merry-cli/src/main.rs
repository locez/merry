//! Merry terminal client and headless agent entrypoint.

mod auth;
mod cli;
mod cli_exit;
mod cli_route;
mod cmd;
mod completions;
mod headless_review;
mod mcp;
mod observability;
mod run;
#[cfg(test)]
mod testing;
mod update;

use merry_app::{
    cli_error, coding, config, mcp_tools, permission_prompt, preferences, program_status,
    provider_config, runtime_config, runtime_selection, session_id, session_list, tool_display,
    workspace_permissions, workspace_trust,
};

use clap::Parser;
use config::{MerryConfig, XdgPaths};
use std::env;

use cli::Cli;
use cli_exit::CliExit;
use runtime_config::{effective_log_settings, validate_loaded_config};

fn main() -> CliExit {
    merry::process::maybe_run_sandbox_helper();
    update::cleanup_stale_binary();

    let argv = env::args_os().collect::<Vec<_>>();
    let mut cli = match Cli::try_parse_from(argv.clone()) {
        Ok(cli) => cli,
        Err(error) => return CliExit::Clap(error),
    };

    // Completion scripts, `merry update`, and `merry auth` do not depend on
    // `config.toml` loading cleanly so users can still generate completions,
    // upgrade, or sign in before a valid config exists. `merry mcp` likewise
    // runs synchronously here without loading provider credentials, logs, or
    // runtime defaults (while still reading optional `config.toml` for
    // `[mcp.*]` conflict checks and listing).
    if let Some(cli::CliCommand::Completions(args)) = &cli.command {
        return completions::print_completions(args.shell);
    }
    if let Some(cli::CliCommand::Update(args)) = &cli.command {
        return update::run_cli(args);
    }
    if let Some(cli::CliCommand::Auth(args)) = &cli.command {
        return auth::run_cli(args);
    }
    if let Some(cli::CliCommand::Mcp(args)) = &cli.command {
        return mcp::run_cli(args);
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
