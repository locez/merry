//! Private filesystem helpers for credentials, provider registries, and lock files.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_SYMLINK_DEPTH: usize = 40;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates `path` (and parents) with owner-only directory permissions (`0o700` on Unix).
pub(crate) fn ensure_private_dir_sync(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub(crate) async fn ensure_private_dir(path: &Path) -> io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || ensure_private_dir_sync(&path))
        .await
        .map_err(io::Error::other)?
}

fn resolve_safe_target_sync(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for depth in 0..=MAX_SYMLINK_DEPTH {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if depth == MAX_SYMLINK_DEPTH {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "symlink depth exceeded {MAX_SYMLINK_DEPTH} for {}",
                            path.display()
                        ),
                    ));
                }
                let target = fs::read_link(&current)?;
                current = if target.is_absolute() {
                    target
                } else {
                    current
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map_or(target.clone(), |p| p.join(&target))
                };
            }
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("target {} is not a regular file", current.display()),
                    ));
                }
                if meta.permissions().readonly() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("target file {} is read-only", current.display()),
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.nlink() > 1 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("refusing to replace hard-linked file {}", current.display()),
                        ));
                    }
                }
                return canonicalize_parent(&current);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return canonicalize_parent(&current);
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

fn canonicalize_parent(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no file name", path.display()),
        )
    })?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path {} has no parent", path.display()),
            )
        })?;
    let resolved = match fs::canonicalize(parent) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => parent.to_path_buf(),
        Err(e) => return Err(e),
    };
    Ok(resolved.join(name))
}

/// Atomically creates a brand-new private file (`create_new`), fsyncs, and applies owner-only ACLs.
pub(crate) fn write_new_private_file_sync(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    let write_res = file.write_all(content).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    #[cfg(windows)]
    if let Err(err) = restrict_file_to_current_user(path) {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

pub(crate) async fn write_new_private_file(path: &Path, content: Vec<u8>) -> io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || write_new_private_file_sync(&path, &content))
        .await
        .map_err(io::Error::other)?
}

/// Atomically replaces `path` via a unique private temp file in the resolved target's directory.
pub(crate) fn atomic_replace_private_file_sync(
    path: &Path,
    temp_prefix: &str,
    content: &[u8],
) -> io::Result<()> {
    let resolved = resolve_safe_target_sync(path)?;
    let parent = resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path {} has no parent", resolved.display()),
            )
        })?;
    if !parent.exists() {
        ensure_private_dir_sync(parent)?;
    }
    let temp_path = (0..8)
        .find_map(|_| {
            let candidate = parent.join(format!(
                ".{temp_prefix}.tmp-{}-{}",
                std::process::id(),
                TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            match write_new_private_file_sync(&candidate, content) {
                Ok(()) => Some(Ok(candidate)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e)),
            }
        })
        .transpose()?
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::AlreadyExists, "failed to allocate temp file")
        })?;
    if let Err(err) = fs::rename(&temp_path, &resolved) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub(crate) async fn atomic_replace_private_file(
    path: &Path,
    temp_prefix: &'static str,
    content: Vec<u8>,
) -> io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        atomic_replace_private_file_sync(&path, temp_prefix, &content)
    })
    .await
    .map_err(io::Error::other)?
}

/// Opens or creates a private lock file without following symlinks or reparse points.
#[cfg(any(test, feature = "chatgpt-siwc"))]
pub(crate) fn open_private_lock_file_sync(path: &Path) -> io::Result<fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir_sync(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("lock path {} is not a regular file", path.display()),
            ));
        }
        Ok(file)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if let Ok(meta) = fs::symlink_metadata(path) {
            let attrs = meta.file_attributes();
            if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to open reparse-point lock file {}",
                        path.display()
                    ),
                ));
            }
            if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("lock path {} is not a regular file", path.display()),
                ));
            }
        }
        let existed = path.try_exists().unwrap_or(false);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if !existed {
            restrict_file_to_current_user(path)?;
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    }
}

/// Restricts a newly created Windows file to the current user's SID (equivalent to Unix `0o600`).
/// Reviewed FFI boundary: Win32 security descriptors require `windows_sys`.
#[cfg(windows)]
#[allow(unsafe_code)]
fn restrict_file_to_current_user(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GENERIC_ALL, HANDLE, LocalFree},
        Security::{
            ACL,
            Authorization::{
                EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SET_ACCESS,
                SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
                TRUSTEE_W,
            },
            DACL_SECURITY_INFORMATION, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION,
            TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `OpenProcessToken` writes an owned token handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| -> io::Result<()> {
        let mut needed = 0u32;
        // SAFETY: Null buffer queries the required byte length.
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
        if (needed as usize) < std::mem::size_of::<TOKEN_USER>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "token buffer too small",
            ));
        }
        let word_len = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buffer = vec![0usize; word_len];
        let byte_len = u32::try_from(word_len * std::mem::size_of::<usize>())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "token buffer overflow"))?;
        // SAFETY: `buffer` is word-aligned with at least `needed` writable bytes.
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                byte_len,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `GetTokenInformation(TokenUser)` initialized `TOKEN_USER` at `buffer`.
        let user_sid = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<TOKEN_USER>()) }
            .User
            .Sid;
        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: GENERIC_ALL,
            grfAccessMode: SET_ACCESS,
            grfInheritance: 0,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: user_sid.cast(),
            },
        };
        let mut new_acl: *mut ACL = std::ptr::null_mut();
        // SAFETY: `ea` is valid for 1 entry; `new_acl` is freed via `LocalFree` below.
        let status = unsafe { SetEntriesInAclW(1, &ea, std::ptr::null(), &mut new_acl) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated UTF-16 and `new_acl` is a valid ACL.
        let status = unsafe {
            SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                new_acl,
                std::ptr::null(),
            )
        };
        // SAFETY: `new_acl` was allocated by `SetEntriesInAclW`.
        unsafe { LocalFree(new_acl.cast()) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    })();
    // SAFETY: `token` was opened by `OpenProcessToken`.
    unsafe { CloseHandle(token) };
    result
}

#[cfg(test)]
mod tests;
