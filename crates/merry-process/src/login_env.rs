//! One-shot startup login-shell `PATH` probe and precedence-preserving merge.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

/// Probes the host login shell's `PATH` once per process (`None` in tests/non-Unix/failure).
pub async fn probe_login_shell_path() -> Option<OsString> {
    #[cfg(any(test, not(unix)))]
    {
        None
    }
    #[cfg(all(unix, not(test)))]
    {
        static CACHED: tokio::sync::OnceCell<Option<OsString>> = tokio::sync::OnceCell::const_new();
        CACHED.get_or_init(unix::probe_host).await.clone()
    }
}

pub(crate) fn merge_login_path(current: &OsStr, login: &OsStr) -> OsString {
    const SYS: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"];
    let s = |r| std::env::split_paths(r).filter(|p| !p.as_os_str().is_empty());
    let (ld, cur): (Vec<_>, Vec<_>) = (s(login).collect(), s(current).collect());
    if ld.is_empty() {
        return current.to_os_string();
    }
    let mut seen = HashSet::new();
    let is_sys = |p: &PathBuf| p.to_str().is_some_and(|x| SYS.contains(&x));
    let extra = cur.iter().filter(|p| !ld.contains(p) && !is_sys(p));
    let out = extra.chain(&ld).chain(&cur).filter(|p| seen.insert(*p));
    std::env::join_paths(out).unwrap_or_else(|_| current.to_os_string())
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::ProcessEnvIsolation as Iso;
    use rustix::process::{Pid, Signal, kill_process_group};
    use std::{path::Path, process::Stdio, time::Duration};
    use tokio::io::AsyncReadExt;

    pub(super) const CMD: &str = "command printf '__MERRY_PATH_S__%s__MERRY_PATH_E__' \"${PATH-}\"";

    #[cfg(not(test))]
    pub(super) async fn probe_host() -> Option<OsString> {
        use std::os::unix::fs::PermissionsExt;
        let ok = |m: std::fs::Metadata| m.is_file() && m.permissions().mode() & 0o111 != 0;
        let sh = match select_shell(std::env::var_os("SHELL").as_deref()) {
            Some(p) if tokio::fs::metadata(&p).await.is_ok_and(ok) => p,
            _ => PathBuf::from("bash"),
        };
        probe(&sh, ["-lc", CMD], 2000, &Iso::default()).await
    }

    pub(super) async fn probe(sh: &Path, a: [&str; 2], ms: u64, iso: &Iso) -> Option<OsString> {
        let mut cmd = tokio::process::Command::new(sh);
        iso.apply_to_tokio_command(&mut cmd);
        cmd.args(a).stdin(Stdio::null());
        cmd.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut ch = cmd.kill_on_drop(true).process_group(0).spawn().ok()?;
        let mut out = ch.stdout.take()?;
        let res = tokio::time::timeout(Duration::from_millis(ms), async {
            let (mut buf, mut tmp) = (Vec::new(), [0_u8; 4096]);
            loop {
                let n = out.read(&mut tmp).await.ok()?;
                if n == 0 {
                    return ch.wait().await.ok()?.success().then_some(buf);
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > 256 * 1024 || marked(&buf).is_some() {
                    return (buf.len() <= 256 * 1024).then_some(buf);
                }
            }
        })
        .await;
        drop(out);
        if let Some(pid) = ch.id().and_then(|id| Pid::from_raw(id as _)) {
            let _ = (kill_process_group(pid, Signal::KILL), ch.start_kill());
            let _ = tokio::time::timeout(Duration::from_millis(200), ch.wait()).await;
        }
        let b = res.ok()??;
        let s = std::str::from_utf8(marked(&b)?).ok()?;
        (!s.is_empty()).then(|| s.into())
    }

    pub(super) fn select_shell(raw: Option<&OsStr>) -> Option<PathBuf> {
        const OK: &[&str] = &["bash", "zsh", "sh", "dash", "ksh", "mksh", "ash"];
        let s = raw?.to_str()?.trim();
        let p = Path::new(s);
        let name = p.file_name().and_then(OsStr::to_str)?;
        (!s.contains('\0') && p.is_absolute() && OK.contains(&name)).then(|| p.into())
    }

    fn marked(b: &[u8]) -> Option<&[u8]> {
        let pos = |h: &[u8], n: &[u8]| h.windows(n.len()).position(|w| w == n);
        let r = &b[pos(b, b"__MERRY_PATH_S__")? + 16..];
        Some(&r[..pos(r, b"__MERRY_PATH_E__")?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn merge_precedence_and_unix_probe_contracts() {
        let j = |p: &[&str]| std::env::join_paths(p).unwrap();
        let l = j(&["/hb", "/c", "/usr/local/bin", "/usr/bin", "/bin"]);
        let g = j(&["/usr/local/bin", "/usr/bin", "/bin", "/sbin"]);
        let eg = j(&["/hb", "/c", "/usr/local/bin", "/usr/bin", "/bin", "/sbin"]);
        let v = j(&["/v", "/usr/local/bin", "/usr/bin", "/bin"]);
        let ev = j(&["/v", "/hb", "/c", "/usr/local/bin", "/usr/bin", "/bin"]);
        assert_eq!(merge_login_path(&g, &l), eg);
        assert_eq!(merge_login_path(&v, &l), ev);
        assert_eq!(merge_login_path(OsStr::new(""), &l), l);
        assert_eq!(probe_login_shell_path().await, None);
        #[cfg(unix)]
        {
            use std::{
                path::Path,
                time::{Duration, Instant},
            };
            let sel = |s| unix::select_shell(Some(OsStr::new(s)));
            let bad = ["/usr/bin/fish", "/sbin/nologin", "bash", ""];
            assert_eq!(sel("/bin/zsh"), Some("/bin/zsh".into()));
            assert!(bad.iter().all(|b| sel(b).is_none()));
            let (d, k) = (
                crate::ProcessEnvIsolation::default(),
                ["CARGO_MANIFEST_DIR".into()],
            );
            let iso = d.extend_removed_vars(k).unwrap();
            let (sh, c, t0) = (Path::new("/bin/sh"), unix::CMD, Instant::now());
            let bg = format!("(sleep 5 &); echo hi; PATH=\"/x:${{CARGO_MANIFEST_DIR:-ok}}\"; {c}");
            let got = unix::probe(sh, ["-c", &bg], 2000, &iso).await;
            assert!(got == Some("/x:ok".into()) && t0.elapsed() < Duration::from_secs(1));
            let empty = format!("(sleep 5 &); PATH=''; {c}");
            let t1 = Instant::now();
            for (cmd, ms) in [(empty.as_str(), 2000), ("exit 1", 2000), ("sleep 30", 150)] {
                assert!(unix::probe(sh, ["-c", cmd], ms, &iso).await.is_none());
            }
            assert!(t1.elapsed() < Duration::from_secs(2));
        }
    }
}
