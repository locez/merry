//! Native CDP browser automation and inspection tools (`browser_tab` & `browser_network`).

mod admission;
mod cdp;
mod launcher;
mod network_tool;
mod session;
mod tab_tool;
mod ws;

pub use launcher::{
    BrowserLaunchSpec, BrowserLauncherFuture, BrowserProcessHandle, BrowserProcessLauncher,
    ProcessRunnerBrowserLauncher, child_browser_process_handle,
};
pub use network_tool::{BROWSER_NETWORK_TOOL, BrowserNetworkTool};
pub use session::{BrowserConfig, BrowserSessionManager};
pub use tab_tool::{BROWSER_TAB_TOOL, BrowserTabTool};

#[cfg(test)]
mod fence_tests;
#[cfg(test)]
mod private_network_tests;
#[cfg(test)]
mod tests;
