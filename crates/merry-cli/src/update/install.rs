//! Platform target resolution, install-source detection, smoke checking, and
//! atomic executable replacement for `merry update`.

use super::enabled::UpdateError;
use semver::Version;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::process::Command;

const SMOKE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArchiveFormat {
    TarGz,
    Zip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReleaseTarget {
    pub(super) triple: &'static str,
    pub(super) archive_format: ArchiveFormat,
    pub(super) binary_name: &'static str,
}

impl ReleaseTarget {
    pub(super) fn current() -> Result<Self, UpdateError> {
        Self::for_platform(std::env::consts::OS, std::env::consts::ARCH)
    }

    pub(super) fn for_platform(os: &str, arch: &str) -> Result<Self, UpdateError> {
        match (os, arch) {
            ("linux", "x86_64") => Ok(Self {
                triple: "x86_64-unknown-linux-musl",
                archive_format: ArchiveFormat::TarGz,
                binary_name: "merry",
            }),
            ("linux", "aarch64") => Ok(Self {
                triple: "aarch64-unknown-linux-musl",
                archive_format: ArchiveFormat::TarGz,
                binary_name: "merry",
            }),
            ("macos", "aarch64") => Ok(Self {
                triple: "aarch64-apple-darwin",
                archive_format: ArchiveFormat::TarGz,
                binary_name: "merry",
            }),
            ("macos", "x86_64") => Ok(Self {
                triple: "x86_64-apple-darwin",
                archive_format: ArchiveFormat::TarGz,
                binary_name: "merry",
            }),
            ("windows", "x86_64") => Ok(Self {
                triple: "x86_64-pc-windows-msvc",
                archive_format: ArchiveFormat::Zip,
                binary_name: "merry.exe",
            }),
            _ => Err(UpdateError::UnsupportedPlatform {
                os: os.to_owned(),
                arch: arch.to_owned(),
            }),
        }
    }

    pub(super) fn archive_name(&self, tag: &str) -> String {
        let ext = match self.archive_format {
            ArchiveFormat::TarGz => "tar.gz",
            ArchiveFormat::Zip => "zip",
        };
        format!("merry-{tag}-{}.{ext}", self.triple)
    }

    pub(super) fn archive_binary_entry(&self, tag: &str) -> String {
        format!("merry-{tag}-{}/{}", self.triple, self.binary_name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum InstallKind {
    Standard,
    Managed {
        manager: &'static str,
        upgrade_hint: &'static str,
    },
    CargoBin,
}

/// Resolves the canonical path to the running `merry` executable.
pub(super) fn resolve_current_exe() -> Result<PathBuf, UpdateError> {
    let exe = std::env::current_exe().map_err(|source| UpdateError::ResolveExe { source })?;
    Ok(fs::canonicalize(&exe).unwrap_or(exe))
}

/// Classifies an executable path to prevent overwriting package-managed binaries.
pub(super) fn classify_install_path(path: &Path) -> InstallKind {
    let normalized = path.to_string_lossy().replace('\\', "/");

    if normalized.starts_with("/nix/store/") {
        return InstallKind::Managed {
            manager: "Nix",
            upgrade_hint: "update your Nix flake or Home Manager configuration instead",
        };
    }
    if normalized.starts_with("/opt/homebrew/")
        || normalized.starts_with("/usr/local/Cellar/")
        || normalized.starts_with("/home/linuxbrew/")
    {
        return InstallKind::Managed {
            manager: "Homebrew",
            upgrade_hint: "run `brew upgrade merry` instead",
        };
    }
    if normalized.starts_with("/snap/") {
        return InstallKind::Managed {
            manager: "Snap",
            upgrade_hint: "run `snap refresh merry` instead",
        };
    }
    if normalized.starts_with("/var/lib/flatpak/") || normalized.contains("/.local/share/flatpak/")
    {
        return InstallKind::Managed {
            manager: "Flatpak",
            upgrade_hint: "update via `flatpak update` instead",
        };
    }
    if normalized.starts_with("/usr/bin/") || normalized.starts_with("/bin/") {
        return InstallKind::Managed {
            manager: "the system package manager",
            upgrade_hint: "upgrade Merry through your OS package manager instead",
        };
    }
    if normalized.contains("/.cargo/bin/") {
        return InstallKind::CargoBin;
    }

    InstallKind::Standard
}

/// Verifies the directory containing `exe_path` is writable before downloading.
pub(super) fn check_target_writable(exe_path: &Path) -> Result<(), UpdateError> {
    let parent = exe_path
        .parent()
        .ok_or_else(|| UpdateError::ReplaceFailed {
            path: exe_path.to_path_buf(),
            reason: "executable path has no parent directory".to_owned(),
        })?;
    let probe = tempfile::Builder::new()
        .prefix(".merry-update-probe-")
        .tempfile_in(parent)
        .map_err(|source| UpdateError::PermissionDenied {
            dir: parent.to_path_buf(),
            source,
        })?;
    drop(probe);
    Ok(())
}

/// Ensures executable permissions (`0755`) on Unix staging binaries.
pub(super) fn make_executable(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Runs `<staged_exe> --version` to verify the extracted binary executes and
/// reports the expected semantic version before replacing the installed binary.
pub(super) async fn verify_staged_binary(
    staged_exe: &Path,
    expected_version: &Version,
) -> Result<(), UpdateError> {
    let mut cmd = Command::new(staged_exe);
    cmd.arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let output = tokio::time::timeout(SMOKE_CHECK_TIMEOUT, cmd.output())
        .await
        .map_err(|_| UpdateError::SmokeCheckFailed {
            reason: format!(
                "timed out after {}s waiting for staged binary `--version`",
                SMOKE_CHECK_TIMEOUT.as_secs()
            ),
        })?
        .map_err(|source| UpdateError::SmokeCheckFailed {
            reason: format!("failed to execute staged binary: {source}"),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(UpdateError::SmokeCheckFailed {
            reason: format!(
                "staged binary exited with {} ({})",
                output.status,
                stderr.trim()
            ),
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout_matches_version(&stdout, expected_version) {
        return Err(UpdateError::SmokeCheckFailed {
            reason: format!(
                "staged binary reported `{}` instead of expected version `{expected_version}`",
                stdout.trim()
            ),
        });
    }
    Ok(())
}

/// Checks whether `--version` output contains `expected` as a standalone
/// whitespace-delimited token (with optional leading `v`), avoiding substring
/// false positives such as `0.2.0-rc.1` or `10.2.0`.
pub(super) fn stdout_matches_version(stdout: &str, expected: &Version) -> bool {
    let expected = expected.to_string();
    stdout
        .split_whitespace()
        .any(|token| token == expected || token.strip_prefix('v') == Some(expected.as_str()))
}

/// Atomically replaces `target_exe` with `staged_exe` (which must reside in the
/// same parent directory as `target_exe`).
pub(super) fn replace_executable(target_exe: &Path, staged_exe: &Path) -> Result<(), UpdateError> {
    #[cfg(unix)]
    {
        fs::rename(staged_exe, target_exe).map_err(|source| UpdateError::ReplaceFailed {
            path: target_exe.to_path_buf(),
            reason: source.to_string(),
        })
    }

    #[cfg(windows)]
    {
        let backup = stale_backup_path(target_exe);
        let _ = fs::remove_file(&backup);
        fs::rename(target_exe, &backup).map_err(|source| UpdateError::ReplaceFailed {
            path: target_exe.to_path_buf(),
            reason: format!("failed to move current executable aside: {source}"),
        })?;
        if let Err(source) = fs::rename(staged_exe, target_exe) {
            let _ = fs::rename(&backup, target_exe);
            return Err(UpdateError::ReplaceFailed {
                path: target_exe.to_path_buf(),
                reason: format!("failed to move new executable into place: {source}"),
            });
        }
        // Removing the running `.old` file typically fails on Windows until the
        // process exits; `cleanup_stale_binary` removes it on the next launch.
        let _ = fs::remove_file(&backup);
        Ok(())
    }
}

/// Best-effort cleanup of a previous Windows self-update backup file.
pub(super) fn cleanup_stale_binary() {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        cleanup_stale_binary_at(&exe);
    }
}

#[cfg(any(windows, test))]
pub(super) fn cleanup_stale_binary_at(exe_path: &Path) {
    let backup = stale_backup_path(exe_path);
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }
}

#[cfg(any(windows, test))]
pub(super) fn stale_backup_path(exe_path: &Path) -> PathBuf {
    let mut name = exe_path.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}
