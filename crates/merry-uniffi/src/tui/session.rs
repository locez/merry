//! UniFFI handle for driving Merry's interactive TUI over a virtual byte-stream terminal.

use crate::{
    auth::HostBearerTokenProvider,
    error::{self, MerryFfiError},
    runtime,
    tui::{
        config::{TuiSessionConfig, VirtualTerminalOptions},
        process::HostProcessRunner,
    },
};
use merry_tui::{TuiSession, VirtualInputError, VirtualOutputSink, VirtualTerminalHandle};
use std::sync::Arc;
use tokio::{sync::watch, task::JoinHandle};

/// Foreign callback interface receiving flushed ANSI/VT output chunks from the TUI.
///
/// Invoked synchronously on `Write::flush`; implementations must stay
/// non-blocking (for example feeding a VT parser or lock-free ring buffer).
#[uniffi::export(with_foreign)]
pub trait TuiOutputSink: Send + Sync {
    /// Receives one non-empty flushed ANSI/VT byte chunk (including OSC 52 and OSC 7501).
    fn on_output(&self, bytes: Vec<u8>);
}

/// Running interactive TUI session attached to a virtual terminal transport.
///
/// Splits the lock-free [`VirtualTerminalHandle`] from an owned watcher task
/// publishing the terminal exit result onto a [`watch`] channel. Control calls
/// (`send_input`, `resize`, `shutdown`, `is_shutdown`) never contend with
/// `wait()`, and cancelling any caller's `wait()` future never drops the
/// underlying [`TuiSession`] or skips teardown.
#[derive(uniffi::Object)]
pub struct MerryTuiSession {
    handle: VirtualTerminalHandle,
    exit_rx: watch::Receiver<Option<Result<(), MerryFfiError>>>,
    // Retained so the watcher task has a clear owner; `Drop` triggers
    // cooperative shutdown via `self.handle.shutdown()` instead of aborting
    // so OSC 7501 `state=clear` and alt-screen exit flush cleanly.
    _watcher: JoinHandle<()>,
}

#[uniffi::export(async_runtime = "tokio")]
impl MerryTuiSession {
    /// Validates `config`, enters a virtual terminal, and spawns the interactive TUI task.
    #[uniffi::constructor]
    pub fn spawn(
        config: TuiSessionConfig,
        terminal: VirtualTerminalOptions,
        output_sink: Arc<dyn TuiOutputSink>,
        process_runner: Option<Arc<dyn HostProcessRunner>>,
        token_provider: Option<Arc<dyn HostBearerTokenProvider>>,
    ) -> Result<Arc<Self>, MerryFfiError> {
        let tui_config = config.to_merry(process_runner, token_provider)?;
        let terminal_config = terminal.to_merry()?;
        let sink = VirtualOutputSink::from_callback(move |bytes| {
            output_sink.on_output(bytes);
        });
        let _guard = runtime::enter();
        let session = TuiSession::spawn_virtual(tui_config, terminal_config, sink)
            .map_err(|err| error::runtime_error("tui.spawn", err.to_string()))?;
        let handle = session.handle().clone();
        let (exit_tx, exit_rx) = watch::channel(None);
        let watcher = tokio::spawn(async move {
            let outcome = session
                .wait()
                .await
                .map_err(|err| error::runtime_error("tui.exit", err.to_string()));
            let _ = exit_tx.send(Some(outcome));
        });
        Ok(Arc::new(Self {
            handle,
            exit_rx,
            _watcher: watcher,
        }))
    }

    /// Feeds raw VT/ANSI keyboard, mouse, or paste bytes into the TUI without blocking.
    pub fn send_input(&self, bytes: Vec<u8>) -> Result<(), MerryFfiError> {
        self.handle.send_input(bytes).map_err(|err| match err {
            VirtualInputError::Closed => MerryFfiError::TerminalClosed,
            VirtualInputError::QueueFull => MerryFfiError::TerminalQueueFull,
        })
    }

    /// Updates virtual terminal dimensions (`cols`, `rows`) and delivers a resize event.
    pub fn resize(&self, cols: u16, rows: u16) {
        self.handle.resize(cols, rows);
    }

    /// Requests graceful shutdown without blocking. Idempotent and safe from UI threads.
    pub fn shutdown(&self) {
        self.handle.shutdown();
    }

    /// Returns whether graceful shutdown has been requested.
    pub fn is_shutdown(&self) -> bool {
        self.handle.is_shutdown()
    }

    /// Awaits full TUI teardown (including OSC 7501 `state=clear` and alt-screen leave).
    ///
    /// Safe to call repeatedly, concurrently, or after cancelling an earlier
    /// `wait()` future; always observes the durable terminal exit result.
    pub async fn wait(&self) -> Result<(), MerryFfiError> {
        let mut rx = self.exit_rx.clone();
        if let Some(result) = rx.borrow().as_ref() {
            return result.clone();
        }
        match rx.wait_for(|value| value.is_some()).await {
            Ok(guard) => guard.as_ref().cloned().unwrap_or(Ok(())),
            Err(_) => Err(error::runtime_error(
                "tui.exit",
                "virtual terminal watcher exited without reporting terminal status",
            )),
        }
    }
}

impl Drop for MerryTuiSession {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}
