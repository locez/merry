//! Interactive virtual-terminal TUI bindings (`#[cfg(feature = "tui")]`).

mod config;
mod process;
mod session;

pub use config::{
    TerminalColorSupport, TuiAutoFallback, TuiLaunchMode, TuiPermissionMode, TuiProcessMode,
    TuiSessionConfig, TuiThemePreset, VirtualTerminalOptions,
};
pub use process::{
    HostProcessOutput, HostProcessOutputStream, HostProcessRequest, HostProcessRunner,
    HostProcessTerminalStatus, ProcessExecutionResponder,
};
pub use session::{MerryTuiSession, TuiOutputSink};
