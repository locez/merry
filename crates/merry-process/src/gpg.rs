use crate::TokioProcessRunner;
use merry_runtime::{
    ProcessActionIntent, ProcessEnvPolicy, ProcessRunner, ProcessRunnerContext, ProcessRunnerError,
};
use std::{
    ffi::OsString,
    path::{Component, Path, PathBuf},
    time::Duration,
};

/// Validated GnuPG home and socket paths, discovered without starting an agent.
///
/// Only the native socket is granted by the GPG integration. Other sockets are
/// tracked for isolation; SSH authentication requires its separate capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpgAgentSockets {
    home: PathBuf,
    agent: PathBuf,
    auxiliary: Vec<PathBuf>,
}

impl GpgAgentSockets {
    /// Validates explicit GnuPG home and native-agent paths without performing IO.
    pub fn new(
        home: impl Into<PathBuf>,
        agent: impl Into<PathBuf>,
    ) -> Result<Self, ProcessRunnerError> {
        let home = home.into();
        let agent = agent.into();
        validate(&home)?;
        validate(&agent)?;
        Ok(Self {
            home,
            agent,
            auxiliary: Vec::new(),
        })
    }

    /// Adds SSH, extra, or browser sockets that must not be implicitly exposed.
    pub fn with_auxiliary_sockets(
        mut self,
        sockets: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self, ProcessRunnerError> {
        for socket in sockets {
            validate(&socket)?;
            self.auxiliary.push(socket);
        }
        self.auxiliary.sort();
        self.auxiliary.dedup();
        Ok(self)
    }

    /// Returns the home used by GnuPG clients to locate their configuration.
    #[must_use]
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Returns the native GPG agent endpoint, not the SSH protocol endpoint.
    #[must_use]
    pub fn agent(&self) -> &Path {
        &self.agent
    }

    /// Returns the conventional public-key stores imported read-only by GPG integration.
    ///
    /// Private keys, host trust state, configuration, and backup files are not included.
    pub fn public_keyrings(&self) -> impl Iterator<Item = PathBuf> + '_ {
        ["pubring.kbx", "pubring.gpg"]
            .into_iter()
            .map(|name| self.home.join(name))
    }

