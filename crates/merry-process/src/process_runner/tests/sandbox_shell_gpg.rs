//! Real-sandbox tests for bash -c, login PATH, cwd pre-check, and Landlock GPG staging.

use super::{fixture_root, intent as pwd_intent, sandbox_execution::run_shell};
use crate::{LocalProcessBackend, ProcessBackend, ProcessBackendMode, ProcessBackendOptions};
use crate::{ProcessEnvIsolation, ProcessSessionRequest, WorkspaceProcessEnvironment};
use merry_runtime::{ProcessActionIntent, ProcessEnvPolicy, ProcessExitStatus, ProcessRunner};
use std::fs;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn bash_c_login_path_and_cwd_precheck() {
    let ctx = merry_runtime::ProcessRunnerContext::new(CancellationToken::new());
    let root = tempfile::tempdir_in(fixture_root()).unwrap();
    let (ws, home) = (root.path().join("ws"), root.path().join("home"));
    fs::create_dir_all(ws.join("wt/core")).unwrap();
    let _ = (
        fs::create_dir(&home),
        fs::write(ws.join("wt/core/f.txt"), "x"),
    );
    fs::write(home.join(".bash_profile"), "echo NO\n").unwrap();
    let mut modes = vec![ProcessBackendMode::Host];
    if crate::probe_workspace_sandbox().is_ok() {
        modes.push(ProcessBackendMode::Isolated);
        let p = crate::action_process_path();
        let e = WorkspaceProcessEnvironment::new(p, &home, "/tmp").unwrap();
        let r = crate::WorkspaceProcessRunner::new_at_workspace_root(&ws).with_environment(e);
        let sh = "printf '%s|%s' \"${BASH_ENV:-u}\" \"${ENV:-u}\"; exit 7";
        let a = vec!["bash".into(), "-c".into(), sh.into()];
        let i = ProcessActionIntent::new(a, None, ProcessEnvPolicy::empty(), None, 4096, 4096);
        let o = r.run(i.unwrap(), ctx.clone()).await.unwrap();
        assert_eq!(o.status(), ProcessExitStatus::Exited(7));
        assert_eq!((o.stdout_text(), o.stderr_text()), ("u|u", ""));
    }
    let iso = ProcessEnvIsolation::default();
    let iso = iso.extend_removed_vars(["ISO".into()]).unwrap();
    let opts = ProcessBackendOptions::new().with_login_shell_path("/opt/m-probe:/usr/bin");
    let opts = opts.with_env_isolation(iso);
    let fts = ProcessExitStatus::FailedToStart;
    for mode in modes {
        let be = LocalProcessBackend::new(&ws, mode, opts.clone()).unwrap();
        let po = run_shell(be.new_session().runner().as_ref(), "echo \"$PATH\"", &ctx).await;
        assert!(po.ok() && po.stdout_text().contains("/opt/m-probe"));
        let req = ProcessSessionRequest::new().with_default_working_dir("wt/core");
        let r = be.new_session_with(req).unwrap().runner();
        let run = |i| r.run(i, ctx.clone());
        let o1 = run(pwd_intent(Some("wt/core"))).await.unwrap();
        let s1 = o1.stderr_text();
        assert!(o1.status() == fts && s1.contains("does not exist") && s1.contains("cwd: \".\""));
        let o2 = run(pwd_intent(Some("f.txt"))).await.unwrap();
        assert!(o2.status() == fts && o2.stderr_text().contains("not a directory"));
        let (a, ep) = (vec!["pwd".into()], ProcessEnvPolicy::empty());
        let ti = ProcessActionIntent::new(a, Some("wt/core".into()), ep, None, 32, 32).unwrap();
        let t = run(ti).await.unwrap();
        assert!(t.status() == fts && t.stderr_truncated());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn landlock_gpg_agent_signs_and_isolates_per_command() {
    use merry_runtime::{HostIntegration, PathAccess, PathAccessRule, PathAccessRuleSource};
    use std::{ffi::OsString, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};
    let ok = ["gpg", "gpgconf", "git"]
        .into_iter()
        .all(|b| crate::tests::find_unix_bin(b).is_some());
    if crate::probe_workspace_sandbox().is_err() || !ok {
        return;
    }
    struct G(PathBuf);
    impl Drop for G {
        fn drop(&mut self) {
            let mut c = Command::new("sh");
            c.args(["-c", "gpgconf --kill gpg-agent; gpgconf --remove-socketdir"]);
            let _ = c.env("GNUPGHOME", &self.0).status();
        }
    }
    let root = tempfile::tempdir_in(fixture_root()).unwrap();
    let (gh, ws) = (root.path().join("gnupg"), root.path().join("repo"));
    let _ = (fs::create_dir(&gh), fs::create_dir(&ws));
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();
    let _g = G(gh.clone());
    let mut ov: Vec<(OsString, OsString)> = vec![("GIT_CONFIG_GLOBAL".into(), "/dev/null".into())];
    ov.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
    let setup = "gpg --batch --passphrase '' --quick-generate-key 'M <t@e.test>' ed25519 sign never && git init -q && git config user.name M && git config user.email t@e.test && git config commit.gpgsign true && printf v1 > a.txt && git add a.txt";
    let mut sh = Command::new("sh");
    sh.args(["-c", setup]).current_dir(&ws);
    let init = sh.env("GNUPGHOME", &gh).envs(ov.clone()).output().unwrap();
    if !init.status.success() {
        assert!(String::from_utf8_lossy(&init.stderr).contains("File name too long"));
        return;
    }
    let ev = [("GNUPGHOME".into(), gh.as_os_str().to_owned())];
    let socks = crate::GpgAgentSockets::discover(root.path(), &ev).await;
    ov.push(("HOST_GPG".into(), gh.as_os_str().to_owned()));
    let opts = ProcessBackendOptions::new()
        .with_host_integrations([HostIntegration::GpgAgent])
        .with_gpg_agent_sockets(socks.unwrap().unwrap())
        .with_environment_overrides(ov);
    let sb = |o| LocalProcessBackend::sandboxed(&ws, o).unwrap();
    let r = sb(opts.clone()).new_session().runner();
    let ctx = merry_runtime::ProcessRunnerContext::new(CancellationToken::new());
    let c1 = "printf '%s' \"$GNUPGHOME\">.s1 && test -r \"$(gpgconf --list-dirs agent-socket)\" && git commit -m ok && git verify-commit HEAD && rm -f \"$GNUPGHOME/pubring.kbx\" \"$GNUPGHOME/gpg.conf\"";
    let r1 = run_shell(r.as_ref(), c1, &ctx).await;
    let e1 = r1.stderr_text();
    assert!(r1.ok() && !e1.contains("Permission denied"), "{e1}");
    let s1 = PathBuf::from(fs::read_to_string(ws.join(".s1")).unwrap());
    let c2 = "printf '%s' \"$GNUPGHOME\">.s2 && printf ok|gpg --batch --yes --detach-sign -a>/dev/null && ! ls \"$HOST_GPG/private-keys-v1.d\" 2>/dev/null && ! (printf x>>\"$GNUPGHOME/pubring.kbx\") 2>/dev/null && ! touch \"$HOST_GPG/tamper\" 2>/dev/null";
    assert!(run_shell(r.as_ref(), c2, &ctx).await.ok());
    let s2 = PathBuf::from(fs::read_to_string(ws.join(".s2")).unwrap());
    assert!(s1 != gh && !s1.exists() && s2 != s1 && !s2.exists() && !gh.join("tamper").exists());
    let ru = PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw()));
    if ru.is_dir() {
        let src = PathAccessRuleSource::TrustedGlobalConfig;
        let opts = opts.extend_path_rules([PathAccessRule::new(ru, PathAccess::ReadWrite, src)]);
        let rw = sb(opts).new_session().runner();
        let c3 = "gpgconf --list-dirs agent-socket>.sock && test -r \"$(cat .sock)\" && printf ok|gpg --batch --yes --detach-sign -a>/dev/null";
        assert!(run_shell(rw.as_ref(), c3, &ctx).await.ok());
        assert!(!PathBuf::from(fs::read_to_string(ws.join(".sock")).unwrap().trim()).exists());
    }
}
