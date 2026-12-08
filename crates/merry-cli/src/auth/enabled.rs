//! Enabled `chatgpt-siwc` implementation of `merry auth {login,status,logout}`.
//!
//! Thin CLI shell over [`merry_app::chatgpt_siwc_login::ChatGptSiwcLoginSession`]
//! and [`merry_app::chatgpt_siwc_store::ChatGptSiwcStore`].

use super::{Args, AuthCommand, AuthProvider, LoginArgs, LogoutArgs, StatusArgs};
use crate::cli_exit::CliExit;
use merry_app::{
    browser::{is_headless_or_ssh, open_browser_url},
    chatgpt_siwc_login::{
        ChatGptSiwcLoginOptions, ChatGptSiwcLoginSession, DEFAULT_SIWC_LOGIN_TIMEOUT,
        parse_manual_callback_url,
    },
    chatgpt_siwc_store::{ChatGptSiwcStore, SiwcAuthState, SiwcStorePaths},
    config::XdgPaths,
};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;

pub(super) fn run_cli(args: &Args) -> CliExit {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return CliExit::Unexpected(error.to_string()),
    };
    let exit = runtime.block_on(run_cli_async(args));
    // `tokio::io::stdin().read_line()` runs a blocking `read(0)` on Tokio's
    // blocking pool that cannot be interrupted when `stdin_task` is aborted
    // after loopback completion or Ctrl+C. All async tasks and `store.shutdown()`
    // have already completed in `run_cli_async`, so avoid hanging process exit.
    runtime.shutdown_background();
    exit
}

pub(super) async fn run_cli_async(args: &Args) -> CliExit {
    let paths = match XdgPaths::from_env() {
        Ok(paths) => paths,
        Err(error) => return CliExit::Unexpected(error.to_string()),
    };
    let store = match ChatGptSiwcStore::new(SiwcStorePaths::from_xdg_paths(&paths), None) {
        Ok(store) => Arc::new(store),
        Err(error) => return CliExit::Unexpected(error.to_string()),
    };
    let cancel = CancellationToken::new();
    let cancel_for_signal = cancel.clone();
    let signal_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_for_signal.cancel();
        }
    });

    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();
    let ctx = AuthCommandContext {
        paths,
        store: Arc::clone(&store),
        stdin: BufReader::new(tokio::io::stdin()),
        headless_env: is_headless_or_ssh(),
        api_base_url: None,
        login_timeout: DEFAULT_SIWC_LOGIN_TIMEOUT,
        cancel,
    };
    let result = execute_auth_command(args, ctx, &mut stdout, &mut stderr).await;

    signal_task.abort();
    let _ = signal_task.await;
    store.shutdown().await;

    match result {
        Ok(()) => CliExit::Success,
        Err(message) => CliExit::Unexpected(message),
    }
}

pub(super) struct AuthCommandContext<RIn> {
    pub(super) paths: XdgPaths,
    pub(super) store: Arc<ChatGptSiwcStore>,
    pub(super) stdin: RIn,
    pub(super) headless_env: bool,
    pub(super) api_base_url: Option<String>,
    pub(super) login_timeout: Duration,
    pub(super) cancel: CancellationToken,
}

pub(super) async fn execute_auth_command<WOut, WErr, RIn>(
    args: &Args,
    ctx: AuthCommandContext<RIn>,
    stdout: &mut WOut,
    stderr: &mut WErr,
) -> Result<(), String>
where
    WOut: AsyncWrite + Unpin,
    WErr: AsyncWrite + Unpin,
    RIn: AsyncBufRead + Unpin + Send + 'static,
{
    match &args.command {
        AuthCommand::Login(login) => run_login(login, ctx, stdout, stderr).await,
        AuthCommand::Status(status) => run_status(status, &ctx.store, stdout).await,
        AuthCommand::Logout(logout) => {
            run_logout(logout, &ctx.store, stdout, stderr, ctx.cancel).await
        }
    }
}

