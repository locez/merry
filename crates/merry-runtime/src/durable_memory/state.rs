//! Per-scope coordination record.
//!
//! The file stores read counts, read snapshots, per-session capture cursors,
//! and the dream lease. Updates hold an exclusive lock on the state file and
//! rewrite it in place. One-shot dream does not need a lexical search index.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{Seek, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use serde::{Deserialize, Serialize};

use super::{DurableMemoryError, paths::STATE_FILE};

static ATOMIC_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ScopeState {
    pub(crate) version: u32,
    #[serde(default)]
    pub(crate) topic_reads: BTreeMap<String, u64>,
    #[serde(default)]
    pub(crate) snapshots: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) session_turns: BTreeMap<String, u32>,
    #[serde(default)]
    pub(crate) dream_lease: Option<DreamLease>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DreamLease {
    pub(crate) owner: String,
    pub(crate) expires_at: u64,
}

impl Default for ScopeState {
    fn default() -> Self {
        Self {
            version: 1,
            topic_reads: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            session_turns: BTreeMap::new(),
            dream_lease: None,
        }
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn state_path(scope_dir: &Path) -> PathBuf {
    scope_dir.join(STATE_FILE)
}

fn io_err(operation: &'static str, path: PathBuf, source: std::io::Error) -> DurableMemoryError {
    DurableMemoryError::Io {
        operation,
        path,
        source,
    }
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    if let Some(file_name) = path.file_name() {
        name.push(file_name);
    }
    name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        ATOMIC_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    path.with_file_name(name)
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), DurableMemoryError> {
    let mut attempt = 0usize;
    let (temporary, mut file) = loop {
        let temporary = temporary_path(path);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists && attempt < 15 => {
                attempt += 1;
            }
            Err(source) => return Err(io_err("create memory temporary file", temporary, source)),
        }
    };

    let result = (|| {
        file.write_all(bytes)
            .map_err(|s| io_err("write memory temporary file", temporary.clone(), s))?;
        file.sync_all()
            .map_err(|s| io_err("sync memory temporary file", temporary.clone(), s))?;
        drop(file);
        publish_temp(&temporary, path)
            .map_err(|s| io_err("publish memory file", path.to_path_buf(), s))
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn publish_temp(temporary: &Path, path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    for attempt in 1..=9u64 {
        match fs::rename(temporary, path) {
            Ok(()) => return Ok(()),
            Err(err) if matches!(err.raw_os_error(), Some(5 | 32)) && !path.is_dir() => {
                std::thread::sleep(std::time::Duration::from_millis(attempt * 5));
            }
            Err(err) => return Err(err),
        }
    }
    fs::rename(temporary, path)
}

/// Applies a read-modify-write to one scope under an exclusive file lock.
///
/// The lock is the state file itself. It is held only for this update, so a
/// model call must not run inside `update`.
pub(crate) fn update<T>(
    scope_dir: &Path,
    mutate: impl FnOnce(&mut ScopeState) -> Result<T, DurableMemoryError>,
) -> Result<T, DurableMemoryError> {
    let mut locked = open_locked(scope_dir)?;
    let mut state = read_state(&mut locked.file, &locked.path)?;
    let value = mutate(&mut state)?;
    write_state(&mut locked.file, &locked.path, &state)?;
    Ok(value)
}

/// Runs `operation` with read-only access to one scope's state while holding
/// its exclusive state-file lock, without rewriting `memory_state.json`.
///
/// Only local filesystem I/O may run inside `operation` (never model or network calls).
pub(crate) fn with_exclusive_lock<T>(
    scope_dir: &Path,
    operation: impl FnOnce(&ScopeState) -> Result<T, DurableMemoryError>,
) -> Result<T, DurableMemoryError> {
    let mut locked = open_locked(scope_dir)?;
    let state = read_state(&mut locked.file, &locked.path)?;
    operation(&state)
}

fn open_locked(scope_dir: &Path) -> Result<StateFileLock, DurableMemoryError> {
    let path = state_path(scope_dir);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|s| io_err("open memory state", path.clone(), s))?;
    file.lock()
        .map_err(|s| io_err("lock memory state", path.clone(), s))?;
    Ok(StateFileLock { file, path })
}

struct StateFileLock {
    file: fs::File,
    path: PathBuf,
}

impl Drop for StateFileLock {
    fn drop(&mut self) {
        if let Err(source) = self.file.unlock() {
            tracing::warn!(
                error = %source,
                path = %self.path.display(),
                "failed to unlock memory state"
            );
        }
    }
}

fn read_state(file: &mut fs::File, path: &Path) -> Result<ScopeState, DurableMemoryError> {
    use std::io::Read;
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|source| DurableMemoryError::Io {
            operation: "rewind memory state",
            path: path.to_path_buf(),
            source,
        })?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| DurableMemoryError::Io {
            operation: "read memory state",
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(ScopeState::default());
    }
    serde_json::from_slice(&bytes).map_err(|error| DurableMemoryError::CorruptState {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

fn write_state(
    file: &mut fs::File,
    path: &Path,
    state: &ScopeState,
) -> Result<(), DurableMemoryError> {
    let bytes =
        serde_json::to_vec_pretty(state).map_err(|error| DurableMemoryError::CorruptState {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|source| DurableMemoryError::Io {
            operation: "rewind memory state",
            path: path.to_path_buf(),
            source,
        })?;
    file.set_len(0).map_err(|source| DurableMemoryError::Io {
        operation: "truncate memory state",
        path: path.to_path_buf(),
        source,
    })?;
    file.write_all(&bytes)
        .map_err(|source| DurableMemoryError::Io {
            operation: "write memory state",
            path: path.to_path_buf(),
            source,
        })?;
    file.sync_all().map_err(|source| DurableMemoryError::Io {
        operation: "sync memory state",
        path: path.to_path_buf(),
        source,
    })
}
