//! Sandbox helper binary discovery for production and Cargo test layouts.

use merry_runtime::ProcessRunnerError;
use std::{
    env,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use super::{HELPER_ENV, SELF_EXEC_HELPER_REGISTERED};

const HELPER_BINARY_NAME: &str = "merry-sandbox-helper";

pub(crate) fn helper_program() -> Result<PathBuf, ProcessRunnerError> {
    let explicit = explicit_helper_program();
    let current = env::current_exe().ok();
    let fallback_target_dir = if current
        .as_deref()
        .and_then(cargo_test_profile_dir)
        .is_some()
    {
        let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .or_else(|| option_env!("CARGO_MANIFEST_DIR").map(PathBuf::from));
        let explicit_target_dir = env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
        cargo_fallback_target_dir(manifest_dir.as_deref(), explicit_target_dir.as_deref())
    } else {
        None
    };
    let self_exec_registered = SELF_EXEC_HELPER_REGISTERED.load(Ordering::Acquire);
    #[cfg(target_os = "linux")]
    let proc_self_exe_exists = Path::new("/proc/self/exe").exists();
    #[cfg(not(target_os = "linux"))]
    let proc_self_exe_exists = false;

    resolve_helper_program(
        explicit,
        current.as_deref(),
        fallback_target_dir.as_deref(),
        self_exec_registered,
        proc_self_exe_exists,
    )
}

pub(crate) fn explicit_helper_program() -> Option<PathBuf> {
    env::var_os(HELPER_ENV)
        .filter(|value| Path::new(value).is_file())
        .map(PathBuf::from)
}

fn resolve_helper_program(
    explicit: Option<PathBuf>,
    current_exe: Option<&Path>,
    fallback_target_dir: Option<&Path>,
    self_exec_registered: bool,
    proc_self_exe_exists: bool,
) -> Result<PathBuf, ProcessRunnerError> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(current) = current_exe
        && let Some(profile_dir) = cargo_test_profile_dir(current)
    {
        let helper = profile_dir.join(HELPER_BINARY_NAME);
        if helper.is_file() {
            return Ok(helper);
        }
        if let Some(target_dir) = fallback_target_dir
            && let Some(split_helper) = split_build_dir_helper(profile_dir, target_dir)
        {
            return Ok(split_helper);
        }
        let fallback_hint = fallback_target_dir
            .and_then(|target_dir| {
                profile_dir
                    .file_name()
                    .map(|profile| target_dir.join(profile).join(HELPER_BINARY_NAME))
            })
            .filter(|candidate| candidate != &helper)
            .map(|candidate| format!(" (or `{}`)", candidate.display()))
            .unwrap_or_default();
        return Err(ProcessRunnerError::infrastructure(format!(
            "sandbox helper binary `{}`{fallback_hint} was not found; build it first with `cargo build -p merry-process --bin merry-sandbox-helper` or set {HELPER_ENV} (refusing to re-exec test binary `{}`)",
            helper.display(),
            current.display()
        )));
    }
    if !self_exec_registered {
        return Err(ProcessRunnerError::infrastructure(format!(
            "workspace sandbox helper is unavailable: current executable did not register `merry_process::sandbox_helper_requested()` at startup; build `merry-sandbox-helper` or set {HELPER_ENV} to a helper binary path"
        )));
    }
    // On Linux, `env::current_exe()` reads `/proc/self/exe` into a path string
    // that becomes `... (deleted)` once the running binary is replaced or
    // unlinked during an in-place upgrade, causing `ENOENT` on spawn. Spawning
    // `/proc/self/exe` directly executes the kernel's live open inode for this
    // process, avoiding both `ENOENT` and policy-schema skew against a newer
    // binary installed at the old path.
    if cfg!(target_os = "linux") && proc_self_exe_exists {
        return Ok(PathBuf::from("/proc/self/exe"));
    }
    if let Some(current) = current_exe {
        return Ok(current.to_path_buf());
    }
    Err(ProcessRunnerError::infrastructure(
        "could not resolve current executable for workspace sandbox helper",
    ))
}

fn cargo_test_profile_dir(current: &Path) -> Option<&Path> {
    let parent = current.parent()?;
    if parent.file_name()? == "deps" {
        parent.parent()
    } else if parent.file_name()? == "out" {
        // Cargo 1.100+ places test binaries at `<profile>/build/<pkg>/<hash>/out/<bin>`.
        let build_dir = parent.parent()?.parent()?.parent()?;
        if build_dir.file_name()? != "build" {
            return None;
        }
        build_dir.parent()
    } else {
        None
    }
}