async fn run_login<WOut, WErr, RIn>(
    args: &LoginArgs,
    ctx: AuthCommandContext<RIn>,
    stdout: &mut WOut,
    stderr: &mut WErr,
) -> Result<(), String>
where
    WOut: AsyncWrite + Unpin,
    WErr: AsyncWrite + Unpin,
    RIn: AsyncBufRead + Unpin + Send + 'static,
{
    let AuthCommandContext {
        paths,
        store,
        mut stdin,
        headless_env,
        api_base_url,
        login_timeout,
        cancel,
    } = ctx;
    match args.provider {
        AuthProvider::Chatgpt => {}
    }

    let options = ChatGptSiwcLoginOptions {
        reauth: args.reauth,
        alias: None,
        api_base_url,
    };
    let session = ChatGptSiwcLoginSession::start(paths, store, options, &cancel)
        .await
        .map_err(|error| error.to_string())?;

    let auth_url = session.authorize_url().to_owned();
    let redirect_uri = session.redirect_uri().to_owned();
    let port = session.port();

    write_line(
        stderr,
        &format!("Open this URL to sign in with ChatGPT:\n  {auth_url}\n"),
    )
    .await?;

    let manual_mode = args.no_browser || headless_env;
    let mut stdin_task = None;
    let mut notice_rx = None;
    let manual_rx = if manual_mode {
        write_line(
            stderr,
            &format!(
                "Browser launch skipped (SSH/headless or --no-browser).\n\
                 If signing in from another machine, forward the callback port:\n\
                 \x20 ssh -L {port}:127.0.0.1:{port} <host>\n\
                 Or paste the full callback URL ({redirect_uri}?...) and press Enter:\n"
            ),
        )
        .await?;
        let (tx, rx) = oneshot::channel();
        let (err_tx, err_rx) = mpsc::channel::<String>(8);
        let redirect_for_task = redirect_uri.clone();
        let cancel_for_task = cancel.clone();
        let handle = tokio::spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                let read = tokio::select! {
                    biased;
                    () = cancel_for_task.cancelled() => return,
                    res = stdin.read_line(&mut line) => res,
                };
                match read {
                    Ok(0) => {
                        // Stdin reached EOF / non-interactive close: exit cleanly
                        // without cancelling the loopback listener.
                        return;
                    }
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match parse_manual_callback_url(trimmed, &redirect_for_task) {
                            Ok(params) => {
                                let _ = tx.send(params);
                                return;
                            }
                            Err(error) => {
                                let notice = format!(
                                    "Invalid callback URL ({error}). Paste the full {redirect_for_task}?... URL:\n"
                                );
                                tokio::select! {
                                    biased;
                                    () = cancel_for_task.cancelled() => return,
                                    send = err_tx.send(notice) => {
                                        if send.is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        stdin_task = Some(handle);
        notice_rx = Some(err_rx);
        Some(rx)
    } else {
        let open_result = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            res = open_browser_url(&auth_url) => Some(res),
        };
        if let Some(res) = open_result {
            if let Err(error) = res {
                write_line(
                    stderr,
                    &format!(
                        "Could not open browser automatically ({error}); open the URL above manually.\n"
                    ),
                )
                .await?;
            } else {
                write_line(
                    stderr,
                    "Waiting for ChatGPT sign-in callback in your browser (Ctrl+C to cancel)...\n",
                )
                .await?;
            }
        }
        None
    };

    let mut stderr_write_err = None;
    let complete_fut = session.complete(login_timeout, manual_rx, cancel.clone());
    tokio::pin!(complete_fut);
    let outcome_result = loop {
        tokio::select! {
            result = &mut complete_fut => break result,
            Some(notice) = recv_optional_notice(&mut notice_rx) => {
                if let Err(err) = write_line(stderr, &notice).await {
                    stderr_write_err = Some(err);
                    cancel.cancel();
                }
            }
        }
    };
    if let Some(handle) = stdin_task {
        handle.abort();
        let _ = handle.await;
    }
    if let Some(rx) = notice_rx.as_mut() {
        while let Ok(notice) = rx.try_recv() {
            if stderr_write_err.is_none()
                && let Err(err) = write_line(stderr, &notice).await
            {
                stderr_write_err = Some(err);
            }
        }
    }
    if let Some(err) = stderr_write_err {
        return Err(err);
    }
    let outcome = outcome_result.map_err(|error| error.to_string())?;

    for warning in &outcome.warnings {
        write_line(stderr, &format!("warning: {warning}\n")).await?;
    }

    let account = outcome
        .commit
        .email
        .as_deref()
        .unwrap_or(outcome.commit.subject_prefix.as_str());
    let plan_scope_line = if outcome.commit.has_plan_usage_scope {
        "Plan scope:    granted (chatgpt.tokens.use.direct)"
    } else {
        "Plan scope:    not granted (identity sign-in only; Plus/Pro/Team required for inference)"
    };
    let model_line = match outcome.default_model.as_deref() {
        Some(model) => format!("Default model: {model}"),
        None if !outcome.commit.has_plan_usage_scope => {
            "Default model: (plan usage not enabled)".to_owned()
        }
        None => "Default model: (not set — pass --model or choose one in /providers)".to_owned(),
    };
    let next_steps = if outcome.commit.has_plan_usage_scope {
        format!(
            "Next steps:    run `merry` or `merry run --provider {} \"<task>\"`",
            outcome.alias
        )
    } else {
        "Next steps:    run `merry auth status` to inspect sign-in state, or configure an API-key provider"
            .to_owned()
    };
    write_line(
        stdout,
        &format!(
            "Signed in to ChatGPT\n\
             Account:       {account}\n\
             Client ID:     {}\n\
             {plan_scope_line}\n\
             Provider:      {} (type = \"chatgpt-plan\")\n\
             {model_line}\n\
             {next_steps}\n",
            outcome.commit.client_id_prefix, outcome.alias
        ),
    )
    .await?;
    Ok(())
}

async fn run_status<WOut>(
    args: &StatusArgs,
    store: &ChatGptSiwcStore,
    stdout: &mut WOut,
) -> Result<(), String>
where
    WOut: AsyncWrite + Unpin,
{
    if let Some(provider) = args.provider {
        match provider {
            AuthProvider::Chatgpt => {}
        }
    }
    let status = store.status().await.map_err(|error| error.to_string())?;
    let state_label = match status.state {
        SiwcAuthState::SignedIn => "Signed in",
        SiwcAuthState::ReauthRequired => "Re-authentication required",
        SiwcAuthState::SignedOut => "Signed out",
    };
    let mut output = format!("Provider:    chatgpt\nStatus:      {state_label}\n");
    if let Some(email) = status.email.as_deref() {
        output.push_str(&format!("Account:     {email}\n"));
    }
    if let Some(subject) = status.subject_prefix.as_deref() {
        output.push_str(&format!("Subject:     {subject}\n"));
    }
    if let Some(client_id) = status.client_id_prefix.as_deref() {
        output.push_str(&format!("Client ID:   {client_id}\n"));
    }
    if status.state != SiwcAuthState::SignedOut {
        output.push_str(&format!(
            "Plan scope:  {}\n",
            if status.has_plan_usage_scope {
                "granted (chatgpt.tokens.use.direct)"
            } else {
                "missing"
            }
        ));
    }
    if let Some(exp) = status.expires_at_unix_secs {
        let expiry_text = format_expiry(exp, status.is_expired);
        output.push_str(&format!("Token exp:   {expiry_text}\n"));
    }
    write_line(stdout, &output).await
}

async fn run_logout<WOut, WErr>(
    args: &LogoutArgs,
    store: &ChatGptSiwcStore,
    stdout: &mut WOut,
    stderr: &mut WErr,
    cancel: CancellationToken,
) -> Result<(), String>
where
    WOut: AsyncWrite + Unpin,
    WErr: AsyncWrite + Unpin,
{
    match args.provider {
        AuthProvider::Chatgpt => {}
    }
    let outcome = store
        .logout(args.forget, true, &cancel)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(warning) = outcome.revocation_warning.as_deref() {
        write_line(stderr, &format!("warning: {warning}\n")).await?;
    }
    let summary = if outcome.forgot_registration {
        "Signed out of ChatGPT and removed stored client registration metadata.\n"
    } else if outcome.had_session {
        "Signed out of ChatGPT (local session cleared; registration metadata retained for fast re-sign-in).\n"
    } else {
        "ChatGPT session is already signed out.\n"
    };
    write_line(stdout, summary).await
}

fn format_expiry(expires_at_unix_secs: u64, is_expired: bool) -> String {
    if is_expired {
        return format!("expired (unix {expires_at_unix_secs})");
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let remaining = expires_at_unix_secs.saturating_sub(now);
    let mins = remaining / 60;
    format!("in ~{mins}m (unix {expires_at_unix_secs})")
}

async fn recv_optional_notice(rx: &mut Option<mpsc::Receiver<String>>) -> Option<String> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn write_line<W: AsyncWrite + Unpin>(writer: &mut W, text: &str) -> Result<(), String> {
    writer
        .write_all(text.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    writer.flush().await.map_err(|error| error.to_string())
}
