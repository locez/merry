//! OpenAI-compatible provider adapter for Merry.

mod chat_completions;
mod config;
mod error;
mod files;
mod image;
mod models;
mod parse;
mod provider;
mod render;
#[cfg(feature = "chatgpt-siwc-oauth")]
pub mod siwc;
mod siwc_error;
mod tool_arguments;
mod wire;

pub use config::{OpenAiAuth, OpenAiProtocol, OpenAiProviderConfig, OpenAiServiceTier};
pub use error::OpenAiProviderError;
pub use provider::OpenAiProvider;

#[cfg(test)]
mod tests;
