use super::{
    Args, AuthCommand, AuthProvider, LoginArgs, LogoutArgs, StatusArgs,
    enabled::{AuthCommandContext, execute_auth_command},
};
use crate::cli_exit::CliExit;
use merry_app::{
    chatgpt_siwc::{
        ChatGptSiwcStore, DEFAULT_RESOURCE, SiwcClientConfig, SiwcClientMode, SiwcStorePaths,
    },
    config::XdgPaths,
    testing::siwc_mock::MockSiwcIdp,
};
use std::{sync::Arc, sync::atomic::Ordering, time::Duration};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

fn test_ctx(idp: &MockSiwcIdp) -> (tempfile::TempDir, AuthCommandContext) {
    let dir = tempfile::tempdir().expect("tempdir");
    let xdg_paths = XdgPaths::from_parts(
        dir.path().join("home"),
        Some(dir.path().join("config")),
        Some(dir.path().join("state")),
    )
    .with_data_home(dir.path().join("data"));
    let cfg = SiwcClientConfig::new(
        &idp.issuer,
        DEFAULT_RESOURCE,
        SiwcClientMode::Dynamic {
            agent_name_hint: "merry".into(),
        },
    )
    .unwrap();
    let store = Arc::new(
        ChatGptSiwcStore::with_client_config(SiwcStorePaths::from_xdg_paths(&xdg_paths), cfg)
            .unwrap(),
    );
    (
        dir,
        AuthCommandContext {
            xdg_paths,
            store,
            force_headless: true,
            login_timeout: Duration::from_secs(10),
            api_base_url: Some(format!("{}/v1", idp.issuer)),
        },
    )
}

async fn run_cmd(ctx: &AuthCommandContext, command: AuthCommand) -> (CliExit, String, String) {
    let mut stdin = BufReader::new(tokio::io::empty());
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = execute_auth_command(
        &Args { command },
        ctx,
        &mut stdin,
        &mut out,
        &mut err,
        CancellationToken::new(),
    )
    .await;
    (
        exit,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[tokio::test]
async fn login_manual_paste_invalid_retry_status_redaction_and_logout_warning() {
    let idp = MockSiwcIdp::start().await;
    let (_dir, ctx) = test_ctx(&idp);

    // Signed-out status first.
    let (exit, out, _) = run_cmd(&ctx, AuthCommand::Status(StatusArgs { provider: None })).await;
    assert!(matches!(exit, CliExit::Success));
    assert!(out.contains("Signed out"), "{out}");

    // Login with open stdin: invalid pasted URL warns on stderr, then valid URL completes.
    let (stdin_r, mut stdin_w) = tokio::io::duplex(4096);
    let (stderr_r, mut stderr_w) = tokio::io::duplex(4096);
    let mut stdout = Vec::new();
    let args = Args {
        command: AuthCommand::Login(LoginArgs {
            provider: AuthProvider::Chatgpt,
            reauth: false,
            no_browser: true,
        }),
    };
    let exit = {
        let mut stdin_reader = BufReader::new(stdin_r);
        let login_fut = execute_auth_command(
            &args,
            &ctx,
            &mut stdin_reader,
            &mut stdout,
            &mut stderr_w,
            CancellationToken::new(),
        );
        tokio::pin!(login_fut);

        let mut stderr_lines = BufReader::new(stderr_r);
        let mut auth_url = String::new();
        let mut line = String::new();
        loop {
            tokio::select! {
                res = &mut login_fut => break res,
                n = tokio::io::AsyncBufReadExt::read_line(&mut stderr_lines, &mut line) => {
                    if n.unwrap() == 0 { continue; }
                    let trimmed = line.trim().to_owned();
                    line.clear();
                    if trimmed.starts_with("http://127.0.0.1:") && trimmed.contains("/oauth/authorize") {
                        auth_url = trimmed;
                        idp.set_nonce_from_authorize_url(&auth_url);
                        stdin_w.write_all(b"not-a-url\n").await.unwrap();
                    } else if trimmed.starts_with("Invalid callback URL") {
                        let state = MockSiwcIdp::state_from_authorize_url(&auth_url);
                        let redir = auth_url
                            .split(['?', '&'])
                            .find_map(|p| p.strip_prefix("redirect_uri="))
                            .unwrap()
                            .replace("%3A", ":")
                            .replace("%2F", "/");
                        let cb = format!("{redir}?code=code_1&state={state}&client_id=oaiapp_test123\n");
                        stdin_w.write_all(cb.as_bytes()).await.unwrap();
                    }
                }
            }
        }
    };
    assert!(matches!(exit, CliExit::Success));
    let login_out = String::from_utf8(stdout).unwrap();
    assert!(
        login_out.contains("Signed in to ChatGPT") && login_out.contains("gpt-5.4"),
        "{login_out}"
    );
    assert!(!login_out.contains("at_secret_") && !login_out.contains("rt_secret_"));

    // Status reflects Signed in and redacts tokens.
    let (exit, status_out, _) = run_cmd(
        &ctx,
        AuthCommand::Status(StatusArgs {
            provider: Some(AuthProvider::Chatgpt),
        }),
    )
    .await;
    assert!(matches!(exit, CliExit::Success));
    assert!(
        status_out.contains("Signed in") && status_out.contains("alice@example.com"),
        "{status_out}"
    );
    assert!(!status_out.contains("at_secret_") && !status_out.contains("rt_secret_"));

    // Logout with 500 revocation still clears locally and warns on stderr.
    idp.fail_revoke.store(true, Ordering::SeqCst);
    let (exit, logout_out, logout_err) = run_cmd(
        &ctx,
        AuthCommand::Logout(LogoutArgs {
            provider: AuthProvider::Chatgpt,
            forget: true,
        }),
    )
    .await;
    assert!(matches!(exit, CliExit::Success));
    assert!(
        logout_out.contains("removed stored client registration"),
        "{logout_out}"
    );
    assert!(logout_err.contains("warning:"), "{logout_err}");
}

#[tokio::test]
async fn manual_mode_cancellation_with_open_stdin_exits_promptly() {
    let idp = MockSiwcIdp::start().await;
    let (_dir, ctx) = test_ctx(&idp);
    let (stdin_r, _stdin_w_kept_open) = tokio::io::duplex(256);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        c2.cancel();
    });
    let args = Args {
        command: AuthCommand::Login(LoginArgs {
            provider: AuthProvider::Chatgpt,
            reauth: false,
            no_browser: true,
        }),
    };
    let exit = tokio::time::timeout(
        Duration::from_secs(3),
        execute_auth_command(
            &args,
            &ctx,
            &mut BufReader::new(stdin_r),
            &mut out,
            &mut err,
            cancel,
        ),
    )
    .await
    .expect("must not hang on open stdin");
    assert!(matches!(exit, CliExit::Failure));
}
