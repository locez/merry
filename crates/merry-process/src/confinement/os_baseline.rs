//! Single-source-of-truth OS baseline path tables shared between sandbox
//! launch construction and pre-execution external-path preflight.

use merry_core::host_paths::resolve_path_with_existing_ancestor;
use merry_runtime::PathAccess;
use std::path::Path;

pub(super) const READ_ONLY_DIRECTORIES: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt",
    "/nix/store",
    "/nix/var/nix/profiles",
    "/run/current-system/sw",
    "/home/linuxbrew/.linuxbrew",
    "/proc",
    "/sys",
    "/etc/ld.so.conf.d",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/pki",
    "/etc/alternatives",
];

pub(super) const READ_ONLY_FILES: &[&str] = &[
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/protocols",
    "/etc/services",
    "/etc/gai.conf",
    "/etc/mime.types",
    "/etc/passwd",
    "/etc/group",
    "/etc/localtime",
    "/etc/gitconfig",
];

pub(super) const READ_WRITE_DIRECTORIES: &[&str] =
    &["/tmp", "/var/tmp", "/dev", "/dev/shm", "/dev/pts"];

#[cfg(target_os = "macos")]
pub(super) const MACOS_READ_ONLY_DIRECTORIES: &[&str] = &[
    "/System",
    "/Library",
    "/private/etc",
    "/private/var/select",
    "/Applications/Xcode.app",
];

fn matches_prefix(resolved: &Path, dirs: &[&str]) -> bool {
    dirs.iter().any(|d| {
        resolved.starts_with(d)
            || resolved.starts_with(resolve_path_with_existing_ancestor(Path::new(d)))
    })
}

/// Returns whether `resolved` is already covered at `access` by OS sandbox baselines.
pub(crate) fn is_os_baseline_path(resolved: &Path, access: PathAccess, tmp: &Path) -> bool {
    if access == PathAccess::Deny {
        return false;
    }
    if resolved.starts_with(resolve_path_with_existing_ancestor(tmp))
        || matches_prefix(resolved, READ_WRITE_DIRECTORIES)
    {
        return true;
    }
    if access == PathAccess::ReadWrite {
        return false;
    }
    #[cfg(target_os = "macos")]
    if matches_prefix(resolved, MACOS_READ_ONLY_DIRECTORIES) {
        return true;
    }
    matches_prefix(resolved, READ_ONLY_DIRECTORIES)
        || READ_ONLY_FILES.iter().any(|f| {
            resolved == Path::new(f)
                || resolved == resolve_path_with_existing_ancestor(Path::new(f))
        })
}
