//! Process-spawning abstraction for session-scoped headless Chrome/Chromium.
//!
//! Routing browser launches through [`ProcessRunnerBrowserLauncher`] ensures
//! headless Chromium obeys the host's configured [`ProcessRunner`] /
//! [`BackgroundProcessControl`] boundary (including disabled or callback-driven
//! host runners) instead of bypassing it with raw OS process spawns.

use merry_runtime::{
    BackgroundProcessControl, BackgroundProcessId, BackgroundProcessState, BackgroundReadQuery,
    BackgroundReadRange, BackgroundReadStream, ProcessActionIntent, ProcessEnvPolicy,
    ProcessExitStatus, ProcessRunner, ProcessRunnerContext,
};
use std::{
    fmt, future::Future, path::PathBuf, pin::Pin, process::Stdio, sync::Arc, time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStderr, Command},
};
use tokio_util::sync::CancellationToken;

const BROWSER_STDOUT_LIMIT_BYTES: usize = 16 * 1024;
const BROWSER_STDERR_LIMIT_BYTES: usize = 64 * 1024;
const DEVTOOLS_READ_WINDOW_BYTES: usize = 64 * 1024;
const DEVTOOLS_LINE_BUFFER_LIMIT_BYTES: usize = 64 * 1024;
const MAX_RECENT_STDERR_LINES: usize = 20;

/// Validated launch specification for a headless Chrome/Chromium child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserLaunchSpec {
    /// Path to the discovered or configured Chrome/Chromium executable.
    pub executable: PathBuf,
    /// Ordered command-line arguments passed to the browser executable.
    pub args: Vec<String>,
    /// Ephemeral isolated `--user-data-dir` profile directory owned by the session.
    pub profile_dir: Option<PathBuf>,
}

/// Boxed async future used across object-safe browser launcher boundaries.
pub type BrowserLauncherFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Owned handle to a running headless browser child process.
pub trait BrowserProcessHandle: Send {
    /// Waits up to `timeout` for Chrome to print its DevTools `ws://` URL on stderr.
    fn wait_for_devtools_ws_url(
        &mut self,
        timeout: Duration,
    ) -> BrowserLauncherFuture<'_, Result<String, String>>;

    /// Terminates the running browser process cleanly.
    fn shutdown(&mut self) -> BrowserLauncherFuture<'_, ()>;
}

/// Process-spawning boundary consumed by [`super::BrowserSessionManager`].
pub trait BrowserProcessLauncher: fmt::Debug + Send + Sync {
    /// Launches a headless browser process for `spec`.
    fn launch(
        &self,
        spec: BrowserLaunchSpec,
    ) -> BrowserLauncherFuture<'_, Result<Box<dyn BrowserProcessHandle>, String>>;
}

/// [`BrowserProcessLauncher`] backed by Merry's runtime [`ProcessRunner`] and
/// [`BackgroundProcessControl`] contract.
pub struct ProcessRunnerBrowserLauncher {
    runner: Arc<dyn ProcessRunner>,
}

impl fmt::Debug for ProcessRunnerBrowserLauncher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessRunnerBrowserLauncher")
            .finish_non_exhaustive()
    }
}

impl ProcessRunnerBrowserLauncher {
    /// Wraps a Merry [`ProcessRunner`] so headless browser launches obey the
    /// configured host process boundary.
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>) -> Self {
        Self { runner }
    }
}

impl BrowserProcessLauncher for ProcessRunnerBrowserLauncher {
    fn launch(
        &self,
        spec: BrowserLaunchSpec,
    ) -> BrowserLauncherFuture<'_, Result<Box<dyn BrowserProcessHandle>, String>> {
        Box::pin(async move {
            let executable = spec.executable.to_str().ok_or_else(|| {
                format!(
                    "Chrome/Chromium executable path is not valid UTF-8: {}",
                    spec.executable.display()
                )
            })?;
            let mut argv = Vec::with_capacity(spec.args.len() + 1);
            argv.push(executable.to_owned());
            argv.extend(spec.args);

            let intent = ProcessActionIntent::new(
                argv,
                None,
                ProcessEnvPolicy::Empty,
                None,
                BROWSER_STDOUT_LIMIT_BYTES,
                BROWSER_STDERR_LIMIT_BYTES,
            )
            .map_err(|error| format!("invalid browser launch arguments: {error}"))?
            .with_background(true)
            .with_display_name(Some("headless-browser".to_owned()));

            let output = self
                .runner
                .run(intent, ProcessRunnerContext::default())
                .await
                .map_err(|error| {
                    format!("failed spawning Chrome/Chromium through process backend: {error}")
                })?;

            let initial_stderr_head = output.stderr_text().to_owned();
            let initial_stderr_tail = output.stderr_tail_text().map(str::to_owned);
            let initial_stderr_offset = output.stderr_total_bytes();
            if output.status() != ProcessExitStatus::Running {
                let diagnostic_source = initial_stderr_tail
                    .as_deref()
                    .filter(|tail| !tail.trim().is_empty())
                    .unwrap_or(&initial_stderr_head);
                return Err(format!(
                    "Chrome/Chromium did not stay running ({:?}): {}",
                    output.status(),
                    summarize_stderr_lines(diagnostic_source)
                ));
            }
            let Some(bg_id) = output.background_process_id().cloned() else {
                return Err(
                    "configured process backend did not return a background process id for Chrome/Chromium"
                        .to_owned(),
                );
            };
            let Some(control) = self.runner.background_control() else {
                return Err(
                    "configured process backend does not expose background process control for Chrome/Chromium"
                        .to_owned(),
                );
            };

            Ok(Box::new(ProcessRunnerBrowserHandle {
                bg_id,
                control,
                initial_stderr_head,
                initial_stderr_tail,
                initial_stderr_offset,
                stopped: false,
            }) as Box<dyn BrowserProcessHandle>)
        })
    }
}

