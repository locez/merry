use super::{ConfigError, MerryConfig, XdgPaths};
use crate::cli_error::{CliError, unexpected};
use merry::coding::{GlobalInstructionSection, GlobalInstructions, MAX_GLOBAL_INSTRUCTIONS_BYTES};
use merry::paths::{HostPathPolicy, canonicalize_clean};
use std::{
    fs,
    io::{self, Read},
    path::Path,
};

/// Loads user-trusted global instructions from `$XDG_CONFIG_HOME/merry/AGENTS.md`
/// and optional `[global].instructions` in `config.toml` under a shared 64 KiB cap.
pub fn load_global_instructions(
    config: Option<&MerryConfig>,
    paths: &XdgPaths,
    host_path_policy: &HostPathPolicy,
) -> Result<Option<GlobalInstructions>, ConfigError> {
    let effective_paths = config.map(MerryConfig::paths).unwrap_or(paths);
    let mut sections = Vec::new();
    if let Some(file_section) = load_global_instructions_file(
        &effective_paths.global_instructions_file(),
        host_path_policy,
    )? {
        sections.push(file_section);
    }
    if let Some(inline) = config.and_then(MerryConfig::global_instructions_inline) {
        sections.push(
            GlobalInstructionSection::new("config.toml", inline).map_err(|error| {
                ConfigError::Invalid(format!("[global].instructions is invalid: {error}"))
            })?,
        );
    }
    if sections.is_empty() {
        return Ok(None);
    }
    GlobalInstructions::new(sections)
        .map(Some)
        .map_err(|error| ConfigError::Invalid(format!("global instructions are invalid: {error}")))
}

/// Runs [`load_global_instructions`] on Tokio's blocking pool so async callers
/// never block the executor on filesystem IO.
pub async fn load_global_instructions_async(
    config: Option<&MerryConfig>,
    paths: &XdgPaths,
    host_path_policy: &HostPathPolicy,
) -> Result<Option<GlobalInstructions>, CliError> {
    let cloned_config = config.cloned();
    let cloned_paths = paths.clone();
    let cloned_policy = host_path_policy.clone();
    tokio::task::spawn_blocking(move || {
        load_global_instructions(cloned_config.as_ref(), &cloned_paths, &cloned_policy)
    })
    .await
    .map_err(unexpected)?
    .map_err(unexpected)
}

fn load_global_instructions_file(
    path: &Path,
    host_path_policy: &HostPathPolicy,
) -> Result<Option<GlobalInstructionSection>, ConfigError> {
    let read_err = |source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    };
    let oversized_err = || {
        ConfigError::Invalid(format!(
            "global instructions file {} exceeds maximum size of {} bytes",
            path.display(),
            MAX_GLOBAL_INSTRUCTIONS_BYTES
        ))
    };

    let lmeta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(read_err(source)),
    };
    let canonical_target = match canonicalize_clean(path) {
        Ok(target) => target,
        Err(source)
            if lmeta.file_type().is_symlink() && source.kind() == io::ErrorKind::NotFound =>
        {
            return Err(ConfigError::Invalid(format!(
                "global instructions symlink {} is dangling (target does not exist)",
                path.display()
            )));
        }
        Err(source) => return Err(read_err(source)),
    };
    if host_path_policy.is_denied_for_read_resolved(&canonical_target)
        || host_path_policy.is_denied_for_read_resolved(path)
    {
        return Err(ConfigError::Invalid(format!(
            "global instructions path {} resolves to a denied path",
            path.display()
        )));
    }

    let non_regular_err = || {
        ConfigError::Invalid(format!(
            "global instructions path {} must be a regular file",
            path.display()
        ))
    };
    let target_meta = fs::metadata(&canonical_target).map_err(read_err)?;
    if !target_meta.is_file() {
        return Err(non_regular_err());
    }

    let mut open = fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = open.open(&canonical_target).map_err(read_err)?;
    let meta = file.metadata().map_err(read_err)?;
    if !meta.is_file() {
        return Err(non_regular_err());
    }

    let max_bytes = MAX_GLOBAL_INSTRUCTIONS_BYTES as u64;
    if meta.len() > max_bytes {
        return Err(oversized_err());
    }
    let mut bytes = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(read_err)?;
    if bytes.len() > MAX_GLOBAL_INSTRUCTIONS_BYTES {
        return Err(oversized_err());
    }

    let text = String::from_utf8(bytes).map_err(|error| {
        ConfigError::Invalid(format!(
            "global instructions file {} is not valid UTF-8: {error}",
            path.display()
        ))
    })?;
    GlobalInstructionSection::new("AGENTS.md", text)
        .map(Some)
        .map_err(|error| {
            ConfigError::Invalid(format!(
                "global instructions file {} is invalid: {error}",
                path.display()
            ))
        })
}
