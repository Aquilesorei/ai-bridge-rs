//! # ai-bridge
//!
//! One async API over several AI back ends: ChatGPT (OAuth subscription), the OpenAI API,
//! Claude Code CLI, Codex CLI, Ollama, Gemini and OpenRouter. Each is a Cargo feature.
//!
//! ```no_run
//! # #[cfg(feature = "ollama")]
//! # async fn demo() -> ai_bridge::Result<()> {
//! use ai_bridge::{Client, ProviderId, Request, providers::ollama::{Ollama, OllamaSettings}};
//!
//! let client = Client::builder().provider(Ollama::new(OllamaSettings::default())?).build();
//! let reply = client.generate(ProviderId::Ollama, &Request::new("Say hi").model("llama3")).await?;
//! println!("{}", reply.text);
//! # Ok(()) }
//! ```
//!
//! Design rules: the caller names the provider; unsupported options are errors, never
//! silently dropped ([`Capabilities`]); structured answers are validated locally
//! ([`schema::validate`]); nothing is retried or re-routed unless explicitly enabled
//! ([`RetryPolicy`], [`Fallback`]); no prompt, response or credential is ever logged.

pub mod capabilities;
pub mod client;
pub mod config;
pub mod credentials;
pub mod error;
pub mod provider;
pub mod providers;
pub mod retry;
pub mod schema;
pub mod streaming;

#[cfg(feature = "http")]
pub(crate) mod http;

pub use capabilities::{Billing, Capabilities, Support};
pub use client::{Client, ClientBuilder, Fallback};
pub use config::{Config, Limits, Timeouts};
pub use credentials::{CredentialStore, FileStore, KeyPool, MemoryStore, SecretString};
pub use error::{Error, Result};
pub use provider::{
    Availability, FinishReason, Message, ModelInfo, Provider, ProviderId, ReasoningEffort, Request,
    Response, Role, Usage,
};
pub use retry::RetryPolicy;
pub use tokio_util::sync::CancellationToken;