struct ProcessRunnerBrowserHandle {
    bg_id: BackgroundProcessId,
    control: Arc<dyn BackgroundProcessControl>,
    initial_stderr_head: String,
    initial_stderr_tail: Option<String>,
    initial_stderr_offset: u64,
    stopped: bool,
}

impl ProcessRunnerBrowserHandle {
    fn stop_now(&mut self) {
        if !self.stopped {
            self.stopped = true;
            let _ = self.control.stop(&self.bg_id);
        }
    }

    async fn stop_async(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let control = Arc::clone(&self.control);
        let bg_id = self.bg_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = control.stop(&bg_id);
        })
        .await;
    }
}

impl Drop for ProcessRunnerBrowserHandle {
    fn drop(&mut self) {
        self.stop_now();
    }
}

impl BrowserProcessHandle for ProcessRunnerBrowserHandle {
    fn wait_for_devtools_ws_url(
        &mut self,
        timeout: Duration,
    ) -> BrowserLauncherFuture<'_, Result<String, String>> {
        Box::pin(async move {
            if let Some(url) = extract_complete_line_devtools_ws_url(&self.initial_stderr_head) {
                return Ok(url);
            }
            let seed_text = match self.initial_stderr_tail.as_deref() {
                Some(tail) => {
                    if let Some(url) = extract_complete_line_devtools_ws_url(tail) {
                        return Ok(url);
                    }
                    tail
                }
                None => &self.initial_stderr_head,
            };

            let mut recent_lines = Vec::new();
            let mut line_buf = seed_line_buffer(seed_text, &mut recent_lines);
            let mut stderr_offset = self.initial_stderr_offset;
            let deadline = tokio::time::Instant::now() + timeout;

            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let query = BackgroundReadQuery {
                    stream: BackgroundReadStream::Stderr,
                    range: BackgroundReadRange::FromOffsets {
                        stdout_offset: 0,
                        stderr_offset,
                        prefer_tail_on_overflow: false,
                    },
                    max_bytes: DEVTOOLS_READ_WINDOW_BYTES,
                    wait_timeout: remaining,
                    wait_for_exit: false,
                    coalesce_window: Duration::ZERO,
                };
                match self
                    .control
                    .read_window(&self.bg_id, query, CancellationToken::new())
                    .await
                {
                    Ok(result) => {
                        let window = result.stderr;
                        if window.skipped_bytes > 0 {
                            line_buf.clear();
                        }
                        if !window.text.is_empty() {
                            line_buf.push_str(&window.text);
                            if let Some(url) =
                                drain_complete_lines(&mut line_buf, &mut recent_lines)
                            {
                                return Ok(url);
                            }
                            clamp_trailing_bytes(&mut line_buf, DEVTOOLS_LINE_BUFFER_LIMIT_BYTES);
                        }
                        let advanced = window.next_offset > stderr_offset;
                        stderr_offset = window.next_offset;

                        let has_more_buffered = window.next_offset < window.total_bytes
                            && (advanced || !window.text.is_empty());
                        let exited = !matches!(
                            result.summary.state(),
                            BackgroundProcessState::Running { .. }
                        );
                        if (exited || window.eof) && !has_more_buffered {
                            if !line_buf.is_empty() {
                                if let Some(url) = extract_devtools_ws_url(&line_buf) {
                                    return Ok(url);
                                }
                                record_recent_lines(&mut recent_lines, &line_buf);
                            }
                            if exited {
                                self.stopped = true;
                            } else {
                                self.stop_async().await;
                            }
                            return Err(format!(
                                "Chrome exited without reporting DevTools WebSocket URL: {}",
                                recent_lines.join(" | ")
                            ));
                        }
                    }
                    Err(error) => {
                        self.stopped = true;
                        return Err(format!(
                            "Chrome background process disappeared before reporting DevTools URL: {}",
                            error.message()
                        ));
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    self.stop_async().await;
                    return Err("timed out waiting for Chrome DevTools listening port".to_owned());
                }
            }
        })
    }

    fn shutdown(&mut self) -> BrowserLauncherFuture<'_, ()> {
        Box::pin(async move {
            self.stop_async().await;
        })
    }
}

