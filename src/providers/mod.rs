//! Provider implementations, one Cargo feature each.

#[cfg(any(feature = "claude", feature = "codex"))]
pub(crate) mod cli;
#[cfg(feature = "openai-compat")]
pub(crate) mod openai_compat;

#[cfg(feature = "chatgpt")]
pub mod chatgpt;
#[cfg(feature = "claude")]
pub mod claude;
#[cfg(feature = "codex")]
pub mod codex;
#[cfg(feature = "gemini")]
pub mod gemini;
#[cfg(feature = "ollama")]
pub mod ollama;
#[cfg(feature = "openai")]
pub mod openai;
#[cfg(feature = "openrouter")]
pub mod openrouter;

#[cfg(all(test, feature = "http"))]
mod http_tests;
