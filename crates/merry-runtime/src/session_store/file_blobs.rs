//! Symlink-safe blob storage and atomic file writes for [`super::FileSessionStore`].

use super::{
    SessionBlobEntry as BlobEntry, SessionBlobKey as BlobKey, SessionBlobPrefix as Pref,
    SessionStoreError as SE, io_error,
    protocol::{is_reserved_root_segment, validate_segment},
};
use merry_core::SessionId;
use std::{
    ffi::OsStr,
    io::ErrorKind::{AlreadyExists, NotFound},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
};

static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

fn inv(path: PathBuf, reason: &'static str) -> SE {
    SE::InvalidPath { path, reason }
}

pub(super) async fn put_blob(r: &Path, id: &SessionId, k: &BlobKey, d: &[u8]) -> Result<(), SE> {
    let p = blob_path(r, id, k, true)
        .await?
        .expect("mk=true resolves path");
    atomic_write_file(&p, d).await
}

pub(super) async fn get_blob(r: &Path, id: &SessionId, k: &BlobKey) -> Result<Option<Vec<u8>>, SE> {
    let Some(p) = blob_path(r, id, k, false).await? else {
        return Ok(None);
    };
    match fs::read(&p).await {
        Ok(b) => Ok(Some(b)),
        Err(s) if s.kind() == NotFound => Ok(None),
        Err(s) => Err(io_error(p, s)),
    }
}

pub(super) async fn delete_blob(r: &Path, id: &SessionId, k: &BlobKey) -> Result<(), SE> {
    let Some(p) = blob_path(r, id, k, false).await? else {
        return Ok(());
    };
    if let Err(s) = fs::remove_file(&p).await
        && s.kind() != NotFound
    {
        return Err(io_error(p, s));
    }
    Ok(())
}

