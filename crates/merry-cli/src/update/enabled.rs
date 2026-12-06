//! Enabled `self-update` orchestration for `merry update` and the 24-hour TUI
//! background update check.

use super::{
    Args, BackgroundUpdateCheck,
    archive::{MAX_BINARY_BYTES, extract_binary_from_tar_gz, extract_binary_from_zip},
    cache::{
        UpdateCheckCache, is_suppressed_by_env, now_unix_secs, read_cache_async,
        write_cache_atomic_async,
    },
    install::{
        ArchiveFormat, InstallKind, ReleaseTarget, check_target_writable, classify_install_path,
        make_executable, replace_executable, resolve_current_exe, verify_staged_binary,
    },
    network::{ReleaseSource, parse_release_version, parse_sha256sum},
};
use crate::{
    cli_exit::CliExit,
    config::{MerryConfig, XdgPaths},
};
use semver::Version;
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const BACKGROUND_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub(super) enum UpdateError {
    #[error(
        "prebuilt binaries are not published for {os}/{arch}; install or upgrade with `cargo install --locked merry-cli`"
    )]
    UnsupportedPlatform { os: String, arch: String },

    #[error("failed to resolve current merry executable path: {source}")]
    ResolveExe {
        #[source]
        source: io::Error,
    },

    #[error("merry at {} is managed by {manager}; {upgrade_hint}", path.display())]
    ManagedInstall {
        path: PathBuf,
        manager: &'static str,
        upgrade_hint: &'static str,
    },

    #[error(
        "merry at {} appears to be installed by Cargo (`cargo install`); \
         upgrade with `cargo install --locked merry-cli` or re-run `merry update --force` to replace it with an official prebuilt binary",
        path.display()
    )]
    CargoInstallRequiresForce { path: PathBuf },

    #[error("directory {} is not writable ({source}); check permissions or install into a user-writable directory", dir.display())]
    PermissionDenied {
        dir: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("invalid version `{raw}` (expected semantic version such as `0.1.5` or `v0.1.5`)")]
    InvalidVersion { raw: String },

    #[error("blocked disallowed release URL {url}: {reason}")]
    DisallowedUrl { url: String, reason: String },

    #[error("release asset `{asset}` exceeds maximum allowed size ({max_bytes} bytes)")]
    ResponseTooLarge { asset: String, max_bytes: u64 },

    #[error("checksum entry for `{asset}` was not found in SHA256SUMS.txt")]
    ChecksumMissing { asset: String },

    #[error("SHA-256 mismatch for `{asset}` (expected {expected}, got {actual})")]
    ChecksumMismatch {
        asset: String,
        expected: String,
        actual: String,
    },

    #[error("archive error: {0}")]
    Archive(String),

    #[error("staged binary verification failed: {reason}")]
    SmokeCheckFailed { reason: String },

    #[error("failed to replace {}: {reason}", path.display())]
    ReplaceFailed { path: PathBuf, reason: String },

    #[error("{0}")]
    Network(String),

    #[error("update cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UpdateOutcome {
    UpToDate {
        current: Version,
        latest: Version,
    },
    CheckAvailable {
        current: Version,
        target: Version,
    },
    Updated {
        from: Version,
        to: Version,
        exe_path: PathBuf,
    },
}

pub(super) struct UpdateContext {
    pub(super) current_version: Version,
    pub(super) target: ReleaseTarget,
    pub(super) exe_path: PathBuf,
    pub(super) source: ReleaseSource,
    pub(super) cache_path: Option<PathBuf>,
    pub(super) run_smoke_check: bool,
}

pub(super) fn current_package_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION"))
        .expect("CARGO_PKG_VERSION should be a valid semantic version")
}

pub(super) fn run_cli(args: &Args) -> CliExit {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return CliExit::Unexpected(error.to_string()),
    };

    runtime.block_on(run_cli_async(args))
}

pub(super) async fn run_cli_async(args: &Args) -> CliExit {
    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    let signal_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_cancel.cancel();
        }
    });

    let result = run_cli_with_cancel(args, &cancel).await;
    signal_task.abort();
    let _ = signal_task.await;

    match result {
        Ok(outcome) => {
            print_outcome(&outcome);
            CliExit::Success
        }
        Err(UpdateError::Cancelled) => CliExit::Failure,
        Err(error) => CliExit::Unexpected(format!("merry update: {error}")),
    }
}

async fn run_cli_with_cancel(
    args: &Args,
    cancel: &CancellationToken,
) -> Result<UpdateOutcome, UpdateError> {
    let target = ReleaseTarget::current()?;
    let exe_path = tokio::task::spawn_blocking(resolve_current_exe)
        .await
        .map_err(|error| UpdateError::Network(format!("failed resolving executable: {error}")))??;
    let cache_path = XdgPaths::from_env()
        .ok()
        .map(|paths| paths.update_check_file());
    let ctx = UpdateContext {
        current_version: current_package_version(),
        target,
        exe_path,
        source: ReleaseSource::github_default(),
        cache_path,
        run_smoke_check: true,
    };
    run_update_with(&ctx, args, cancel).await
}

