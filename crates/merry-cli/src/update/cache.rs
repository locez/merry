//! 24-hour disk cache and environment suppression for the TUI update check.

use serde::{Deserialize, Serialize};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Minimum interval between background update checks in interactive TUI sessions.
pub(super) const UPDATE_CHECK_TTL_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateCheckCache {
    pub(super) checked_at_unix_secs: u64,
    pub(super) latest_version: String,
}

impl UpdateCheckCache {
    pub(super) fn is_fresh(&self, now_unix_secs: u64) -> bool {
        now_unix_secs.saturating_sub(self.checked_at_unix_secs) < UPDATE_CHECK_TTL_SECS
    }
}

pub(super) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

pub(super) async fn read_cache_async(path: PathBuf) -> Option<UpdateCheckCache> {
    tokio::task::spawn_blocking(move || read_cache(&path))
        .await
        .ok()
        .flatten()
}

pub(super) async fn write_cache_atomic_async(
    path: PathBuf,
    entry: UpdateCheckCache,
) -> io::Result<()> {
    tokio::task::spawn_blocking(move || write_cache_atomic(&path, &entry))
        .await
        .map_err(|error| io::Error::other(format!("cache write task failed: {error}")))?
}

pub(super) fn read_cache(path: &Path) -> Option<UpdateCheckCache> {
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<UpdateCheckCache>(&text) {
        Ok(cache) => Some(cache),
        Err(_) => {
            let _ = fs::remove_file(path);
            None
        }
    }
}

pub(super) fn write_cache_atomic(path: &Path, entry: &UpdateCheckCache) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_string_pretty(entry)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".update-check-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    io::Write::write_all(tmp.as_file_mut(), payload.as_bytes())?;
    tmp.as_file_mut().sync_all()?;
    tmp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub(super) fn is_suppressed_by_env() -> bool {
    let no_update = env::var("MERRY_NO_UPDATE_CHECK").ok();
    let ci = env::var("CI").ok();
    is_suppressed_by_env_values(no_update.as_deref(), ci.as_deref())
}

pub(super) fn is_suppressed_by_env_values(no_update_check: Option<&str>, ci: Option<&str>) -> bool {
    is_truthy_env(no_update_check) || is_truthy_env(ci)
}

fn is_truthy_env(value: Option<&str>) -> bool {
    let Some(raw) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    !matches!(
        raw.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}
