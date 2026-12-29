//! Integration tests for `merry-uniffi` compiled inside the crate test binary
//! so `Cargo.toml` does not need an `rlib` crate-type (which would otherwise
//! cause Cargo to disable `lto = "fat"` for `release-ffi` static libraries).

mod disabled_features;
#[cfg(feature = "openai-compatible")]
mod headless_sdk;
#[cfg(feature = "openai-compatible")]
mod media_and_gemini;
#[cfg(feature = "openai-compatible")]
mod session_concurrency;
#[cfg(feature = "tui")]
mod tui_session;