    /// Rejects keyboxd-backed storage rather than exposing its writable host IPC interface
    /// or presenting an empty or stale file-based keyring as the user's public keys.
    pub fn validate_public_key_access(&self) -> Result<(), ProcessRunnerError> {
        match std::fs::metadata(self.home.join("public-keys.d/pubring.db")) {
            Ok(_) => Err(ProcessRunnerError::infrastructure(
                "gpg_agent public-key integration currently supports pubring.kbx and pubring.gpg; a keyboxd database was detected and its host write interface is not automatically authorized",
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(ProcessRunnerError::infrastructure(format!(
                "cannot inspect GPG public-key storage: {error}"
            ))),
        }
    }

    /// Enumerates native and auxiliary endpoints for sandbox exclusion.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.agent.as_path()).chain(self.auxiliary.iter().map(PathBuf::as_path))
    }

    /// Runs `gpgconf --list-dirs` with bounded output and a two-second timeout.
    ///
    /// Returns `None` if gpgconf is not installed. Does not read keys or start an
    /// agent; gpgconf may initialize its runtime socket directory. Invalid output
    /// and discovery failures are errors.
    pub async fn discover(
        home: &Path,
        overrides: &[(OsString, OsString)],
    ) -> Result<Option<Self>, ProcessRunnerError> {
        let search_path = overrides
            .iter()
            .rev()
            .find(|(name, _)| name == "PATH")
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        let mut program = None;
        for directory in std::env::split_paths(&search_path).filter(|path| path.is_absolute()) {
            let candidate = directory.join("gpgconf");
            if tokio::fs::metadata(&candidate)
                .await
                .is_ok_and(|metadata| metadata.is_file())
            {
                program = Some(candidate);
                break;
            }
        }
        let Some(program) = program else {
            return Ok(None);
        };
        let mut environment = overrides.to_vec();
        if !environment.iter().any(|(name, _)| name == "HOME") {
            environment.push((OsString::from("HOME"), home.as_os_str().to_owned()));
        }
        let runner = TokioProcessRunner::new().with_environment_overrides(environment)?;
        let program = program.to_str().ok_or_else(|| {
            ProcessRunnerError::infrastructure("gpgconf executable path is not UTF-8")
        })?;
        let intent = ProcessActionIntent::new(
            vec![program.to_owned(), "--list-dirs".to_owned()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            16 * 1024,
            1024,
        )
        .map_err(|error| {
            ProcessRunnerError::infrastructure(format!("invalid GPG discovery command: {error}"))
        })?;
        let context = ProcessRunnerContext::new(Default::default());
        let cancellation = context.cancellation_token().clone();
        let output = runner.run(intent, context);
        tokio::pin!(output);
        let output = tokio::select! {
            result = &mut output => result?,
            () = tokio::time::sleep(Duration::from_secs(2)) => {
                cancellation.cancel();
                let _ = output.await;
                return Err(ProcessRunnerError::infrastructure("gpgconf socket discovery timed out after two seconds"));
            }
        };
        if !output.ok() || output.stdout_truncated() || !output.stdout_is_utf8() {
            return Err(ProcessRunnerError::infrastructure(
                "gpgconf socket discovery failed or returned invalid/oversized output",
            ));
        }
        Self::parse(output.stdout_text()).map(Some)
    }

    fn parse(output: &str) -> Result<Self, ProcessRunnerError> {
        let mut home = None;
        let mut agent = None;
        let mut auxiliary = Vec::new();
        for line in output.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            match name {
                "homedir" => home = Some(decode(value)?),
                "agent-socket" => agent = Some(decode(value)?),
                "agent-ssh-socket"
                | "agent-extra-socket"
                | "agent-browser-socket"
                | "keyboxd-socket" => auxiliary.push(decode(value)?),
                _ => {}
            }
        }
        let missing = || {
            ProcessRunnerError::infrastructure("gpgconf did not report homedir and agent-socket")
        };
        Self::new(home.ok_or_else(missing)?, agent.ok_or_else(missing)?)?
            .with_auxiliary_sockets(auxiliary)
    }
}

fn validate(path: &Path) -> Result<(), ProcessRunnerError> {
    if !path.is_absolute()
        || path == Path::new("/")
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
        || path
            .to_str()
            .is_none_or(|value| value.chars().any(char::is_control))
    {
        return Err(ProcessRunnerError::infrastructure(
            "GPG socket and home paths must be clean absolute UTF-8 paths",
        ));
    }
    Ok(())
}

fn decode(value: &str) -> Result<PathBuf, ProcessRunnerError> {
    let mut bytes = value.bytes();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let digits = [bytes.next(), bytes.next()];
            let [Some(high), Some(low)] = digits else {
                return Err(ProcessRunnerError::infrastructure(
                    "invalid gpgconf path escape",
                ));
            };
            let high = char::from(high).to_digit(16);
            let low = char::from(low).to_digit(16);
            let (Some(high), Some(low)) = (high, low) else {
                return Err(ProcessRunnerError::infrastructure(
                    "invalid gpgconf path escape",
                ));
            };
            decoded
                .push(u8::try_from(high * 16 + low).map_err(|_| {
                    ProcessRunnerError::infrastructure("invalid gpgconf path byte")
                })?);
        } else {
            decoded.push(byte);
        }
    }
    let path = PathBuf::from(
        String::from_utf8(decoded)
            .map_err(|_| ProcessRunnerError::infrastructure("gpgconf path is not UTF-8"))?,
    );
    validate(&path)?;
    Ok(path)
}

#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
pub(crate) use staging::*;

#[cfg(not(all(feature = "sandbox", any(target_os = "linux", target_os = "macos"))))]
pub(crate) struct StagedGpgHome;

