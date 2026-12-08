//! Provider-extensible `merry auth {login,status,logout}` CLI commands.

use crate::cli_exit::CliExit;

#[cfg(all(test, feature = "chatgpt-siwc"))]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum AuthProvider {
    /// Sign in with ChatGPT (OpenAI plan usage)
    Chatgpt,
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) command: AuthCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub(crate) enum AuthCommand {
    /// Sign in to an OAuth provider and configure it for Merry
    Login(LoginArgs),
    /// Show sign-in status for supported OAuth providers
    Status(StatusArgs),
    /// Sign out of an OAuth provider and clear local session tokens
    Logout(LogoutArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct LoginArgs {
    #[arg(value_enum, help = "OAuth provider to sign in to")]
    pub(crate) provider: AuthProvider,
    #[arg(
        long,
        help = "Re-authenticate the existing account with explicit consent"
    )]
    pub(crate) reauth: bool,
    #[arg(
        long,
        help = "Do not launch a local browser; print the URL and accept a pasted callback URL"
    )]
    pub(crate) no_browser: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct StatusArgs {
    #[arg(value_enum, help = "Optional OAuth provider filter")]
    pub(crate) provider: Option<AuthProvider>,
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct LogoutArgs {
    #[arg(value_enum, help = "OAuth provider to sign out of")]
    pub(crate) provider: AuthProvider,
    #[arg(long, help = "Also remove stored client registration metadata")]
    pub(crate) forget: bool,
}

pub(crate) fn run_cli(args: &Args) -> CliExit {
    #[cfg(feature = "chatgpt-siwc")]
    {
        enabled::run_cli(args)
    }
    #[cfg(not(feature = "chatgpt-siwc"))]
    {
        let _ = args;
        CliExit::Unexpected(
            "`merry auth` requires building Merry with the `chatgpt-siwc` feature".to_owned(),
        )
    }
}

pub(crate) async fn run_cli_async(args: &Args) -> CliExit {
    #[cfg(feature = "chatgpt-siwc")]
    {
        enabled::run_cli_async(args).await
    }
    #[cfg(not(feature = "chatgpt-siwc"))]
    {
        let _ = args;
        CliExit::Unexpected(
            "`merry auth` requires building Merry with the `chatgpt-siwc` feature".to_owned(),
        )
    }
}

#[cfg(feature = "chatgpt-siwc")]
mod enabled {
    use super::{Args, AuthCommand, LoginArgs, LogoutArgs};
    use crate::cli_exit::CliExit;
    use merry_app::{
        browser::{is_headless_or_ssh, open_browser_url},
        chatgpt_siwc::{
            ChatGptSiwcLoginOptions, ChatGptSiwcLoginSession, ChatGptSiwcStore,
            DEFAULT_SIWC_LOGIN_TIMEOUT, SiwcAuthState, SiwcStorePaths, parse_manual_callback_url,
        },
        config::XdgPaths,
    };
    use std::{
        sync::Arc,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };
    use tokio::{
        io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
        sync::oneshot,
    };
    use tokio_util::sync::CancellationToken;

    pub(crate) struct AuthCommandContext {
        pub(crate) xdg_paths: XdgPaths,
        pub(crate) store: Arc<ChatGptSiwcStore>,
        pub(crate) force_headless: bool,
        pub(crate) login_timeout: Duration,
        pub(crate) api_base_url: Option<String>,
    }

    pub(super) fn run_cli(args: &Args) -> CliExit {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                return CliExit::Unexpected(format!("failed to start async runtime: {err}"));
            }
        };
        let exit = runtime.block_on(run_cli_async(args));
        // Avoid hanging on a blocked stdin read(0) in Tokio's blocking pool.
        runtime.shutdown_background();
        exit
    }

    pub(super) async fn run_cli_async(args: &Args) -> CliExit {
        let xdg_paths = match XdgPaths::from_env() {
            Ok(paths) => paths,
            Err(err) => return CliExit::Unexpected(err.to_string()),
        };
        let store = match ChatGptSiwcStore::new(SiwcStorePaths::from_xdg_paths(&xdg_paths)) {
            Ok(store) => Arc::new(store),
            Err(err) => return CliExit::Unexpected(err.to_string()),
        };
        let ctx = AuthCommandContext {
            xdg_paths,
            store,
            force_headless: is_headless_or_ssh(),
            login_timeout: DEFAULT_SIWC_LOGIN_TIMEOUT,
            api_base_url: None,
        };
        let cancel = CancellationToken::new();
        let ctrl_c_token = cancel.clone();
        let ctrl_c = tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                ctrl_c_token.cancel();
            }
        });
        let mut stdin = BufReader::new(tokio::io::stdin());
        let mut stdout = tokio::io::stdout();
        let mut stderr = tokio::io::stderr();
        let exit =
            execute_auth_command(args, &ctx, &mut stdin, &mut stdout, &mut stderr, cancel).await;
        ctrl_c.abort();
        let _ = ctrl_c.await;
        exit
    }

    pub(crate) async fn execute_auth_command<R, WOut, WErr>(
        args: &Args,
        ctx: &AuthCommandContext,
        stdin: &mut R,
        stdout: &mut WOut,
        stderr: &mut WErr,
        cancel: CancellationToken,
    ) -> CliExit
    where
        R: AsyncBufRead + Unpin,
        WOut: AsyncWrite + Unpin,
        WErr: AsyncWrite + Unpin,
    {
        match &args.command {
            AuthCommand::Login(login) => run_login(login, ctx, stdin, stdout, stderr, cancel).await,
            AuthCommand::Status(_) => run_status(ctx, stdout).await,
            AuthCommand::Logout(logout) => run_logout(logout, ctx, stdout, stderr, cancel).await,
        }
    }

    async fn run_login<R, WOut, WErr>(
        args: &LoginArgs,
        ctx: &AuthCommandContext,
        stdin: &mut R,
        stdout: &mut WOut,
        stderr: &mut WErr,
        cancel: CancellationToken,
    ) -> CliExit
    where
        R: AsyncBufRead + Unpin,
        WOut: AsyncWrite + Unpin,
        WErr: AsyncWrite + Unpin,
    {
        let opts = ChatGptSiwcLoginOptions {
            reauth: args.reauth,
            timeout: ctx.login_timeout,
            api_base_url: ctx.api_base_url.clone(),
            ..Default::default()
        };
        let session = match ChatGptSiwcLoginSession::start(
            Arc::clone(&ctx.store),
            ctx.xdg_paths.clone(),
            opts,
            &cancel,
        )
        .await
        {
            Ok(session) => session,
            Err(err) if err.is_cancelled() => return CliExit::Failure,
            Err(err) => return CliExit::Unexpected(err.to_string()),
        };

        let auth_url = session.authorize_url().to_owned();
        let redirect_uri = session.redirect_uri().to_owned();
        let port = session.port();
        let manual_mode = args.no_browser || ctx.force_headless;

        if write_line(
            stderr,
            &format!("Open this URL to sign in with ChatGPT:\n  {auth_url}"),
        )
        .await
        .is_err()
        {
            return CliExit::Unexpected("failed to write to stderr".to_owned());
        }
        if manual_mode {
            let msg = format!(
                "\nRemote/headless mode: forward port {port} (`ssh -L {port}:127.0.0.1:{port} <host>`) or paste the full {redirect_uri}?... callback URL below (Ctrl+C to cancel):"
            );
            let _ = write_line(stderr, &msg).await;
        } else {
            match open_browser_url(&auth_url).await {
                Ok(()) => {
                    let _ = write_line(stderr, "Waiting for ChatGPT sign-in callback in your browser (Ctrl+C to cancel)...").await;
                }
                Err(err) => {
                    let _ = write_line(stderr, &format!("Could not open browser automatically ({err}); open the URL above manually.")).await;
                }
            }
        }

        let (tx, rx) = oneshot::channel();
        let mut manual_tx = manual_mode.then_some(tx);
        let mut stdin_eof = !manual_mode;
        let mut line = String::new();
        let complete_fut = session.complete(manual_mode.then_some(rx), cancel.clone());
        tokio::pin!(complete_fut);

        let outcome = loop {
            tokio::select! {
                res = &mut complete_fut => break res,
                read = stdin.read_line(&mut line), if !stdin_eof && manual_tx.is_some() => {
                    match read {
                        Ok(0) | Err(_) => { stdin_eof = true; }
                        Ok(_) => {
                            let pasted = line.trim().to_owned();
                            line.clear();
                            if pasted.is_empty() { continue; }
                            match parse_manual_callback_url(&pasted, &redirect_uri) {
                                Ok(params) => {
                                    if let Some(sender) = manual_tx.take() {
                                        let _ = sender.send(params);
                                    }
                                    stdin_eof = true;
                                }
                                Err(err) => {
                                    let _ = write_line(
                                        stderr,
                                        &format!("Invalid callback URL ({err}). Paste the full {redirect_uri}?... URL:"),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }
            }
        };

        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(err) if err.is_cancelled() => return CliExit::Failure,
            Err(err) => return CliExit::Unexpected(err.to_string()),
        };

        for warning in &outcome.warnings {
            let _ = write_line(stderr, &format!("warning: {warning}")).await;
        }
        let sub = short_id(&outcome.subject);
        let account = outcome.email.as_deref().unwrap_or(&sub);
        let model = outcome
            .default_model
            .as_ref()
            .map_or("(run /providers to choose)", |m| m.as_str());
        let summary = format!(
            "Signed in to ChatGPT.\n  Account:       {account}\n  Client ID:     {}\n  Provider:      {} (type = \"chatgpt-plan\")\n  Default model: {model}\n  Next steps:    run `merry` or `merry run \"...\"`",
            short_id(&outcome.client_id),
            outcome.provider_alias,
        );
        match write_line(stdout, &summary).await {
            Ok(()) => CliExit::Success,
            Err(err) => CliExit::Unexpected(err.to_string()),
        }
    }

    async fn run_status<WOut: AsyncWrite + Unpin>(
        ctx: &AuthCommandContext,
        stdout: &mut WOut,
    ) -> CliExit {
        let status = match ctx.store.status().await {
            Ok(status) => status,
            Err(err) => return CliExit::Unexpected(err.to_string()),
        };
        let label = match status.state {
            SiwcAuthState::SignedIn => "Signed in",
            SiwcAuthState::ReauthRequired => "Re-authentication required",
            SiwcAuthState::SignedOut => "Signed out",
        };
        let mut lines = vec!["Provider: chatgpt".to_owned(), format!("Status:   {label}")];
        if let Some(email) = &status.email {
            lines.push(format!("Account:  {email}"));
        }
        if let Some(sub) = &status.subject {
            lines.push(format!("Subject:  {}", short_id(sub)));
        }
        if let Some(cid) = &status.client_id {
            lines.push(format!("Client:   {}", short_id(cid)));
        }
        if let Some(exp) = status.expires_at_unix_secs {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let exp_text = if exp > now {
                format!("in ~{}m (unix {exp})", (exp - now).div_ceil(60))
            } else {
                format!("expired (unix {exp})")
            };
            lines.push(format!("Token:    {exp_text}"));
        }
        match write_line(stdout, &lines.join("\n")).await {
            Ok(()) => CliExit::Success,
            Err(err) => CliExit::Unexpected(err.to_string()),
        }
    }

    async fn run_logout<WOut: AsyncWrite + Unpin, WErr: AsyncWrite + Unpin>(
        args: &LogoutArgs,
        ctx: &AuthCommandContext,
        stdout: &mut WOut,
        stderr: &mut WErr,
        cancel: CancellationToken,
    ) -> CliExit {
        let outcome = match ctx.store.logout(args.forget, true, &cancel).await {
            Ok(outcome) => outcome,
            Err(err) if err.is_cancelled() => return CliExit::Failure,
            Err(err) => return CliExit::Unexpected(err.to_string()),
        };
        if let Some(warning) = outcome.revocation_warning {
            let _ = write_line(stderr, &format!("warning: {warning}")).await;
        }
        let msg = if outcome.removed_registration {
            "Signed out of ChatGPT and removed stored client registration."
        } else if outcome.had_session {
            "Signed out of ChatGPT (client registration retained for fast re-sign-in; pass --forget to remove it)."
        } else {
            "ChatGPT is already signed out."
        };
        match write_line(stdout, msg).await {
            Ok(()) => CliExit::Success,
            Err(err) => CliExit::Unexpected(err.to_string()),
        }
    }

    fn short_id(raw: &str) -> String {
        let prefix: String = raw.chars().take(12).collect();
        if raw.chars().count() > 12 {
            format!("{prefix}...")
        } else {
            prefix
        }
    }

    async fn write_line<W: AsyncWrite + Unpin>(w: &mut W, text: &str) -> std::io::Result<()> {
        w.write_all(text.as_bytes()).await?;
        w.write_all(b"\n").await?;
        w.flush().await
    }
}

#[cfg(all(test, not(feature = "chatgpt-siwc")))]
mod disabled_tests {
    use super::*;

    #[tokio::test]
    async fn auth_commands_fail_closed_when_chatgpt_siwc_feature_is_disabled() {
        for command in [
            AuthCommand::Login(LoginArgs {
                provider: AuthProvider::Chatgpt,
                reauth: false,
                no_browser: true,
            }),
            AuthCommand::Status(StatusArgs { provider: None }),
            AuthCommand::Logout(LogoutArgs {
                provider: AuthProvider::Chatgpt,
                forget: false,
            }),
        ] {
            let args = Args { command };
            for exit in [run_cli(&args), run_cli_async(&args).await] {
                assert!(matches!(exit, CliExit::Unexpected(msg) if msg.contains("chatgpt-siwc")));
            }
        }
    }
}
