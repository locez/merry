//! Symlink-safe blob storage and atomic file writes for [`super::FileSessionStore`].

use super::{
    SessionBlobEntry, SessionBlobKey, SessionBlobPrefix, SessionStoreError,
    blob::{is_reserved_root_segment, validate_segment},
};
use merry_core::SessionId;
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use tokio::{fs::OpenOptions, io::AsyncWriteExt};

static NEXT_TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

pub(super) async fn put_blob(
    sessions_dir: &Path,
    session_id: &SessionId,
    key: &SessionBlobKey,
    data: &[u8],
) -> Result<(), SessionStoreError> {
    tokio::fs::create_dir_all(sessions_dir)
        .await
        .map_err(|source| io_error(sessions_dir.to_path_buf(), source))?;
    let key_segments = key.segments().collect::<Vec<_>>();
    let (file_name, dir_segments) = key_segments
        .split_last()
        .expect("validated SessionBlobKey always has 2..=4 segments");
    let mut path_segments = Vec::with_capacity(1 + dir_segments.len());
    path_segments.push(session_id.as_str());
    path_segments.extend_from_slice(dir_segments);
    let parent_dir = walk_safe_dir(sessions_dir, &path_segments, true)
        .await?
        .expect("create_missing=true always resolves a directory");
    let target_path = parent_dir.join(file_name);
    atomic_write_file(&target_path, data).await
}

pub(super) async fn get_blob(
    sessions_dir: &Path,
    session_id: &SessionId,
    key: &SessionBlobKey,
) -> Result<Option<Vec<u8>>, SessionStoreError> {
    let Some(target_path) = resolve_existing_blob_file(sessions_dir, session_id, key).await? else {
        return Ok(None);
    };
    match tokio::fs::read(&target_path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error(target_path, source)),
    }
}

pub(super) async fn list_blobs(
    sessions_dir: &Path,
    session_id: &SessionId,
    prefix: &SessionBlobPrefix,
) -> Result<Vec<SessionBlobEntry>, SessionStoreError> {
    let prefix_segments = prefix.segments().collect::<Vec<_>>();
    let mut path_segments = Vec::with_capacity(1 + prefix_segments.len());
    path_segments.push(session_id.as_str());
    path_segments.extend_from_slice(&prefix_segments);
    let Some(start_dir) = walk_safe_dir(sessions_dir, &path_segments, false).await? else {
        return Ok(Vec::new());
    };
    let mut results = Vec::new();
    let mut stack = vec![(
        start_dir,
        prefix_segments
            .iter()
            .map(|segment| (*segment).to_owned())
            .collect::<Vec<_>>(),
    )];
    while let Some((dir_path, rel_segments)) = stack.pop() {
        let mut entries = match tokio::fs::read_dir(&dir_path).await {
            Ok(entries) => entries,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(io_error(dir_path, source)),
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|source| io_error(dir_path.clone(), source))?
        {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if rel_segments.is_empty() && is_reserved_root_segment(name) {
                continue;
            }
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => return Err(io_error(entry.path(), source)),
            };
            if file_type.is_file() {
                if rel_segments.is_empty() || rel_segments.len() >= 4 {
                    continue;
                }
                let mut full = rel_segments.join("/");
                full.push('/');
                full.push_str(name);
                let Ok(key) = SessionBlobKey::new(full) else {
                    continue;
                };
                if !prefix.matches(&key) {
                    continue;
                }
                let size_bytes = match entry.metadata().await {
                    Ok(meta) => meta.len(),
                    Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(source) => return Err(io_error(entry.path(), source)),
                };
                results.push(SessionBlobEntry { key, size_bytes });
            } else if file_type.is_dir() && rel_segments.len() < 3 && validate_segment(name).is_ok()
            {
                let mut next_segments = rel_segments.clone();
                next_segments.push(name.to_owned());
                stack.push((entry.path(), next_segments));
            }
        }
    }
    results.sort_by(|left, right| left.key.cmp(&right.key));
    Ok(results)
}