/// Default direct OS [`BrowserProcessLauncher`] used when no [`ProcessRunner`]
/// was injected into [`super::BrowserConfig`].
#[derive(Debug, Default)]
pub(super) struct LocalBrowserProcessLauncher;

impl BrowserProcessLauncher for LocalBrowserProcessLauncher {
    fn launch(
        &self,
        spec: BrowserLaunchSpec,
    ) -> BrowserLauncherFuture<'_, Result<Box<dyn BrowserProcessHandle>, String>> {
        Box::pin(async move {
            let mut cmd = Command::new(&spec.executable);
            cmd.args(&spec.args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            let child = cmd.spawn().map_err(|error| {
                format!(
                    "failed spawning Chrome/Chromium ({}): {error}",
                    spec.executable.display()
                )
            })?;
            child_browser_process_handle(child)
        })
    }
}

/// Wraps an already-spawned headless browser [`Child`] whose stderr is piped
/// into a [`BrowserProcessHandle`] owned exclusively by [`super::BrowserSessionManager`].
pub fn child_browser_process_handle(
    mut child: Child,
) -> Result<Box<dyn BrowserProcessHandle>, String> {
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Chrome/Chromium stderr pipe unavailable".to_owned())?;

    Ok(Box::new(LocalBrowserProcessHandle {
        child,
        stderr: Some(stderr),
    }) as Box<dyn BrowserProcessHandle>)
}

struct LocalBrowserProcessHandle {
    child: Child,
    stderr: Option<ChildStderr>,
}

impl Drop for LocalBrowserProcessHandle {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl BrowserProcessHandle for LocalBrowserProcessHandle {
    fn wait_for_devtools_ws_url(
        &mut self,
        timeout: Duration,
    ) -> BrowserLauncherFuture<'_, Result<String, String>> {
        Box::pin(async move {
            let Some(stderr) = self.stderr.take() else {
                return Err("Chrome/Chromium stderr pipe already consumed".to_owned());
            };
            let result = read_devtools_ws_url_from_pipe(stderr, timeout).await;
            if result.is_err() {
                let _ = self.child.start_kill();
            }
            result
        })
    }

    fn shutdown(&mut self) -> BrowserLauncherFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        })
    }
}

async fn read_devtools_ws_url_from_pipe(
    stderr: ChildStderr,
    timeout: Duration,
) -> Result<String, String> {
    let mut lines = BufReader::new(stderr).lines();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut recent_lines = Vec::new();
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                if let Some(url) = extract_devtools_ws_url(&line) {
                    return Ok(url);
                }
                if recent_lines.len() < 20 {
                    recent_lines.push(line);
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Err(format!("error reading Chrome stderr: {error}")),
            Err(_) => {
                return Err("timed out waiting for Chrome DevTools listening port".to_owned());
            }
        }
    }
    Err(format!(
        "Chrome exited without reporting DevTools WebSocket URL: {}",
        recent_lines.join(" | ")
    ))
}

fn extract_complete_line_devtools_ws_url(text: &str) -> Option<String> {
    let last_newline = text.rfind('\n')?;
    extract_devtools_ws_url(&text[..last_newline])
}

fn extract_devtools_ws_url(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(pos) = line.find("ws://") {
            let ws_part = line[pos..].trim();
            if !ws_part.is_empty() {
                return Some(ws_part.to_owned());
            }
        }
    }
    None
}

fn seed_line_buffer(text: &str, recent_lines: &mut Vec<String>) -> String {
    let remainder = match text.rfind('\n') {
        Some(last_nl) => {
            record_recent_lines(recent_lines, &text[..last_nl]);
            &text[last_nl + 1..]
        }
        None => text,
    };
    let mut buf = remainder.to_owned();
    clamp_trailing_bytes(&mut buf, DEVTOOLS_LINE_BUFFER_LIMIT_BYTES);
    buf
}

fn drain_complete_lines(line_buf: &mut String, recent_lines: &mut Vec<String>) -> Option<String> {
    let last_nl = line_buf.rfind('\n')?;
    let complete = &line_buf[..last_nl];
    if let Some(url) = extract_devtools_ws_url(complete) {
        return Some(url);
    }
    record_recent_lines(recent_lines, complete);
    line_buf.drain(..=last_nl);
    None
}

fn clamp_trailing_bytes(buf: &mut String, limit: usize) {
    if buf.len() <= limit {
        return;
    }
    let mut cut = buf.len() - limit;
    while cut < buf.len() && !buf.is_char_boundary(cut) {
        cut += 1;
    }
    buf.drain(..cut);
}

fn record_recent_lines(recent_lines: &mut Vec<String>, text: &str) {
    for line in text.lines() {
        if recent_lines.len() >= MAX_RECENT_STDERR_LINES {
            break;
        }
        recent_lines.push(line.to_owned());
    }
}

fn summarize_stderr_lines(text: &str) -> String {
    text.lines()
        .take(MAX_RECENT_STDERR_LINES)
        .collect::<Vec<_>>()
        .join(" | ")
}

#[cfg(test)]
#[path = "launcher_tests.rs"]
mod tests;
