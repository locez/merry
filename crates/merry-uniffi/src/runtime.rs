//! Shared process-wide Tokio runtime owned by `merry-uniffi`.

use std::sync::OnceLock;
use tokio::runtime::{Builder, EnterGuard, Runtime};

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Returns the shared multi-threaded Tokio runtime used by UniFFI entrypoints.
pub(crate) fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .enable_all()
            .thread_name("merry-uniffi")
            .build()
            .expect("merry-uniffi Tokio runtime should initialize")
    })
}

/// Enters the shared Tokio runtime context so synchronous constructors can
/// spawn tasks without requiring callers to manage an executor.
pub(crate) fn enter() -> EnterGuard<'static> {
    runtime().enter()
}