pub(super) async fn list_blobs(r: &Path, id: &SessionId, p: &Pref) -> Result<Vec<BlobEntry>, SE> {
    let pref: Vec<&str> = p.segments().collect();
    let mut segs = vec![id.as_str()];
    segs.extend_from_slice(&pref);
    let Some(start) = walk_safe_dir(r, &segs, false).await? else {
        return Ok(Vec::new());
    };
    let rel0: Vec<String> = pref.into_iter().map(str::to_owned).collect();
    let (mut out, mut stack) = (Vec::new(), vec![(start, rel0)]);
    while let Some((dir, rel)) = stack.pop() {
        let mut rd = match fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(s) if s.kind() == NotFound => continue,
            Err(s) => return Err(io_error(dir, s)),
        };
        let io = |s| io_error(dir.clone(), s);
        while let Some(e) = rd.next_entry().await.map_err(io)? {
            let fname = e.file_name();
            let Some(name) = fname.to_str() else { continue };
            if name.starts_with('.') || (rel.is_empty() && is_reserved_root_segment(name)) {
                continue;
            }
            let ft = match e.file_type().await {
                Ok(ft) => ft,
                Err(s) if s.kind() == NotFound => continue,
                Err(s) => return Err(io_error(e.path(), s)),
            };
            if ft.is_file()
                && (1..=3).contains(&rel.len())
                && let Ok(key) = BlobKey::new(format!("{}/{name}", rel.join("/")))
                && p.matches(&key)
            {
                match e.metadata().await {
                    Ok(m) => {
                        let size_bytes = m.len();
                        out.push(BlobEntry { key, size_bytes });
                    }
                    Err(s) if s.kind() == NotFound => continue,
                    Err(s) => return Err(io_error(e.path(), s)),
                }
            } else if ft.is_dir() && rel.len() < 3 && validate_segment(name).is_none() {
                let mut next = rel.clone();
                next.push(name.to_owned());
                stack.push((e.path(), next));
            }
        }
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

pub(super) async fn atomic_write_file(target: &Path, bytes: &[u8]) -> Result<(), SE> {
    let err = |r| inv(target.to_path_buf(), r);
    let parent = target
        .parent()
        .ok_or_else(|| err("session store path has no parent directory"))?;
    let name = target.file_name().and_then(OsStr::to_str);
    let name = name.ok_or_else(|| err("session store path has no valid file name"))?;
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".tmp.{name}.{}.{seq}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let opened = opts.open(&tmp).await;
    let mut file = opened.map_err(|s| io_error(tmp.clone(), s))?;
    let mut res = file.write_all(bytes).await;
    if res.is_ok() {
        res = file.sync_all().await;
    }
    drop(file);
    if let Err(s) = res {
        let _ = fs::remove_file(&tmp).await;
        return Err(io_error(tmp, s));
    }
    if let Err(s) = fs::rename(&tmp, target).await {
        let _ = fs::remove_file(&tmp).await;
        return Err(io_error(target.to_path_buf(), s));
    }
    Ok(())
}

async fn blob_path(r: &Path, id: &SessionId, k: &BlobKey, mk: bool) -> Result<Option<PathBuf>, SE> {
    if mk {
        fs::create_dir_all(r)
            .await
            .map_err(|s| io_error(r.to_path_buf(), s))?;
    }
    let mut segs: Vec<&str> = std::iter::once(id.as_str()).chain(k.segments()).collect();
    let file = segs
        .pop()
        .expect("validated SessionBlobKey has 2..=4 segments");
    let Some(parent) = walk_safe_dir(r, &segs, mk).await? else {
        return Ok(None);
    };
    let target = parent.join(file);
    if mk {
        return Ok(Some(target));
    }
    match fs::symlink_metadata(&target).await {
        Ok(m) if m.file_type().is_file() => Ok(Some(target)),
        Ok(_) => Err(inv(target, "session blob path must be a regular file")),
        Err(s) if s.kind() == NotFound => Ok(None),
        Err(s) => Err(io_error(target, s)),
    }
}

async fn walk_safe_dir(root: &Path, segs: &[&str], create: bool) -> Result<Option<PathBuf>, SE> {
    let mut cur = root.to_path_buf();
    for seg in segs {
        cur.push(seg);
        let meta = match fs::symlink_metadata(&cur).await {
            Ok(m) => m,
            Err(e) if e.kind() == NotFound && !create => return Ok(None),
            Err(e) if e.kind() == NotFound => match fs::create_dir(&cur).await {
                Ok(()) => continue,
                Err(ce) if ce.kind() == AlreadyExists => fs::symlink_metadata(&cur)
                    .await
                    .map_err(|s| io_error(cur.clone(), s))?,
                Err(ce) => return Err(io_error(cur, ce)),
            },
            Err(e) => return Err(io_error(cur, e)),
        };
        if !meta.file_type().is_dir() {
            return Err(inv(
                cur,
                "session store path component must be a real directory",
            ));
        }
    }
    Ok(Some(cur))
}

type BlobFut<'a, T = ()> = crate::MediaStoreFuture<'a, Result<T, SE>>;

#[derive(Debug, Clone)]
pub(super) struct FileMediaBlobStore {
    pub(super) sessions_dir: PathBuf,
}

impl crate::MediaBlobStore for FileMediaBlobStore {
    fn put_bytes<'a>(&'a self, id: &'a SessionId, k: &'a BlobKey, d: &'a [u8]) -> BlobFut<'a> {
        Box::pin(put_blob(&self.sessions_dir, id, k, d))
    }
    fn get_bytes<'a>(&'a self, id: &'a SessionId, k: &'a BlobKey) -> BlobFut<'a, Option<Vec<u8>>> {
        Box::pin(get_blob(&self.sessions_dir, id, k))
    }
    fn delete<'a>(&'a self, id: &'a SessionId, k: &'a BlobKey) -> BlobFut<'a> {
        Box::pin(delete_blob(&self.sessions_dir, id, k))
    }
    fn put_from_path<'a>(
        &'a self,
        id: &'a SessionId,
        k: &'a BlobKey,
        src: &'a Path,
    ) -> BlobFut<'a, u64> {
        Box::pin(async move {
            let target = blob_path(&self.sessions_dir, id, k, true)
                .await?
                .expect("mk=true");
            let parent = target
                .parent()
                .ok_or_else(|| inv(target.clone(), "missing parent"))?;
            let tmp = parent.join(format!(
                ".tmp.media.{}.{}",
                std::process::id(),
                NEXT_TMP.fetch_add(1, Ordering::Relaxed)
            ));
            let len = fs::copy(src, &tmp)
                .await
                .map_err(|s| io_error(tmp.clone(), s))?;
            if let Err(s) = fs::rename(&tmp, &target).await {
                let _ = fs::remove_file(&tmp).await;
                return Err(io_error(target, s));
            }
            Ok(len)
        })
    }
    fn local_path(&self, id: &SessionId, k: &BlobKey) -> Option<PathBuf> {
        let p = k
            .segments()
            .fold(self.sessions_dir.join(id.as_str()), |a, s| a.join(s));
        std::fs::symlink_metadata(&p)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|_| p)
    }
}
