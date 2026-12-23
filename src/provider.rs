//! Provider-neutral request / response types and the [`Provider`] trait.

use std::{fmt, time::Duration};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    capabilities::{Billing, Capabilities},
    error::{Error, Result},
    streaming::Sink,
};

/// Identifies a provider integration (always present, independent of Cargo features).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    ChatGpt,
    OpenAi,
    Claude,
    Codex,
    Ollama,
    Gemini,
    OpenRouter,
}

impl ProviderId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::OpenAi => "openai",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Ollama => "ollama",
            Self::Gemini => "gemini",
            Self::OpenRouter => "openrouter",
        }
    }

    /// Billing class of this provider (also in [`Capabilities::billing`]).
    pub const fn billing(self) -> Billing {
        match self {
            Self::ChatGpt | Self::Claude | Self::Codex => Billing::Subscription,
            Self::Ollama => Billing::Local,
            Self::OpenAi | Self::Gemini | Self::OpenRouter => Billing::Metered,
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
        }
    }
}

/// Reasoning effort. Providers map this to their own control; unsupported levels are errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// One generation request.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub model: Option<String>,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    /// JSON Schema the answer must satisfy. Enforced natively when possible and always
    /// validated locally.
    pub schema: Option<Value>,
    pub reasoning: Option<ReasoningEffort>,
    pub temperature: Option<f32>,
    pub max_output_tokens: Option<u32>,
    /// Overrides the client's default request timeout.
    pub timeout: Option<Duration>,
    /// Cancels the request when triggered.
    pub cancel: Option<CancellationToken>,
}

impl Request {
    /// Single user message.
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            messages: vec![Message::user(prompt)],
            ..Self::default()
        }
    }

    /// Multi-turn conversation; must end with a user message.
    pub fn conversation(messages: Vec<Message>) -> Self {
        Self {
            messages,
            ..Self::default()
        }
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }
    pub fn schema(mut self, schema: Value) -> Self {
        self.schema = Some(schema);
        self
    }
    pub fn reasoning(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning = Some(effort);
        self
    }
    pub fn temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }
    pub fn max_output_tokens(mut self, tokens: u32) -> Self {
        self.max_output_tokens = Some(tokens);
        self
    }
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
    pub fn cancel_token(mut self, token: CancellationToken) -> Self {
        self.cancel = Some(token);
        self
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let last = self
            .messages
            .last()
            .ok_or_else(|| Error::InvalidRequest("no messages".into()))?;
        if last.role != Role::User {
            return Err(Error::InvalidRequest(
                "the last message must come from the user".into(),
            ));
        }
        if let Some(t) = self.temperature
            && (!t.is_finite() || !(0.0..=2.0).contains(&t))
        {
            return Err(Error::InvalidRequest(
                "temperature must be within 0..=2".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn prompt_bytes(&self) -> usize {
        self.system.as_deref().map_or(0, str::len)
            + self.messages.iter().map(|m| m.content.len()).sum::<usize>()
    }

    /// Flatten system text and transcript into one prompt (for CLIs without chat input).
    #[cfg(any(feature = "claude", feature = "codex"))]
    pub(crate) fn flatten(&self, include_system: bool) -> String {
        let mut out = String::new();
        if include_system && let Some(system) = &self.system {
            out.push_str("Instructions:\n");
            out.push_str(system);
            out.push_str("\n\n");
        }
        if self.messages.len() == 1 {
            out.push_str(&self.messages[0].content);
            return out;
        }
        for m in &self.messages {
            out.push_str(if m.role == Role::User {
                "User:\n"
            } else {
                "Assistant:\n"
            });
            out.push_str(&m.content);
            out.push_str("\n\n");
        }
        out.push_str("Assistant:\n");
        out
    }
}

/// Token accounting, when the provider reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

impl Usage {
    #[cfg(any(feature = "http", feature = "claude"))]
    pub(crate) fn new(input: Option<u64>, output: Option<u64>, total: Option<u64>) -> Option<Self> {
        let usage = Self {
            input_tokens: input,
            output_tokens: output,
            total_tokens: total.or(input.zip(output).map(|(a, b)| a + b)),
        };
        (input.is_some() || output.is_some() || total.is_some()).then_some(usage)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    /// Output hit a token limit and may be truncated.
    Length,
    Other,
}

/// Provider answer.
#[derive(Clone, Debug)]
pub struct Response {
    pub text: String,
    pub provider: ProviderId,
    pub model: Option<String>,
    pub usage: Option<Usage>,
    pub finish: FinishReason,
    /// Providers that failed before this one answered (empty without fallback).
    pub fallbacks_tried: Vec<ProviderId>,
}

impl Response {
    /// A plain stop-finished answer (for custom [`Provider`] implementations).
    pub fn new(provider: ProviderId, text: String) -> Self {
        Self {
            text,
            provider,
            model: None,
            usage: None,
            finish: FinishReason::Stop,
            fallbacks_tried: Vec::new(),
        }
    }
}

/// Result of an availability probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Availability {
    Available { detail: Option<String> },
    Unavailable { reason: String },
}

impl Availability {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub display_name: String,
    /// Efforts the model accepts; empty when unknown or unsupported.
    pub reasoning_efforts: Vec<ReasoningEffort>,
    /// Locally installed / loaded (Ollama).
    pub local: bool,
}

impl ModelInfo {
    #[cfg(feature = "rest")]
    pub(crate) fn simple(id: impl Into<String>, display: Option<&str>) -> Self {
        let id = id.into();
        Self {
            display_name: display.unwrap_or(&id).to_owned(),
            id,
            reasoning_efforts: Vec::new(),
            local: false,
        }
    }
}

/// One AI backend. Implementations must not log prompts, responses or credentials and
/// must bound every response by their configured [`crate::Limits`].
///
/// Use [`crate::Client`] for timeouts, cancellation, retries, fallback and local
/// schema validation; calling a provider directly skips those.
#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> ProviderId;
    fn capabilities(&self) -> Capabilities;
    /// Cheap probe. Must not send a prompt or spend quota.
    async fn availability(&self) -> Availability;
    async fn models(&self) -> Result<Vec<ModelInfo>> {
        Err(Error::Unsupported {
            provider: self.id(),
            capability: "model listing",
        })
    }
    async fn generate(&self, request: &Request) -> Result<Response>;
    async fn stream(&self, _request: &Request, _sink: Sink<'_>) -> Result<Response> {
        Err(Error::Unsupported {
            provider: self.id(),
            capability: "streaming",
        })
    }
}