#[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
mod staging {
    use super::*;
    use std::fs::{self, OpenOptions, Permissions};
    use std::io::Write;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct GpgStagingSpec {
        pub(crate) tmp_root: PathBuf,
        pub(crate) agent_socket: PathBuf,
        pub(crate) keyrings: Vec<(String, PathBuf)>,
        pub(crate) runtime_gnupg_dir: Option<PathBuf>,
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn linux_runtime_gnupg_dir(blocked: impl Fn(&Path) -> bool) -> Option<PathBuf> {
        let uid = rustix::process::getuid().as_raw();
        ["/run", "/var/run"].into_iter().find_map(|b| {
            let d = PathBuf::from(format!("{b}/user/{uid}/gnupg"));
            let m = fs::symlink_metadata(&d).ok()?;
            (m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0 && !blocked(&d)).then_some(d)
        })
    }

    pub(crate) struct StagedGpgHome {
        pub(crate) dir: tempfile::TempDir,
        pub(crate) runtime_dir: Option<PathBuf>,
    }

    impl StagedGpgHome {
        pub(crate) fn create(spec: &GpgStagingSpec) -> Result<Self, ProcessRunnerError> {
            let (inf, mut o) = (ProcessRunnerError::infrastructure, OpenOptions::new());
            let err = |e: std::io::Error| inf(format!("GPG: {e}"));
            let dir = tempfile::tempdir_in(&spec.tmp_root).map_err(err)?;
            let p = dir.path();
            fs::set_permissions(p, Permissions::from_mode(0o700)).map_err(err)?;
            let sock = spec.agent_socket.to_str();
            let sock = sock.ok_or_else(|| inf("bad GPG".into()))?;
            let a = format!("%Assuan%\nsocket={sock}\n");
            let ab = a.as_bytes();
            o.write(true).create_new(true).mode(0o600);
            let w = |f, b: &[u8]| o.open(f).and_then(|mut x| x.write_all(b)).map_err(err);
            let cfg = b"no-autostart\nlock-never\nno-auto-check-trustdb\n";
            w(p.join("gpg.conf"), cfg)?;
            w(p.join("S.gpg-agent"), ab)?;
            for (n, t) in &spec.keyrings {
                symlink(t, p.join(n)).map_err(err)?;
            }
            #[cfg(not(target_os = "linux"))]
            let runtime_dir = None;
            #[cfg(target_os = "linux")]
            let runtime_dir = spec.runtime_gnupg_dir.as_deref().and_then(|g| {
                let d = g.join(format!("d.{}", gnupg_socketdir_hash(p.to_str()?)));
                fs::DirBuilder::new().mode(0o700).create(&d).ok()?;
                w(d.join("S.gpg-agent"), ab)
                    .map_err(|_| fs::remove_dir_all(&d))
                    .ok()?;
                Some(d)
            });
            Ok(Self { dir, runtime_dir })
        }
    }

    impl Drop for StagedGpgHome {
        fn drop(&mut self) {
            let _ = self.runtime_dir.take().map(fs::remove_dir_all);
        }
    }

    /// GnuPG `d.<hash>` suffix (`zb32(sha1(homedir), 120)`), matching `common/homedir.c`.
    #[cfg(target_os = "linux")]
    pub(super) fn gnupg_socketdir_hash(homedir: &str) -> String {
        use std::num::Wrapping as W;
        const Z: &[u8; 32] = b"ybndrfg8ejkmcpqxot1uwisza345h769";
        let t = homedir.trim_end_matches('/');
        let data = if t.is_empty() { b"/" } else { t.as_bytes() };
        let mut h = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0].map(W::<u32>);
        let mut p = [data, &[0x80]].concat();
        p.resize((p.len() + 8).div_ceil(64) * 64 - 8, 0);
        p.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
        for blk in p.as_chunks::<64>().0 {
            let (mut w, [mut a, mut b, mut c, mut d, mut e]) = ([0_u32; 80], h);
            for i in 0..80 {
                w[i] = match i {
                    0..16 => u32::from_be_bytes(blk.as_chunks::<4>().0[i]),
                    _ => (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1),
                };
                let (f, k) = match i / 20 {
                    0 => ((b & c) | (!b & d), W(0x5A82_7999)),
                    1 => (b ^ c ^ d, W(0x6ED9_EBA1)),
                    2 => ((b & c) | (b & d) | (c & d), W(0x8F1B_BCDC)),
                    _ => (b ^ c ^ d, W(0xCA62_C1D6)),
                };
                let t = W(a.0.rotate_left(5)) + f + e + k + W(w[i]);
                (a, b, c, d, e) = (t, a, W(b.0.rotate_left(30)), c, d);
            }
            h.iter_mut().zip([a, b, c, d, e]).for_each(|(s, v)| *s += v);
        }
        let b = h[..4].iter().fold(0_u128, |v, x| (v << 32) | x.0 as u128);
        let ch = |i| Z[((b >> (123 - i * 5)) as usize) & 31] as char;
        (0..24).map(ch).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_native_and_auxiliary_endpoints_without_conflating_protocols() {
        let root = if cfg!(windows) { "C:" } else { "" };
        let output = format!(
            "homedir:{root}/home/user/custom%3ahome\nagent-socket:{root}/run/agent/native\nagent-ssh-socket:{root}/run/agent/ssh\nagent-extra-socket:{root}/run/agent/extra\nagent-browser-socket:{root}/run/agent/browser\nkeyboxd-socket:{root}/run/agent/keyboxd\n"
        );
        let sockets = GpgAgentSockets::parse(&output).unwrap();
        assert_eq!(
            sockets.home(),
            Path::new(&format!("{root}/home/user/custom:home"))
        );
        assert_eq!(
            sockets.agent(),
            Path::new(&format!("{root}/run/agent/native"))
        );
        assert_eq!(sockets.paths().count(), 5);
        assert!(
            sockets
                .paths()
                .any(|path| path == Path::new(&format!("{root}/run/agent/keyboxd")))
        );
    }

    #[test]
    fn rejects_incomplete_or_unsafe_socket_discovery() {
        for output in [
            "homedir:/home/user",
            "homedir:/home/user\nagent-socket:relative",
            "homedir:/home/user\nagent-socket:/run/%00socket",
            "homedir:/home/user\nagent-socket:/run/%GGsocket",
            "homedir:/home/user\nagent-socket:/run/../socket",
        ] {
            assert!(GpgAgentSockets::parse(output).is_err());
        }
    }

    #[cfg(unix)]
    fn discovery_fixture(script: &str) -> (tempfile::TempDir, Vec<(OsString, OsString)>) {
        use std::os::unix::fs::PermissionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let program = fixture.path().join("gpgconf");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let environment = vec![
            (
                OsString::from("PATH"),
                fixture.path().as_os_str().to_owned(),
            ),
            (
                OsString::from("GNUPGHOME"),
                OsString::from("/custom/keyring"),
            ),
        ];
        (fixture, environment)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_uses_the_configured_home_and_never_launches_an_agent() {
        let (fixture, environment) = discovery_fixture(
            "test \"$#\" = 1 && test \"$1\" = --list-dirs && test \"$HOME\" = /fixture/home || exit 1\nprintf 'homedir:%s\\nagent-socket:/custom/runtime/native\\n' \"$GNUPGHOME\"",
        );
        let sockets = GpgAgentSockets::discover(Path::new("/fixture/home"), &environment)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sockets.home(), Path::new("/custom/keyring"));
        assert_eq!(sockets.agent(), Path::new("/custom/runtime/native"));
        assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 1);
        std::fs::remove_file(fixture.path().join("gpgconf")).unwrap();
        assert!(
            GpgAgentSockets::discover(Path::new("/fixture/home"), &environment)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_rejects_failure_and_oversized_output_without_reporting_output() {
        for script in [
            "printf 'private diagnostic' >&2; exit 1",
            "printf '%17000s' oversized",
        ] {
            let (_fixture, environment) = discovery_fixture(script);
            let error = GpgAgentSockets::discover(Path::new("/fixture/home"), &environment)
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("private diagnostic"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_times_out_and_cancels_the_process() {
        let sleep = crate::tests::unix_bin("sleep").replace('\'', "'\\''");
        let (_fixture, environment) = discovery_fixture(&format!("exec '{sleep}' 30"));
        let error = GpgAgentSockets::discover(Path::new("/fixture/home"), &environment)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"));
    }

    #[cfg(all(feature = "sandbox", any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn staged_gpg_home_and_hash() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (kr, rt) = (tmp.path().join("pubring.kbx"), tmp.path().join("rt"));
        let _ = (std::fs::write(&kr, "pk"), std::fs::create_dir(&rt));
        #[cfg(target_os = "linux")]
        {
            let h = staging::gnupg_socketdir_hash("/tmp/merry-gnupg-verify-hash-test///");
            assert_eq!(h, "mwji6fq543keoazgy7xa93tk");
        }
        let spec = GpgStagingSpec {
            tmp_root: tmp.path().into(),
            agent_socket: tmp.path().join("S.gpg-agent"),
            keyrings: vec![("pubring.kbx".into(), kr.clone())],
            runtime_gnupg_dir: Some(rt),
        };
        let s = StagedGpgHome::create(&spec).unwrap();
        let (p, rd) = (s.dir.path().to_path_buf(), s.runtime_dir.clone());
        let m = |f: PathBuf| std::fs::symlink_metadata(f).unwrap().permissions().mode() & 0o777;
        assert_eq!((m(p.clone()), m(p.join("S.gpg-agent"))), (0o700, 0o600));
        assert_eq!(std::fs::read_link(p.join("pubring.kbx")).unwrap(), kr);
        drop(s);
        assert!(!p.exists() && rd.is_none_or(|d| !d.join("S.gpg-agent").exists()));
    }
}