/// Resolves the Cargo artifact `target-dir` used when `build.build-dir` places
/// test binaries outside the workspace `target/` directory (Cargo 1.91+).
fn cargo_fallback_target_dir(
    manifest_dir: Option<&Path>,
    explicit_target_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(target_dir) = explicit_target_dir.filter(|path| !path.as_os_str().is_empty()) {
        if target_dir.is_absolute() {
            return Some(target_dir.to_path_buf());
        }
        let base = manifest_dir
            .and_then(outermost_cargo_manifest_dir)
            .or(manifest_dir);
        return Some(base.map_or_else(|| target_dir.to_path_buf(), |root| root.join(target_dir)));
    }

    let manifest_dir = manifest_dir?;
    manifest_dir
        .ancestors()
        .find(|ancestor| ancestor.join("Cargo.toml").is_file() && ancestor.join("target").is_dir())
        .map(|ancestor| ancestor.join("target"))
}

fn outermost_cargo_manifest_dir(manifest_dir: &Path) -> Option<&Path> {
    manifest_dir
        .ancestors()
        .filter(|ancestor| ancestor.join("Cargo.toml").is_file())
        .last()
}

fn split_build_dir_helper(profile_dir: &Path, fallback_target_dir: &Path) -> Option<PathBuf> {
    let profile_name = profile_dir.file_name()?;
    if let Some(target_triple) = profile_dir.parent().and_then(Path::file_name) {
        let triple_candidate = fallback_target_dir
            .join(target_triple)
            .join(profile_name)
            .join(HELPER_BINARY_NAME);
        if triple_candidate.is_file() {
            return Some(triple_candidate);
        }
    }

    let host_candidate = fallback_target_dir
        .join(profile_name)
        .join(HELPER_BINARY_NAME);
    host_candidate.is_file().then_some(host_candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn helper_resolution_handles_cargo_test_layouts_and_fails_closed_without_recursion() {
        let temp = tempfile::tempdir().expect("tempdir");
        let profile = temp.path().join("target/debug");
        let deps_bin = profile.join("deps/merry_process-123456");
        let build_bin = profile.join("build/merry-process/abcdef01/out/merry_process-abcdef01");
        fs::create_dir_all(deps_bin.parent().expect("deps dir")).expect("create deps dir");
        fs::create_dir_all(build_bin.parent().expect("out dir")).expect("create out dir");

        assert_eq!(cargo_test_profile_dir(&deps_bin), Some(profile.as_path()));
        assert_eq!(cargo_test_profile_dir(&build_bin), Some(profile.as_path()));
        assert_eq!(cargo_test_profile_dir(&profile.join("merry")), None);

        // Missing helper in both Cargo test layouts must fail closed rather than
        // falling back to `/proc/self/exe` (which would recursively re-run libtest).
        for test_bin in [&deps_bin, &build_bin] {
            let error = resolve_helper_program(None, Some(test_bin), None, true, true)
                .expect_err("missing test helper must fail closed");
            let message = error.to_string();
            assert!(message.contains("merry-sandbox-helper"), "{message}");
            assert!(
                message.contains("refusing to re-exec test binary"),
                "{message}"
            );
        }

        // An explicit helper path still overrides Cargo test layout discovery.
        let explicit = temp.path().join("custom-helper");
        assert_eq!(
            resolve_helper_program(Some(explicit.clone()), Some(&deps_bin), None, false, true)
                .expect("explicit helper succeeds"),
            explicit
        );

        // Once merry-sandbox-helper exists, both Cargo test layouts resolve to it.
        let helper = profile.join("merry-sandbox-helper");
        fs::write(&helper, b"").expect("create helper stub");
        assert_eq!(
            resolve_helper_program(None, Some(&deps_bin), None, false, true)
                .expect("deps test resolves helper"),
            helper
        );
        assert_eq!(
            resolve_helper_program(None, Some(&build_bin), None, false, true)
                .expect("build out test resolves helper"),
            helper
        );

        // Non-test executables that never called `sandbox_helper_requested()` in
        // `main()` (e.g. Python/Rust SDK hosts) must also fail closed.
        let host_bin = temp.path().join("python3");
        let unregistered = resolve_helper_program(None, Some(&host_bin), None, false, true)
            .expect_err("unregistered host executable must fail closed");
        assert!(
            unregistered
                .to_string()
                .contains("sandbox_helper_requested"),
            "{unregistered}"
        );

        // A registered `merry` binary resolves to `/proc/self/exe` on Linux (when
        // available) or `current_exe` otherwise.
        let merry_bin = profile.join("merry");
        let resolved = resolve_helper_program(None, Some(&merry_bin), None, true, true)
            .expect("registered binary");
        if cfg!(target_os = "linux") {
            assert_eq!(resolved, PathBuf::from("/proc/self/exe"));
        } else {
            assert_eq!(resolved, merry_bin);
        }
        assert_eq!(
            resolve_helper_program(None, Some(&merry_bin), None, true, false)
                .expect("registered binary without /proc/self/exe"),
            merry_bin
        );
    }

    #[test]
    fn helper_resolution_supports_split_cargo_build_dir_and_target_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let crate_dir = workspace.join("crates/merry-tools");
        let target_dir = workspace.join("target");
        let build_cache = temp.path().join("cache/4b/8b1ee33f0c8bfb");
        let deps_bin = build_cache.join("debug/deps/merry_tools-123456");
        let build_out_bin =
            build_cache.join("debug/build/merry-tools/abcdef01/out/merry_tools-abcdef01");

        fs::create_dir_all(&crate_dir).expect("create crate dir");
        fs::create_dir_all(target_dir.join("debug")).expect("create target/debug");
        fs::create_dir_all(deps_bin.parent().expect("deps dir")).expect("create deps dir");
        fs::create_dir_all(build_out_bin.parent().expect("out dir")).expect("create out dir");
        fs::write(workspace.join("Cargo.toml"), "[workspace]\n").expect("write workspace manifest");
        fs::write(crate_dir.join("Cargo.toml"), "[package]\n").expect("write crate manifest");

        let resolved_target = cargo_fallback_target_dir(Some(&crate_dir), None);
        assert_eq!(resolved_target.as_deref(), Some(target_dir.as_path()));

        // Missing helper in both build-dir and fallback target-dir still fails closed
        // and reports both checked locations.
        let error = resolve_helper_program(
            None,
            Some(&deps_bin),
            resolved_target.as_deref(),
            true,
            true,
        )
        .expect_err("missing split helper must fail closed");
        let message = error.to_string();
        assert!(
            message.contains(
                &target_dir
                    .join("debug/merry-sandbox-helper")
                    .display()
                    .to_string()
            ),
            "{message}"
        );
        assert!(
            message.contains("refusing to re-exec test binary"),
            "{message}"
        );

        // Once built into `<workspace>/target/debug`, both deps and Cargo 1.100+ out
        // test layouts inside the separate build-dir resolve to it.
        let host_helper = target_dir.join("debug/merry-sandbox-helper");
        fs::write(&host_helper, b"").expect("create host helper stub");
        for test_bin in [&deps_bin, &build_out_bin] {
            assert_eq!(
                resolve_helper_program(
                    None,
                    Some(test_bin),
                    resolved_target.as_deref(),
                    false,
                    true
                )
                .expect("split build-dir resolves workspace helper"),
                host_helper
            );
        }

        // An explicit `--target <triple>` layout prefers `<target-dir>/<triple>/<profile>`.
        let triple_deps_bin =
            build_cache.join("x86_64-unknown-linux-gnu/debug/deps/merry_tools-123456");
        let triple_helper = target_dir.join("x86_64-unknown-linux-gnu/debug/merry-sandbox-helper");
        fs::create_dir_all(triple_deps_bin.parent().expect("triple deps dir"))
            .expect("create triple deps dir");
        fs::create_dir_all(triple_helper.parent().expect("triple helper dir"))
            .expect("create triple helper dir");
        fs::write(&triple_helper, b"").expect("create triple helper stub");
        assert_eq!(
            resolve_helper_program(
                None,
                Some(&triple_deps_bin),
                resolved_target.as_deref(),
                false,
                true,
            )
            .expect("triple split build-dir prefers matching triple helper"),
            triple_helper
        );

        // Explicit relative CARGO_TARGET_DIR anchors to the workspace root, and absolute
        // CARGO_TARGET_DIR is preserved directly.
        assert_eq!(
            cargo_fallback_target_dir(Some(&crate_dir), Some(Path::new("alt-target"))),
            Some(workspace.join("alt-target"))
        );
        let abs_target = temp.path().join("external-target");
        assert_eq!(
            cargo_fallback_target_dir(Some(&crate_dir), Some(&abs_target)),
            Some(abs_target)
        );
    }
}
