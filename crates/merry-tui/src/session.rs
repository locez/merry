//! Spawned virtual-terminal session handle for driving Merry's interactive TUI
//! programmatically (for example from native apps, SSH/web PTY bridges, or
//! concurrent in-process test harnesses).

use crate::{
    cli_error::{CliError, unexpected, usage_error},
    config::validate_tui_config,
    tui::{
        config::TuiConfig,
        run_with_config,
        terminal::TerminalSession,
        virtual_terminal::{
            VirtualInputError, VirtualOutputSink, VirtualTerminalConfig, VirtualTerminalHandle,
        },
    },
};
use tokio::task::JoinHandle;

/// Running interactive TUI session attached to a virtual byte-stream terminal.
///
/// Owns the background task driving [`crate::run`] and exposes non-blocking
/// methods for feeding raw VT/ANSI input bytes, notifying terminal resizes, and
/// requesting graceful shutdown. Dropping a `TuiSession` without calling
/// [`Self::wait`] still signals cooperative shutdown via its
/// [`VirtualTerminalHandle`].
pub struct TuiSession {
    handle: VirtualTerminalHandle,
    task: Option<JoinHandle<Result<(), CliError>>>,
}

impl TuiSession {
    /// Validates `config.ui()`, enters a virtual terminal with `terminal_config`
    /// and `output_sink`, and spawns [`crate::run`] on the current Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if `config.ui()` fails validation, or
    /// [`CliError::Unexpected`] if the virtual terminal fails to initialize.
    pub fn spawn_virtual(
        config: TuiConfig,
        terminal_config: VirtualTerminalConfig,
        output_sink: VirtualOutputSink,
    ) -> Result<Self, CliError> {
        validate_tui_config(config.ui()).map_err(|error| usage_error(error.to_string()))?;
        let (mut terminal, handle) =
            TerminalSession::enter_virtual(terminal_config, output_sink).map_err(unexpected)?;
        let task = tokio::spawn(async move {
            let result = run_with_config(&mut terminal, config).await;
            drop(terminal);
            result
        });
        Ok(Self {
            handle,
            task: Some(task),
        })
    }

    /// Feeds raw VT/ANSI keyboard, mouse, or paste bytes into the TUI session.
    ///
    /// # Errors
    ///
    /// Returns [`VirtualInputError::Closed`] if the session has already shut
    /// down or [`VirtualInputError::QueueFull`] if its bounded input channel is
    /// currently full.
    pub fn send_input(&self, bytes: impl Into<Vec<u8>>) -> Result<(), VirtualInputError> {
        self.handle.send_input(bytes)
    }

    /// Updates the virtual terminal viewport dimensions (`cols`, `rows`) and
    /// delivers a resize event to the TUI loop.
    pub fn resize(&self, cols: u16, rows: u16) {
        self.handle.resize(cols, rows);
    }

    /// Requests graceful shutdown without blocking the caller.
    ///
    /// Repeated calls are idempotent. Follow with [`Self::wait`] to await full
    /// teardown (including OSC 7501 `state=clear` and alt-screen exit).
    pub fn shutdown(&self) {
        self.handle.shutdown();
    }

    /// Returns a reference to the underlying [`VirtualTerminalHandle`].
    #[must_use]
    pub fn handle(&self) -> &VirtualTerminalHandle {
        &self.handle
    }

    /// Awaits completion of the background TUI task and returns its exit result.
    ///
    /// # Errors
    ///
    /// Returns an error if the TUI exited with an error or its task panicked.
    pub async fn wait(mut self) -> Result<(), CliError> {
        let Some(task) = self.task.take() else {
            return Ok(());
        };
        task.await.map_err(unexpected)?
    }
}

impl Drop for TuiSession {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}
