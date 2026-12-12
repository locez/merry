use crate::cli::{self, Cli, CliCommand, ExplicitCliFlags};
use crate::cli_error::CliError;
use crate::cli_exit::CliExit;
use crate::cmd;
use crate::config::{MerryConfig, XdgPaths};
use crate::run as run_command;
use merry_app::model_cards::{
    ModelCardRegistry, ModelCardsSyncHandle, ModelCardsSyncService, effective_sync_url,
    is_sync_suppressed_by_env,
};
use merry_tui::{LaunchMode, ModelCardsHost};
use std::sync::Arc;

pub(crate) async fn run(
    cli: Cli,
    explicit_flags: ExplicitCliFlags,
    merry_config: Option<MerryConfig>,
) -> CliExit {
    let sandbox_mode = cli.sandbox_mode();
    let permission_mode = cli.permission_mode();
    let auto_fallback = cli.auto_fallback();
    let trust_workspace = cli.trust_workspace();
    let worktree_gc = matches!(
        cli.command,
        None | Some(CliCommand::Resume(_)) | Some(CliCommand::Run(_))
    )
    .then(|| tokio::task::spawn_blocking(merry::profiles::cleanup_orphaned_worktrees_default));
    let mut update_check = if matches!(cli.command, None | Some(CliCommand::Resume(_))) {
        crate::update::start_tui_update_check(merry_config.as_ref())
    } else {
        crate::update::BackgroundUpdateCheck::disabled()
    };
    let (model_cards_host, mut model_cards_sync_handle) =
        if matches!(cli.command, None | Some(CliCommand::Resume(_))) {
            start_desktop_model_cards()
        } else {
            (None, None)
        };

    let exit = match cli.command {
        None => map_result(
            merry_tui::run_desktop(merry_tui::DesktopRunOptions {
                merry_config: merry_config.as_ref(),
                launch_mode: LaunchMode::New,
                sandbox_mode,
                permission_mode,
                auto_fallback,
                flag_overrides: explicit_flags,
                trust_workspace,
                update_notice: update_check.take_receiver(),
                model_cards: model_cards_host,
            })
            .await,
            cli::root_usage,
        ),
        Some(CliCommand::Resume(args)) => map_result(
            match resolve_resume_launch_mode(args) {
                Ok(mode) => {
                    merry_tui::run_desktop(merry_tui::DesktopRunOptions {
                        merry_config: merry_config.as_ref(),
                        launch_mode: mode,
                        sandbox_mode,
                        permission_mode,
                        auto_fallback,
                        flag_overrides: explicit_flags,
                        trust_workspace,
                        update_notice: update_check.take_receiver(),
                        model_cards: model_cards_host,
                    })
                    .await
                }
                Err(error) => Err(error),
            },
            cli::root_usage,
        ),
        Some(CliCommand::Run(args)) => map_run_result(
            run_command::run(
                &args,
                merry_config.as_ref(),
                sandbox_mode,
                permission_mode,
                auto_fallback,
                explicit_flags,
                trust_workspace,
            )
            .await,
        ),
        Some(CliCommand::Cmd(args)) => {
            map_result(cmd::run(&args, merry_config.as_ref()).await, cli::cmd_usage)
        }
        // `main` answers these before loading config; kept here so the route
        // stays total if that short-circuit ever moves.
        Some(CliCommand::Completions(args)) => crate::completions::print_completions(args.shell),
        Some(CliCommand::Update(args)) => crate::update::run_cli_async(&args).await,
        Some(CliCommand::Auth(args)) => crate::auth::run_cli_async(&args).await,
    };

    update_check.shutdown().await;
    if let Some(handle) = model_cards_sync_handle.as_mut() {
        handle.shutdown().await;
    }

    if let Some(gc_handle) = worktree_gc {
        match tokio::time::timeout(std::time::Duration::from_secs(2), gc_handle).await {
            Ok(Ok(report)) if report.removed_instances > 0 || report.removed_worktrees > 0 => {
                tracing::debug!(
                    removed_instances = report.removed_instances,
                    removed_worktrees = report.removed_worktrees,
                    pruned_repos = report.pruned_repos,
                    skipped_live_instances = report.skipped_live_instances,
                    "cleaned up orphaned subagent worktrees from exited processes"
                );
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "orphaned worktree GC task failed");
            }
            Err(_) => {
                tracing::debug!("orphaned worktree GC still running at CLI exit");
            }
        }
    }
    exit
}

fn resolve_resume_launch_mode(args: cli::ResumeArgs) -> Result<LaunchMode, CliError> {
    match args.session_id {
        Some(raw) => merry::events::SessionId::new(&raw)
            .map(LaunchMode::ResumeSession)
            .map_err(|error| {
                crate::cli_error::usage_error(format!(
                    "resume: invalid session id `{raw}`: {error}"
                ))
            }),
        None => Ok(LaunchMode::ResumePicker),
    }
}

fn map_result(result: Result<(), CliError>, usage: impl FnOnce() -> String) -> CliExit {
    match result {
        Ok(()) | Err(CliError::BrokenPipe) => CliExit::Success,
        Err(CliError::Usage(message)) => CliExit::Usage {
            message,
            usage: usage(),
        },
        Err(CliError::Unexpected(message)) => CliExit::Unexpected(message),
    }
}

fn start_desktop_model_cards() -> (Option<ModelCardsHost>, Option<ModelCardsSyncHandle>) {
    let Ok(paths) = XdgPaths::from_env() else {
        return (None, None);
    };
    let url = effective_sync_url();
    let registry = Arc::new(ModelCardRegistry::load_from_xdg(&paths, &url));
    let sync = ModelCardsSyncService::new(
        Arc::clone(&registry),
        paths.model_cards_cache_file(),
        url,
        merry::HttpProxyPolicy::SystemEnv,
        is_sync_suppressed_by_env(),
    );
    let handle = sync.start_background_sync();
    (
        Some(ModelCardsHost {
            registry,
            sync: Some(sync),
        }),
        Some(handle),
    )
}

fn map_run_result(result: Result<run_command::RunExitStatus, CliError>) -> CliExit {
    match result {
        Ok(run_command::RunExitStatus::Completed | run_command::RunExitStatus::Declined)
        | Err(CliError::BrokenPipe) => CliExit::Success,
        Ok(run_command::RunExitStatus::Incomplete) => CliExit::Failure,
        Err(CliError::Usage(message)) => CliExit::Usage {
            message,
            usage: cli::run_usage(),
        },
        Err(CliError::Unexpected(message)) => CliExit::Unexpected(message),
    }
}

#[cfg(test)]
mod tests {
    use super::map_run_result;
    use crate::cli_exit::CliExit;
    use crate::run::RunExitStatus;

    #[test]
    fn run_incomplete_maps_to_failure_exit() {
        assert!(matches!(
            map_run_result(Ok(RunExitStatus::Incomplete)),
            CliExit::Failure
        ));
    }

    #[test]
    fn run_completed_maps_to_success_exit() {
        assert!(matches!(
            map_run_result(Ok(RunExitStatus::Completed)),
            CliExit::Success
        ));
    }

    #[test]
    fn run_declined_maps_to_success_exit() {
        assert!(matches!(
            map_run_result(Ok(RunExitStatus::Declined)),
            CliExit::Success
        ));
    }
}
