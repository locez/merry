//! Private filesystem helpers for credentials, provider registries, and
//! cross-process lock files.
//!
//! Enforces owner-only permissions (`0o700` dirs / `0o600` files on Unix,
//! protected single-ACE owner DACL on Windows), rejects read-only targets,
//! hard links, and symlink loops during atomic replacement, and refuses
//! symlinks for lock files.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_SYMLINK_DEPTH: usize = 40;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates `path` (and missing parents) and applies owner-only directory
/// permissions (`0o700` on Unix).
pub(crate) fn ensure_private_dir_sync(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    fs::set_permissions(path, unix_permissions(0o700))?;
    Ok(())
}

/// Async wrapper around [`ensure_private_dir_sync`].
pub(crate) async fn ensure_private_dir(path: &Path) -> io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || ensure_private_dir_sync(&path))
        .await
        .map_err(io::Error::other)?
}

/// Resolves symlinks (up to 40 hops) to locate the real replacement target and
/// validates that any existing target is a writable, non-hard-linked regular
/// file.
fn resolve_safe_target_sync(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for depth in 0..=MAX_SYMLINK_DEPTH {
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if depth == MAX_SYMLINK_DEPTH {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "symlink depth exceeded {MAX_SYMLINK_DEPTH} for {}",
                            path.display()
                        ),
                    ));
                }
                let link_target = fs::read_link(&current)?;
                current = if link_target.is_absolute() {
                    link_target
                } else {
                    match current.parent() {
                        Some(parent) if !parent.as_os_str().is_empty() => parent.join(link_target),
                        _ => link_target,
                    }
                };
            }
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("target {} is not a regular file", current.display()),
                    ));
                }
                if metadata.permissions().readonly() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("target file {} is read-only", current.display()),
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.nlink() > 1 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("refusing to replace hard-linked file {}", current.display()),
                        ));
                    }
                }
                return canonicalize_parent_for_target(&current);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return canonicalize_parent_for_target(&current);
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "symlink depth exceeded {MAX_SYMLINK_DEPTH} for {}",
            path.display()
        ),
    ))
}

fn canonicalize_parent_for_target(path: &Path) -> io::Result<PathBuf> {
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no file name", path.display()),
        )
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path {} has no parent directory", path.display()),
            )
        })?;
    let resolved_parent = match fs::canonicalize(parent) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == io::ErrorKind::NotFound => parent.to_path_buf(),
        Err(error) => return Err(error),
    };
    Ok(resolved_parent.join(file_name))
}

/// Atomically creates a brand-new private file (`create_new(true)`), writes
/// `content` verbatim, fsyncs, closes the handle, and applies Windows owner-only
/// DACL restrictions when needed.
pub(crate) fn write_new_private_file_sync(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let write_result = (|| -> io::Result<()> {
        file.write_all(content)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    #[cfg(windows)]
    if let Err(error) = restrict_file_to_current_user(path) {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

/// Async wrapper around [`write_new_private_file_sync`].
pub(crate) async fn write_new_private_file(path: &Path, content: Vec<u8>) -> io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || write_new_private_file_sync(&path, &content))
        .await
        .map_err(io::Error::other)?
}

/// Atomically replaces `path` with `content` using a unique temporary file in
/// the resolved target's parent directory (avoiding cross-device `rename`
/// failures when `path` is a symlink) and closing handles prior to `rename`.
pub(crate) fn atomic_replace_private_file_sync(
    path: &Path,
    temp_prefix: &str,
    content: &[u8],
) -> io::Result<()> {
    let resolved = resolve_safe_target_sync(path)?;
    let parent = resolved
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path {} has no parent directory", resolved.display()),
            )
        })?;
    if !parent.exists() {
        ensure_private_dir_sync(parent)?;
    }
    let mut temp_path = None;
    for _ in 0..8 {
        let candidate = parent.join(format!(
            ".{temp_prefix}.tmp-{}-{}",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match write_new_private_file_sync(&candidate, content) {
            Ok(()) => {
                temp_path = Some(candidate);
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    let temp_path = temp_path.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "could not allocate unique temp file in {}",
                parent.display()
            ),
        )
    })?;
    if let Err(error) = fs::rename(&temp_path, &resolved) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Async wrapper around [`atomic_replace_private_file_sync`].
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

/// Opens or creates a private lock file without following symlinks.
#[cfg(any(test, feature = "chatgpt-siwc"))]
pub(crate) fn open_private_lock_file_sync(path: &Path) -> io::Result<fs::File> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        ensure_private_dir_sync(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = fs::OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW);
        let file = options.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("lock path {} is not a regular file", path.display()),
            ));
        }
        Ok(file)
    }
    #[cfg(windows)]
    {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
                FILE_FLAG_OPEN_REPARSE_POINT, GetFileInformationByHandle,
            },
        };
        let existed = path.try_exists().unwrap_or(false);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `file` owns a valid open Win32 handle and `info` is a valid
        // writable `BY_HANDLE_FILE_INFORMATION` struct.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to open symlink or reparse-point lock file {}",
                    path.display()
                ),
            ));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("lock path {} is not a regular file", path.display()),
            ));
        }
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
            .open(path)
    }
}

#[cfg(unix)]
fn unix_permissions(mode: u32) -> fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    fs::Permissions::from_mode(mode)
}

/// Restricts a newly created Windows secret/config file to the current user's
/// SID by replacing its DACL with a protected single-ACE ACL (equivalent to
/// Unix `0o600`).
///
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
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `OpenProcessToken`
    // writes an owned token handle into `token` on success.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    let result = (|| -> io::Result<()> {
        let mut needed: u32 = 0;
        // SAFETY: Passing a null buffer queries the required byte length.
        unsafe {
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        }
        if (needed as usize) < std::mem::size_of::<TOKEN_USER>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "GetTokenInformation returned buffer smaller than TOKEN_USER",
            ));
        }

        let word_len = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buffer = vec![0usize; word_len];
        let byte_len = u32::try_from(word_len * std::mem::size_of::<usize>())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "token buffer overflow"))?;
        // SAFETY: `buffer` is word-aligned and has at least `needed` writable bytes for `TOKEN_USER`.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                byte_len,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if (needed as usize) < std::mem::size_of::<TOKEN_USER>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "GetTokenInformation wrote fewer bytes than TOKEN_USER",
            ));
        }

        // SAFETY: `GetTokenInformation(TokenUser)` initialized at least
        // `size_of::<TOKEN_USER>()` bytes at the start of `buffer`, and `buffer`
        // stays alive until `SetEntriesInAclW` completes.
        let user_sid = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<TOKEN_USER>()) }
            .User
            .Sid;
        let explicit_access = EXPLICIT_ACCESS_W {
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
        // SAFETY: `explicit_access` is valid for 1 entry and `new_acl` receives
        // a LocalAlloc-owned ACL freed with `LocalFree` below.
        let status =
            unsafe { SetEntriesInAclW(1, &explicit_access, std::ptr::null(), &mut new_acl) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }

        let wide_path: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide_path` is NUL-terminated UTF-16 and `new_acl` is a valid
        // ACL created by `SetEntriesInAclW`.
        let status = unsafe {
            SetNamedSecurityInfoW(
                wide_path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                new_acl,
                std::ptr::null(),
            )
        };
        // SAFETY: `new_acl` was allocated by `SetEntriesInAclW` and is freed once.
        unsafe {
            LocalFree(new_acl.cast());
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    })();

    // SAFETY: `token` was opened by `OpenProcessToken` above and is closed once.
    unsafe {
        CloseHandle(token);
    }
    result
}

#[cfg(test)]
mod tests;
