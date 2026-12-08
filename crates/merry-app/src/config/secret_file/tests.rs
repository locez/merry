use super::*;
use std::io;

#[test]
fn write_and_replace_enforce_private_permissions() {
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path().join("private");
    ensure_private_dir_sync(&dir).expect("create private dir");

    let file_path = dir.join("secret.json");
    write_new_private_file_sync(&file_path, b"initial").expect("write initial");
    assert_eq!(fs::read(&file_path).expect("read initial"), b"initial");

    atomic_replace_private_file_sync(&file_path, "secret.json", b"updated")
        .expect("atomic replace");
    assert_eq!(fs::read(&file_path).expect("read updated"), b"updated");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&dir).expect("dir meta").permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&file_path)
                .expect("file meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn atomic_replace_rejects_read_only_target() {
    let temp = tempfile::tempdir().expect("temp dir");
    let file_path = temp.path().join("readonly.toml");
    write_new_private_file_sync(&file_path, b"original").expect("write initial");

    let mut perms = fs::metadata(&file_path).expect("meta").permissions();
    perms.set_readonly(true);
    fs::set_permissions(&file_path, perms).expect("set readonly");

    let error = atomic_replace_private_file_sync(&file_path, "readonly", b"overwritten")
        .expect_err("read-only file must be rejected");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read(&file_path).expect("still original"), b"original");

    // Restore writability so TempDir cleanup succeeds on all platforms.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let mut reset = fs::metadata(&file_path).expect("meta").permissions();
        reset.set_readonly(false);
        let _ = fs::set_permissions(&file_path, reset);
    }
}

#[cfg(unix)]
#[test]
fn atomic_replace_rejects_hard_links() {
    let temp = tempfile::tempdir().expect("temp dir");
    let first = temp.path().join("first.json");
    let second = temp.path().join("second.json");
    write_new_private_file_sync(&first, b"shared").expect("write initial");
    fs::hard_link(&first, &second).expect("create hard link");

    let error = atomic_replace_private_file_sync(&first, "first", b"new")
        .expect_err("hard-linked file must be rejected");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(fs::read(&first).expect("content unchanged"), b"shared");
}

#[cfg(unix)]
#[test]
fn atomic_replace_follows_symlink_and_rejects_symlink_loops() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("temp dir");
    let target_dir = temp.path().join("real");
    let link_dir = temp.path().join("links");
    ensure_private_dir_sync(&target_dir).expect("target dir");
    ensure_private_dir_sync(&link_dir).expect("link dir");

    let real_file = target_dir.join("cred.json");
    write_new_private_file_sync(&real_file, b"v1").expect("write real");
    let link_file = link_dir.join("cred.json");
    symlink(&real_file, &link_file).expect("create symlink");

    atomic_replace_private_file_sync(&link_file, "cred", b"v2")
        .expect("should replace symlink target");
    assert_eq!(fs::read(&real_file).expect("real updated"), b"v2");
    assert!(
        fs::symlink_metadata(&link_file)
            .expect("link meta")
            .file_type()
            .is_symlink()
    );

    let loop_a = link_dir.join("loop-a");
    let loop_b = link_dir.join("loop-b");
    symlink(&loop_b, &loop_a).expect("loop a");
    symlink(&loop_a, &loop_b).expect("loop b");
    let loop_err = atomic_replace_private_file_sync(&loop_a, "loop", b"x")
        .expect_err("symlink loop must fail");
    assert_eq!(loop_err.kind(), io::ErrorKind::InvalidInput);
}

#[cfg(unix)]
#[test]
fn open_private_lock_file_rejects_symlinks_and_sets_0600() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempfile::tempdir().expect("temp dir");
    let lock_path = temp.path().join("locks").join("siwc.lock");
    let lock_file = open_private_lock_file_sync(&lock_path).expect("open lock file");
    assert!(lock_file.try_lock().is_ok());
    assert_eq!(
        fs::metadata(&lock_path)
            .expect("lock meta")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    drop(lock_file);

    let decoy = temp.path().join("decoy");
    let symlink_lock = temp.path().join("locks").join("evil.lock");
    symlink(&decoy, &symlink_lock).expect("create symlink lock");
    let err = open_private_lock_file_sync(&symlink_lock).expect_err("symlink lock must fail");
    assert!(err.raw_os_error().is_some());
}