pub(super) async fn run_update_with(
    ctx: &UpdateContext,
    args: &Args,
    cancel: &CancellationToken,
) -> Result<UpdateOutcome, UpdateError> {
    if !args.check {
        match classify_install_path(&ctx.exe_path) {
            InstallKind::Managed {
                manager,
                upgrade_hint,
            } => {
                return Err(UpdateError::ManagedInstall {
                    path: ctx.exe_path.clone(),
                    manager,
                    upgrade_hint,
                });
            }
            InstallKind::CargoBin if !args.force => {
                return Err(UpdateError::CargoInstallRequiresForce {
                    path: ctx.exe_path.clone(),
                });
            }
            InstallKind::Standard | InstallKind::CargoBin => {}
        }
    }

    let explicit_version = args.version.is_some();
    let target_version = match args.version.as_deref() {
        Some(raw) => parse_release_version(raw)?,
        None => {
            let resolved = ctx
                .source
                .resolve_latest_version(RESOLVE_TIMEOUT, cancel)
                .await?;
            if let Some(cache_path) = ctx.cache_path.clone() {
                let _ = write_cache_atomic_async(
                    cache_path,
                    UpdateCheckCache {
                        checked_at_unix_secs: now_unix_secs(),
                        latest_version: resolved.to_string(),
                    },
                )
                .await;
            }
            resolved
        }
    };

    if !explicit_version && !target_version.pre.is_empty() && !args.force {
        return Ok(UpdateOutcome::UpToDate {
            current: ctx.current_version.clone(),
            latest: ctx.current_version.clone(),
        });
    }

    let already_up_to_date = if explicit_version {
        target_version == ctx.current_version
    } else {
        target_version <= ctx.current_version
    };

    if already_up_to_date && !args.force {
        return Ok(UpdateOutcome::UpToDate {
            current: ctx.current_version.clone(),
            latest: target_version,
        });
    }

    if args.check {
        return Ok(UpdateOutcome::CheckAvailable {
            current: ctx.current_version.clone(),
            target: target_version,
        });
    }

    let writable_exe = ctx.exe_path.clone();
    tokio::task::spawn_blocking(move || check_target_writable(&writable_exe))
        .await
        .map_err(|error| UpdateError::ReplaceFailed {
            path: ctx.exe_path.clone(),
            reason: format!("writability probe task failed: {error}"),
        })??;

    let tag = format!("v{target_version}");
    let archive_name = ctx.target.archive_name(&tag);
    let expected_entry = ctx.target.archive_binary_entry(&tag);

    eprintln!("Downloading Merry {tag} ({})...", ctx.target.triple);
    let sums = ctx
        .source
        .download_sha256sums(&tag, RESOLVE_TIMEOUT, cancel)
        .await?;
    let expected_sha256 = parse_sha256sum(&sums, &archive_name)?;

    let workdir = tokio::task::spawn_blocking(|| {
        tempfile::Builder::new()
            .prefix("merry-update-")
            .tempdir()
            .map_err(|source| UpdateError::Network(format!("failed to create temp dir: {source}")))
    })
    .await
    .map_err(|error| UpdateError::Network(format!("tempdir task failed: {error}")))??;
    let archive_path = workdir.path().join(&archive_name);

    ctx.source
        .download_archive_and_verify(
            &tag,
            &archive_name,
            &expected_sha256,
            &archive_path,
            DOWNLOAD_TIMEOUT,
            cancel,
        )
        .await?;

    let parent_dir = ctx
        .exe_path
        .parent()
        .ok_or_else(|| UpdateError::ReplaceFailed {
            path: ctx.exe_path.clone(),
            reason: "executable path has no parent directory".to_owned(),
        })?
        .to_path_buf();
    let extract_archive = archive_path.clone();
    let extract_entry = expected_entry.clone();
    let archive_format = ctx.target.archive_format;
    let exe_for_error = ctx.exe_path.clone();
    let staged_path =
        tokio::task::spawn_blocking(move || -> Result<tempfile::TempPath, UpdateError> {
            let staged_suffix = if cfg!(windows) { ".exe" } else { ".tmp" };
            let staged_file = tempfile::Builder::new()
                .prefix(".merry-update-staged-")
                .suffix(staged_suffix)
                .tempfile_in(&parent_dir)
                .map_err(|source| UpdateError::PermissionDenied {
                    dir: parent_dir,
                    source,
                })?;
            let staged_path = staged_file.into_temp_path();
            match archive_format {
                ArchiveFormat::TarGz => extract_binary_from_tar_gz(
                    &extract_archive,
                    &extract_entry,
                    &staged_path,
                    MAX_BINARY_BYTES,
                )?,
                ArchiveFormat::Zip => extract_binary_from_zip(
                    &extract_archive,
                    &extract_entry,
                    &staged_path,
                    MAX_BINARY_BYTES,
                )?,
            };
            make_executable(&staged_path).map_err(|source| UpdateError::ReplaceFailed {
                path: exe_for_error,
                reason: format!("failed to set executable permissions: {source}"),
            })?;
            Ok(staged_path)
        })
        .await
        .map_err(|error| {
            UpdateError::Archive(format!("archive extraction task failed: {error}"))
        })??;

    if ctx.run_smoke_check {
        verify_staged_binary(&staged_path, &target_version).await?;
    }

    let target_exe = ctx.exe_path.clone();
    let staged_for_replace = staged_path;
    tokio::task::spawn_blocking(move || replace_executable(&target_exe, &staged_for_replace))
        .await
        .map_err(|error| UpdateError::ReplaceFailed {
            path: ctx.exe_path.clone(),
            reason: format!("executable replacement task failed: {error}"),
        })??;

    Ok(UpdateOutcome::Updated {
        from: ctx.current_version.clone(),
        to: target_version,
        exe_path: ctx.exe_path.clone(),
    })
}