pub(super) async fn delete_blob(
    sessions_dir: &Path,
    session_id: &SessionId,
    key: &SessionBlobKey,
) -> Result<(), SessionStoreError> {
    let Some(target_path) = resolve_existing_blob_file(sessions_dir, session_id, key).await? else {
        return Ok(());
    };
    match tokio::fs::remove_file(&target_path).await {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_error(target_path, source)),
    }
}

pub(super) async fn atomic_write_file(
    target_path: &Path,
    bytes: &[u8],
) -> Result<(), SessionStoreError> {
    let parent = target_path
        .parent()
        .ok_or_else(|| SessionStoreError::InvalidPath {
            path: target_path.to_path_buf(),
            reason: "session store path has no parent directory",
        })?;
    let file_name = target_path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| SessionStoreError::InvalidPath {
            path: target_path.to_path_buf(),
            reason: "session store path has no valid file name",
        })?;
    let pid = std::process::id();
    let seq = NEXT_TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".tmp.{file_name}.{pid}.{seq}"));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&tmp_path)
        .await
        .map_err(|source| io_error(tmp_path.clone(), source))?;

    let write_result = async {
        file.write_all(bytes).await?;
        file.sync_all().await?;
        Ok::<(), std::io::Error>(())
    }
    .await;
    drop(file);

    if let Err(source) = write_result {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(io_error(tmp_path, source));
    }
    if let Err(source) = tokio::fs::rename(&tmp_path, target_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(io_error(target_path.to_path_buf(), source));
    }
    Ok(())
}

async fn resolve_existing_blob_file(
    sessions_dir: &Path,
    session_id: &SessionId,
    key: &SessionBlobKey,
) -> Result<Option<PathBuf>, SessionStoreError> {
    let key_segments = key.segments().collect::<Vec<_>>();
    let (file_name, dir_segments) = key_segments
        .split_last()
        .expect("validated SessionBlobKey always has 2..=4 segments");
    let mut path_segments = Vec::with_capacity(1 + dir_segments.len());
    path_segments.push(session_id.as_str());
    path_segments.extend_from_slice(dir_segments);
    let Some(parent_dir) = walk_safe_dir(sessions_dir, &path_segments, false).await? else {
        return Ok(None);
    };
    let target_path = parent_dir.join(file_name);
    match tokio::fs::symlink_metadata(&target_path).await {
        Ok(meta) if meta.file_type().is_file() => Ok(Some(target_path)),
        Ok(_) => Err(SessionStoreError::InvalidPath {
            path: target_path,
            reason: "session blob path must be a regular file",
        }),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error(target_path, source)),
    }
}

/// Walks `segments` beneath `root`, verifying via `symlink_metadata` that every
/// segment is a real directory (never a symlink). Creates missing directories
/// one component at a time when `create_missing` is `true`.
async fn walk_safe_dir(
    root: &Path,
    segments: &[&str],
    create_missing: bool,
) -> Result<Option<PathBuf>, SessionStoreError> {
    let mut current = root.to_path_buf();
    for segment in segments {
        current.push(segment);
        match tokio::fs::symlink_metadata(&current).await {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(SessionStoreError::InvalidPath {
                    path: current,
                    reason: "session store path component must be a real directory",
                });
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                if !create_missing {
                    return Ok(None);
                }
                match tokio::fs::create_dir(&current).await {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                        let meta = tokio::fs::symlink_metadata(&current)
                            .await
                            .map_err(|source| io_error(current.clone(), source))?;
                        if !meta.file_type().is_dir() {
                            return Err(SessionStoreError::InvalidPath {
                                path: current,
                                reason: "session store path component must be a real directory",
                            });
                        }
                    }
                    Err(create_err) => return Err(io_error(current, create_err)),
                }
            }
            Err(source) => return Err(io_error(current, source)),
        }
    }
    Ok(Some(current))
}

fn io_error(path: PathBuf, source: std::io::Error) -> SessionStoreError {
    SessionStoreError::Io { path, source }
}
