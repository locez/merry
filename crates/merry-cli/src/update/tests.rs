use super::{
    Args,
    archive::{
        MAX_BINARY_BYTES, extract_binary_from_tar_gz, extract_binary_from_zip,
        normalize_archive_entry_path,
    },
    cache::{
        UPDATE_CHECK_TTL_SECS, UpdateCheckCache, is_suppressed_by_env_values, read_cache,
        write_cache_atomic,
    },
    enabled::{UpdateContext, UpdateError, UpdateOutcome, check_for_tui_update, run_update_with},
    install::{
        ArchiveFormat, InstallKind, ReleaseTarget, classify_install_path, cleanup_stale_binary_at,
        stale_backup_path, stdout_matches_version,
    },
    network::{MAX_SHA256SUMS_BYTES, ReleaseSource, parse_release_version, parse_sha256sum},
};
use axum::{
    Router,
    extract::Path as AxumPath,
    http::{StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use flate2::{Compression, write::GzEncoder};
use semver::Version;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
enum MockAsset {
    Bytes(Vec<u8>),
    Redirect(String),
}

/// Local mock release server backed by `axum` so update tests run completely
/// offline and deterministically.
struct MockReleaseServer {
    base_url: String,
    latest_requests: Arc<AtomicUsize>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl MockReleaseServer {
    async fn start(latest_redirect_target: String, assets: HashMap<String, MockAsset>) -> Self {
        let latest_requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&latest_requests);
        let assets = Arc::new(assets);
        let redirect_target = Arc::new(latest_redirect_target);

        let app = Router::new()
            .route(
                "/releases/latest",
                get({
                    let counter = Arc::clone(&counter);
                    let redirect_target = Arc::clone(&redirect_target);
                    move || {
                        let counter = Arc::clone(&counter);
                        let redirect_target = Arc::clone(&redirect_target);
                        async move {
                            counter.fetch_add(1, Ordering::SeqCst);
                            Redirect::temporary(redirect_target.as_str())
                        }
                    }
                }),
            )
            .route(
                "/releases/download/{tag}/{asset}",
                get({
                    let assets = Arc::clone(&assets);
                    move |AxumPath((tag, asset)): AxumPath<(String, String)>| {
                        let assets = Arc::clone(&assets);
                        async move {
                            let key = format!("{tag}/{asset}");
                            match assets.get(&key) {
                                Some(MockAsset::Bytes(body)) => {
                                    (StatusCode::OK, body.clone()).into_response()
                                }
                                Some(MockAsset::Redirect(location)) => Response::builder()
                                    .status(StatusCode::FOUND)
                                    .header(header::LOCATION, location.as_str())
                                    .body(axum::body::Body::empty())
                                    .expect("redirect response"),
                                None => StatusCode::NOT_FOUND.into_response(),
                            }
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback test server");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                .await;
        });

        Self {
            base_url: format!("http://{addr}"),
            latest_requests,
            shutdown,
            task,
        }
    }

    fn source(&self) -> ReleaseSource {
        ReleaseSource::for_test_server(&self.base_url)
    }

    fn latest_hits(&self) -> usize {
        self.latest_requests.load(Ordering::SeqCst)
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn build_tar_gz(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
    let mut tar_bytes = Vec::new();
    for &(name, typeflag, payload) in entries {
        let mut header = [0_u8; 512];
        let name_bytes = name.as_bytes();
        assert!(name_bytes.len() <= 100, "test entry name too long: {name}");
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000755\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_octal = format!("{:011o}\0", payload.len());
        header[124..136].copy_from_slice(size_octal.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = typeflag;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let checksum_str = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_str.as_bytes());

        tar_bytes.extend_from_slice(&header);
        tar_bytes.extend_from_slice(payload);
        let rem = payload.len() % 512;
        if rem != 0 {
            tar_bytes.extend(std::iter::repeat_n(0_u8, 512 - rem));
        }
    }
    tar_bytes.extend_from_slice(&[0_u8; 1024]);

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&tar_bytes).expect("gzip write");
    encoder.finish().expect("gzip finish")
}

fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        for &(name, payload) in entries {
            writer.start_file(name, options).expect("start zip entry");
            writer.write_all(payload).expect("write zip entry");
        }
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

fn test_target(format: ArchiveFormat) -> ReleaseTarget {
    match format {
        ArchiveFormat::TarGz => ReleaseTarget::for_platform("linux", "x86_64").unwrap(),
        ArchiveFormat::Zip => ReleaseTarget::for_platform("windows", "x86_64").unwrap(),
    }
}

fn make_release_assets(
    tag: &str,
    target: ReleaseTarget,
    binary_payload: &[u8],
) -> HashMap<String, MockAsset> {
    let archive_name = target.archive_name(tag);
    let entry = target.archive_binary_entry(tag);
    let archive_bytes = match target.archive_format {
        ArchiveFormat::TarGz => build_tar_gz(&[(&entry, b'0', binary_payload)]),
        ArchiveFormat::Zip => build_zip(&[(&entry.replace('/', "\\"), binary_payload)]),
    };
    let sums = format!("{}  {archive_name}\n", sha256_hex(&archive_bytes));
    let mut assets = HashMap::new();
    assets.insert(
        format!("{tag}/SHA256SUMS.txt"),
        MockAsset::Bytes(sums.into_bytes()),
    );
    assets.insert(
        format!("{tag}/{archive_name}"),
        MockAsset::Bytes(archive_bytes),
    );
    assets
}

fn make_context(
    dir: &TempDir,
    current_version: &str,
    target: ReleaseTarget,
    source: ReleaseSource,
    run_smoke_check: bool,
) -> UpdateContext {
    let exe_path = dir.path().join(target.binary_name);
    fs::write(&exe_path, b"old-merry-binary").expect("write initial exe");
    UpdateContext {
        current_version: Version::parse(current_version).unwrap(),
        target,
        exe_path,
        source,
        cache_path: Some(dir.path().join("update-check.json")),
        run_smoke_check,
    }
}

#[test]
fn classify_install_path_detects_managed_cargo_and_standard_paths() {
    assert!(matches!(
        classify_install_path(Path::new("/nix/store/abc-merry-0.1.4/bin/merry")),
        InstallKind::Managed { manager: "Nix", .. }
    ));
    assert!(matches!(
        classify_install_path(Path::new("/opt/homebrew/Cellar/merry/0.1.4/bin/merry")),
        InstallKind::Managed {
            manager: "Homebrew",
            ..
        }
    ));
    assert!(matches!(
        classify_install_path(Path::new("/usr/bin/merry")),
        InstallKind::Managed { .. }
    ));
    assert_eq!(
        classify_install_path(Path::new("/home/alice/.cargo/bin/merry")),
        InstallKind::CargoBin
    );
    assert_eq!(
        classify_install_path(Path::new(r"C:\Users\alice\.cargo\bin\merry.exe")),
        InstallKind::CargoBin
    );
    assert_eq!(
        classify_install_path(Path::new("/home/alice/.local/bin/merry")),
        InstallKind::Standard
    );
}

#[test]
fn release_target_maps_all_published_platforms_and_rejects_unsupported() {
    assert_eq!(
        ReleaseTarget::for_platform("linux", "x86_64")
            .unwrap()
            .triple,
        "x86_64-unknown-linux-musl"
    );
    assert_eq!(
        ReleaseTarget::for_platform("linux", "aarch64")
            .unwrap()
            .triple,
        "aarch64-unknown-linux-musl"
    );
    assert_eq!(
        ReleaseTarget::for_platform("macos", "aarch64")
            .unwrap()
            .triple,
        "aarch64-apple-darwin"
    );
    assert_eq!(
        ReleaseTarget::for_platform("macos", "x86_64")
            .unwrap()
            .triple,
        "x86_64-apple-darwin"
    );
    assert_eq!(
        ReleaseTarget::for_platform("windows", "x86_64")
            .unwrap()
            .triple,
        "x86_64-pc-windows-msvc"
    );
    assert!(matches!(
        ReleaseTarget::for_platform("windows", "aarch64"),
        Err(UpdateError::UnsupportedPlatform { .. })
    ));
}

#[test]
fn parse_sha256sum_handles_standard_and_binary_mode_entries() {
    let valid_hash = "a".repeat(64);
    let sums = format!(
        "# comment\n{valid_hash}  merry-v0.1.5-x86_64-unknown-linux-musl.tar.gz\n\
         {} *merry-v0.1.5-x86_64-pc-windows-msvc.zip\n",
        "B".repeat(64)
    );
    assert_eq!(
        parse_sha256sum(&sums, "merry-v0.1.5-x86_64-unknown-linux-musl.tar.gz").unwrap(),
        valid_hash
    );
    assert_eq!(
        parse_sha256sum(&sums, "merry-v0.1.5-x86_64-pc-windows-msvc.zip").unwrap(),
        "b".repeat(64)
    );
    assert!(matches!(
        parse_sha256sum(&sums, "missing.tar.gz"),
        Err(UpdateError::ChecksumMissing { .. })
    ));
    assert!(parse_sha256sum("not-a-hash  merry.tar.gz\n", "merry.tar.gz").is_err());
}

#[test]
fn archive_path_validation_and_symlink_and_size_caps_are_enforced() {
    assert_eq!(
        normalize_archive_entry_path("./merry-v0.1.5/merry").unwrap(),
        "merry-v0.1.5/merry"
    );
    assert_eq!(
        normalize_archive_entry_path(r"merry-v0.1.5\merry.exe").unwrap(),
        "merry-v0.1.5/merry.exe"
    );
    assert!(normalize_archive_entry_path("../evil").is_err());
    assert!(normalize_archive_entry_path("/etc/passwd").is_err());
    assert!(normalize_archive_entry_path("C:/Windows/merry.exe").is_err());
    assert!(normalize_archive_entry_path("merry\0.exe").is_err());

    let dir = TempDir::new().expect("tempdir");
    // Symlink entry with expected binary name must be rejected.
    let symlink_tar = dir.path().join("symlink.tar.gz");
    fs::write(
        &symlink_tar,
        build_tar_gz(&[("merry-v0.1.5-x86_64-unknown-linux-musl/merry", b'2', b"")]),
    )
    .expect("write symlink tar");
    let dest = dir.path().join("out");
    let err = extract_binary_from_tar_gz(
        &symlink_tar,
        "merry-v0.1.5-x86_64-unknown-linux-musl/merry",
        &dest,
        MAX_BINARY_BYTES,
    )
    .expect_err("symlink entry must be rejected");
    assert!(err.to_string().contains("regular file"), "{err}");

    // Oversized binary payload must be rejected for both tar.gz and zip.
    let big_tar = dir.path().join("big.tar.gz");
    fs::write(&big_tar, build_tar_gz(&[("pkg/merry", b'0', &[7_u8; 64])])).expect("write big tar");
    assert!(extract_binary_from_tar_gz(&big_tar, "pkg/merry", &dest, 32).is_err());

    let big_zip = dir.path().join("big.zip");
    fs::write(&big_zip, build_zip(&[("pkg\\merry.exe", &[7_u8; 64])])).expect("write big zip");
    assert!(extract_binary_from_zip(&big_zip, "pkg/merry.exe", &dest, 32).is_err());
}

#[test]
fn github_default_source_enforces_https_and_host_allowlist() {
    let source = ReleaseSource::github_default();
    assert!(
        source
            .validate_url(&reqwest::Url::parse("https://github.com/locez/merry").unwrap())
            .is_ok()
    );
    assert!(
        source
            .validate_url(
                &reqwest::Url::parse("https://objects.githubusercontent.com/asset").unwrap()
            )
            .is_ok()
    );
    assert!(matches!(
        source.validate_url(&reqwest::Url::parse("http://github.com/locez/merry").unwrap()),
        Err(UpdateError::DisallowedUrl { .. })
    ));
    assert!(matches!(
        source.validate_url(&reqwest::Url::parse("https://evil.example/merry.tar.gz").unwrap()),
        Err(UpdateError::DisallowedUrl { .. })
    ));
}

#[test]
fn env_suppression_and_stale_backup_cleanup_behave_as_documented() {
    assert!(!is_suppressed_by_env_values(None, None));
    assert!(!is_suppressed_by_env_values(Some("0"), Some("false")));
    assert!(is_suppressed_by_env_values(Some("1"), None));
    assert!(is_suppressed_by_env_values(Some("true"), None));
    assert!(is_suppressed_by_env_values(None, Some("true")));

    let dir = TempDir::new().expect("tempdir");
    let exe = dir.path().join("merry.exe");
    let old = stale_backup_path(&exe);
    fs::write(&exe, b"new").unwrap();
    fs::write(&old, b"old").unwrap();
    cleanup_stale_binary_at(&exe);
    assert!(exe.exists());
    assert!(!old.exists());
}

#[tokio::test]
async fn end_to_end_tar_gz_update_verifies_checksum_smoke_check_and_replaces_binary() {
    let dir = TempDir::new().expect("tempdir");
    let target = test_target(ArchiveFormat::TarGz);
    #[cfg(unix)]
    let (payload, run_smoke_check): (Vec<u8>, bool) =
        (b"#!/bin/sh\necho 'merry 0.2.0'\n".to_vec(), true);
    #[cfg(not(unix))]
    let (payload, run_smoke_check): (Vec<u8>, bool) = (b"new-merry-0.2.0".to_vec(), false);

    let assets = make_release_assets("v0.2.0", target, &payload);
    let server = MockReleaseServer::start("/releases/tag/v0.2.0".to_owned(), assets).await;
    let ctx = make_context(&dir, "0.1.4", target, server.source(), run_smoke_check);
    let cancel = CancellationToken::new();

    let outcome = run_update_with(
        &ctx,
        &Args {
            check: false,
            version: None,
            force: false,
        },
        &cancel,
    )
    .await
    .expect("update should succeed");

    assert_eq!(
        outcome,
        UpdateOutcome::Updated {
            from: Version::parse("0.1.4").unwrap(),
            to: Version::parse("0.2.0").unwrap(),
            exe_path: ctx.exe_path.clone(),
        }
    );
    assert_eq!(fs::read(&ctx.exe_path).unwrap(), payload);
    let cached = read_cache(ctx.cache_path.as_deref().unwrap()).expect("cache written");
    assert_eq!(cached.latest_version, "0.2.0");

    server.stop().await;
}

#[tokio::test]
async fn end_to_end_zip_update_handles_windows_backslash_entries() {
    let dir = TempDir::new().expect("tempdir");
    let target = test_target(ArchiveFormat::Zip);
    let payload = b"windows-merry-0.2.0-exe";
    let assets = make_release_assets("v0.2.0", target, payload);
    let server = MockReleaseServer::start("/releases/tag/v0.2.0".to_owned(), assets).await;
    let ctx = make_context(&dir, "0.1.4", target, server.source(), false);
    let cancel = CancellationToken::new();

    let outcome = run_update_with(
        &ctx,
        &Args {
            check: false,
            version: Some("0.2.0".to_owned()),
            force: false,
        },
        &cancel,
    )
    .await
    .expect("zip update should succeed");

    assert!(matches!(outcome, UpdateOutcome::Updated { .. }));
    assert_eq!(fs::read(&ctx.exe_path).unwrap(), payload);
    server.stop().await;
}

#[tokio::test]
async fn check_mode_and_up_to_date_and_prerelease_do_not_modify_binary() {
    let dir = TempDir::new().expect("tempdir");
    let target = test_target(ArchiveFormat::TarGz);
    let server = MockReleaseServer::start("/releases/tag/v0.2.0".to_owned(), HashMap::new()).await;
    let cancel = CancellationToken::new();

    // --check reports availability without touching binary.
    let ctx = make_context(&dir, "0.1.4", target, server.source(), false);
    let check_outcome = run_update_with(
        &ctx,
        &Args {
            check: true,
            version: None,
            force: false,
        },
        &cancel,
    )
    .await
    .expect("check succeeds");
    assert_eq!(
        check_outcome,
        UpdateOutcome::CheckAvailable {
            current: Version::parse("0.1.4").unwrap(),
            target: Version::parse("0.2.0").unwrap(),
        }
    );
    assert_eq!(fs::read(&ctx.exe_path).unwrap(), b"old-merry-binary");

    // Already on 0.2.0 -> UpToDate.
    let current_ctx = make_context(&dir, "0.2.0", target, server.source(), false);
    let up_to_date = run_update_with(
        &current_ctx,
        &Args {
            check: false,
            version: None,
            force: false,
        },
        &cancel,
    )
    .await
    .expect("up to date succeeds");
    assert!(matches!(up_to_date, UpdateOutcome::UpToDate { .. }));
    server.stop().await;

    // Prerelease on /releases/latest is skipped unless explicitly requested.
    let pre_server =
        MockReleaseServer::start("/releases/tag/v0.3.0-rc.1".to_owned(), HashMap::new()).await;
    let pre_ctx = make_context(&dir, "0.2.0", target, pre_server.source(), false);
    let pre_outcome = run_update_with(
        &pre_ctx,
        &Args {
            check: false,
            version: None,
            force: false,
        },
        &cancel,
    )
    .await
    .expect("prerelease skipped");
    assert!(matches!(pre_outcome, UpdateOutcome::UpToDate { .. }));
    pre_server.stop().await;
}

#[tokio::test]
async fn checksum_mismatch_and_oversized_sums_and_managed_install_leave_binary_untouched() {
    let dir = TempDir::new().expect("tempdir");
    let target = test_target(ArchiveFormat::TarGz);
    let archive_name = target.archive_name("v0.2.0");
    let mut bad_assets = make_release_assets("v0.2.0", target, b"tampered-binary");
    bad_assets.insert(
        "v0.2.0/SHA256SUMS.txt".to_owned(),
        MockAsset::Bytes(format!("{}  {archive_name}\n", "0".repeat(64)).into_bytes()),
    );
    let server = MockReleaseServer::start("/releases/tag/v0.2.0".to_owned(), bad_assets).await;
    let ctx = make_context(&dir, "0.1.4", target, server.source(), false);
    let cancel = CancellationToken::new();

    let err = run_update_with(
        &ctx,
        &Args {
            check: false,
            version: None,
            force: false,
        },
        &cancel,
    )
    .await
    .expect_err("checksum mismatch must abort update");
    assert!(matches!(err, UpdateError::ChecksumMismatch { .. }), "{err}");
    assert_eq!(fs::read(&ctx.exe_path).unwrap(), b"old-merry-binary");
    server.stop().await;

    // Oversized SHA256SUMS.txt must be rejected.
    let mut big_assets = HashMap::new();
    big_assets.insert(
        "v0.2.0/SHA256SUMS.txt".to_owned(),
        MockAsset::Bytes(vec![b'a'; (MAX_SHA256SUMS_BYTES as usize) + 1024]),
    );
    let big_server = MockReleaseServer::start("/releases/tag/v0.2.0".to_owned(), big_assets).await;
    let big_ctx = make_context(&dir, "0.1.4", target, big_server.source(), false);
    let err = run_update_with(
        &big_ctx,
        &Args {
            check: false,
            version: Some("v0.2.0".to_owned()),
            force: false,
        },
        &cancel,
    )
    .await
    .expect_err("oversized SHA256SUMS.txt must fail");
    assert!(matches!(err, UpdateError::ResponseTooLarge { .. }), "{err}");
    big_server.stop().await;

    // Managed Nix path is refused even with --force; Cargo bin requires --force.
    let managed_ctx = UpdateContext {
        current_version: Version::parse("0.1.4").unwrap(),
        target,
        exe_path: Path::new("/nix/store/abc-merry/bin/merry").to_path_buf(),
        source: ReleaseSource::github_default(),
        cache_path: None,
        run_smoke_check: false,
    };
    let err = run_update_with(
        &managed_ctx,
        &Args {
            check: false,
            version: Some("0.2.0".to_owned()),
            force: true,
        },
        &cancel,
    )
    .await
    .expect_err("managed install must be rejected");
    assert!(matches!(err, UpdateError::ManagedInstall { .. }), "{err}");

    let cargo_ctx = UpdateContext {
        current_version: Version::parse("0.1.4").unwrap(),
        target,
        exe_path: Path::new("/home/alice/.cargo/bin/merry").to_path_buf(),
        source: ReleaseSource::github_default(),
        cache_path: None,
        run_smoke_check: false,
    };
    let err = run_update_with(
        &cargo_ctx,
        &Args {
            check: false,
            version: Some("0.2.0".to_owned()),
            force: false,
        },
        &cancel,
    )
    .await
    .expect_err("cargo bin without --force must be rejected");
    assert!(
        matches!(err, UpdateError::CargoInstallRequiresForce { .. }),
        "{err}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn failing_smoke_check_aborts_before_replacing_installed_binary() {
    let dir = TempDir::new().expect("tempdir");
    let target = test_target(ArchiveFormat::TarGz);
    let broken_script = b"#!/bin/sh\necho 'merry 9.9.9'\n";
    let assets = make_release_assets("v0.2.0", target, broken_script);
    let server = MockReleaseServer::start("/releases/tag/v0.2.0".to_owned(), assets).await;
    let ctx = make_context(&dir, "0.1.4", target, server.source(), true);
    let cancel = CancellationToken::new();

    let err = run_update_with(
        &ctx,
        &Args {
            check: false,
            version: None,
            force: false,
        },
        &cancel,
    )
    .await
    .expect_err("mismatched smoke check must abort");
    assert!(matches!(err, UpdateError::SmokeCheckFailed { .. }), "{err}");
    assert_eq!(fs::read(&ctx.exe_path).unwrap(), b"old-merry-binary");
    server.stop().await;
}

#[tokio::test]
async fn redirect_to_disallowed_host_and_cancellation_are_rejected() {
    let dir = TempDir::new().expect("tempdir");
    let target = test_target(ArchiveFormat::TarGz);
    let server = MockReleaseServer::start(
        "https://evil.example/releases/tag/v9.9.9".to_owned(),
        HashMap::new(),
    )
    .await;
    let ctx = make_context(&dir, "0.1.4", target, server.source(), false);
    let cancel = CancellationToken::new();

    let err = run_update_with(
        &ctx,
        &Args {
            check: true,
            version: None,
            force: false,
        },
        &cancel,
    )
    .await
    .expect_err("redirect to disallowed host must fail");
    assert!(matches!(err, UpdateError::DisallowedUrl { .. }), "{err}");

    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let err = run_update_with(
        &ctx,
        &Args {
            check: true,
            version: None,
            force: false,
        },
        &pre_cancelled,
    )
    .await
    .expect_err("cancelled update must return Cancelled");
    assert!(matches!(err, UpdateError::Cancelled), "{err}");
    server.stop().await;

    // Asset download redirecting to a disallowed external host must be blocked
    // by the reqwest custom redirect policy.
    let archive_name = target.archive_name("v0.2.0");
    let mut redirect_assets = HashMap::new();
    redirect_assets.insert(
        "v0.2.0/SHA256SUMS.txt".to_owned(),
        MockAsset::Bytes(format!("{}  {archive_name}\n", "a".repeat(64)).into_bytes()),
    );
    redirect_assets.insert(
        format!("v0.2.0/{archive_name}"),
        MockAsset::Redirect("https://evil.example/merry.tar.gz".to_owned()),
    );
    let asset_server =
        MockReleaseServer::start("/releases/tag/v0.2.0".to_owned(), redirect_assets).await;
    let asset_ctx = make_context(&dir, "0.1.4", target, asset_server.source(), false);
    let err = run_update_with(
        &asset_ctx,
        &Args {
            check: false,
            version: Some("v0.2.0".to_owned()),
            force: false,
        },
        &cancel,
    )
    .await
    .expect_err("asset redirect to disallowed host must fail");
    assert!(matches!(err, UpdateError::DisallowedUrl { .. }), "{err}");
    assert_eq!(fs::read(&asset_ctx.exe_path).unwrap(), b"old-merry-binary");
    asset_server.stop().await;
}

#[test]
fn pax_path_and_gnu_longname_together_do_not_leak_to_next_tar_entry() {
    let pax_record = b"26 path=other/entry-a.txt\n";
    let archive_bytes = build_tar_gz(&[
        ("PaxHeader", b'x', pax_record),
        ("././@LongLink", b'L', b"leaked/wrong-name\0"),
        ("placeholder", b'0', b"first"),
        ("pkg/merry", b'0', b"real-binary"),
    ]);

    let dir = TempDir::new().expect("tempdir");
    let tar_path = dir.path().join("pax-and-gnu.tar.gz");
    let dest = dir.path().join("merry");
    fs::write(&tar_path, archive_bytes).expect("write tar");

    let written = extract_binary_from_tar_gz(&tar_path, "pkg/merry", &dest, MAX_BINARY_BYTES)
        .expect("second entry should keep its own name");
    assert_eq!(written, b"real-binary".len() as u64);
    assert_eq!(fs::read(&dest).unwrap(), b"real-binary");
}

#[test]
fn smoke_check_version_matcher_requires_exact_version_token() {
    let v020 = Version::parse("0.2.0").unwrap();
    assert!(stdout_matches_version("merry 0.2.0\n", &v020));
    assert!(stdout_matches_version("merry v0.2.0\n", &v020));
    assert!(!stdout_matches_version("merry 0.2.0-rc.1\n", &v020));
    assert!(!stdout_matches_version("merry 10.2.0\n", &v020));
    assert!(!stdout_matches_version("merry 0.2.01\n", &v020));
}

#[tokio::test]
async fn tui_background_update_check_uses_24h_cache_and_refreshes_when_stale() {
    let dir = TempDir::new().expect("tempdir");
    let cache_path = dir.path().join("update-check.json");
    let server = MockReleaseServer::start("/releases/tag/v0.2.0".to_owned(), HashMap::new()).await;
    let current = parse_release_version("0.1.4").unwrap();
    let cancel = CancellationToken::new();

    // Fresh cache avoids network entirely.
    write_cache_atomic(
        &cache_path,
        &UpdateCheckCache {
            checked_at_unix_secs: 1_000_000,
            latest_version: "0.1.9".to_owned(),
        },
    )
    .expect("write fresh cache");
    let fresh = check_for_tui_update(
        &server.source(),
        &cache_path,
        &current,
        1_000_000 + 60,
        &cancel,
    )
    .await;
    assert_eq!(fresh.as_deref(), Some("v0.1.9"));
    assert_eq!(server.latest_hits(), 0, "fresh cache must not hit network");

    // Stale cache (>= 24h) queries mock release server and rewrites cache.
    let stale_now = 1_000_000 + UPDATE_CHECK_TTL_SECS;
    let refreshed =
        check_for_tui_update(&server.source(), &cache_path, &current, stale_now, &cancel).await;
    assert_eq!(refreshed.as_deref(), Some("v0.2.0"));
    assert_eq!(server.latest_hits(), 1);
    let updated_cache = read_cache(&cache_path).expect("updated cache");
    assert_eq!(updated_cache.checked_at_unix_secs, stale_now);
    assert_eq!(updated_cache.latest_version, "0.2.0");

    // Already on latest -> None (and served from fresh cache).
    let latest_current = parse_release_version("0.2.0").unwrap();
    let none = check_for_tui_update(
        &server.source(),
        &cache_path,
        &latest_current,
        stale_now + 10,
        &cancel,
    )
    .await;
    assert_eq!(none, None);
    assert_eq!(server.latest_hits(), 1);

    server.stop().await;
}