fn print_outcome(outcome: &UpdateOutcome) {
    match outcome {
        UpdateOutcome::UpToDate { current, latest } => {
            if latest == current {
                println!("Merry v{current} is already up to date.");
            } else {
                println!(
                    "Merry v{current} is already up to date (latest stable release: v{latest})."
                );
            }
        }
        UpdateOutcome::CheckAvailable { current, target } => {
            println!("Update available: v{current} -> v{target}. Run `merry update` to install.");
        }
        UpdateOutcome::Updated { from, to, exe_path } => {
            println!("Updated Merry v{from} -> v{to} at {}", exe_path.display());
        }
    }
}

/// Starts the TUI's 24-hour cached background update check.
pub(super) fn start_tui_update_check(config: Option<&MerryConfig>) -> BackgroundUpdateCheck {
    if !config.is_none_or(MerryConfig::update_check_enabled) || is_suppressed_by_env() {
        return BackgroundUpdateCheck::disabled();
    }
    if ReleaseTarget::current().is_err() {
        return BackgroundUpdateCheck::disabled();
    }
    let Ok(exe_path) = resolve_current_exe() else {
        return BackgroundUpdateCheck::disabled();
    };
    if matches!(
        classify_install_path(&exe_path),
        InstallKind::Managed { .. }
    ) {
        return BackgroundUpdateCheck::disabled();
    }
    let Ok(paths) = XdgPaths::from_env() else {
        return BackgroundUpdateCheck::disabled();
    };
    let cache_path = paths.update_check_file();
    let current = current_package_version();
    let (tx, rx) = watch::channel(None);
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let source = ReleaseSource::github_default();

    let task = tokio::spawn(async move {
        if let Some(available) = check_for_tui_update(
            &source,
            &cache_path,
            &current,
            now_unix_secs(),
            &task_cancel,
        )
        .await
        {
            let _ = tx.send(Some(available));
        }
    });

    BackgroundUpdateCheck {
        receiver: Some(rx),
        cancel,
        task: Some(task),
    }
}

/// Checks the 24-hour cache first and falls back to a short-timeout network
/// lookup when stale, returning `Some("vX.Y.Z")` if a newer stable release
/// exists.
pub(super) async fn check_for_tui_update(
    source: &ReleaseSource,
    cache_path: &Path,
    current: &Version,
    now_secs: u64,
    cancel: &CancellationToken,
) -> Option<String> {
    if let Some(cached) = read_cache_async(cache_path.to_path_buf()).await
        && cached.is_fresh(now_secs)
    {
        return newer_stable_tag(&cached.latest_version, current);
    }

    let latest = match source
        .resolve_latest_version(BACKGROUND_CHECK_TIMEOUT, cancel)
        .await
    {
        Ok(version) => version,
        Err(error) => {
            tracing::debug!(error = %error, "background update check skipped");
            return None;
        }
    };

    let _ = write_cache_atomic_async(
        cache_path.to_path_buf(),
        UpdateCheckCache {
            checked_at_unix_secs: now_secs,
            latest_version: latest.to_string(),
        },
    )
    .await;

    if latest.pre.is_empty() && latest > *current {
        Some(format!("v{latest}"))
    } else {
        None
    }
}

fn newer_stable_tag(cached_version: &str, current: &Version) -> Option<String> {
    let parsed = parse_release_version(cached_version).ok()?;
    (parsed.pre.is_empty() && parsed > *current).then(|| format!("v{parsed}"))
}
