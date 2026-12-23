//! Explicit capability discovery. The client refuses requests a provider cannot honor.

use crate::{
    error::{Error, Result},
    provider::{ProviderId, Request},
};

/// How well a provider supports a feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// Not available. Requests needing it fail with [`Error::Unsupported`].
    No,
    /// Approximated by the bridge (for example a transcript flattened into one prompt).
    Emulated,
    /// Provided by the provider itself.
    Native,
}

impl Support {
    /// `true` for [`Support::Emulated`] and [`Support::Native`].
    pub fn available(self) -> bool {
        self != Self::No
    }
}

/// How usage is paid for. Fallback never crosses from a non-metered to a metered class
/// unless the caller says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Billing {
    /// Runs on local hardware.
    Local,
    /// Included in a flat subscription (ChatGPT plan, Claude Code login, Codex login).
    Subscription,
    /// Pay per token with an API key.
    Metered,
}

/// What one provider can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub streaming: Support,
    pub structured_output: Support,
    pub system_prompt: Support,
    pub multi_turn: Support,
    pub reasoning_effort: Support,
    pub temperature: Support,
    pub max_output_tokens: Support,
    pub model_listing: Support,
    pub token_usage: Support,
    pub billing: Billing,
}

impl Capabilities {
    /// Nothing supported; start here and enable features with struct-update syntax.
    pub const fn none(billing: Billing) -> Self {
        Self {
            streaming: Support::No,
            structured_output: Support::No,
            system_prompt: Support::No,
            multi_turn: Support::No,
            reasoning_effort: Support::No,
            temperature: Support::No,
            max_output_tokens: Support::No,
            model_listing: Support::No,
            token_usage: Support::No,
            billing,
        }
    }

    /// Reject any requested feature this provider lacks.
    pub fn check(&self, provider: ProviderId, request: &Request, streaming: bool) -> Result<()> {
        let unsupported = |capability| {
            Err(Error::Unsupported {
                provider,
                capability,
            })
        };
        if streaming && !self.streaming.available() {
            return unsupported("streaming");
        }
        if request.schema.is_some() && !self.structured_output.available() {
            return unsupported("structured output");
        }
        if request.system.is_some() && !self.system_prompt.available() {
            return unsupported("system instructions");
        }
        if request.messages.len() > 1 && !self.multi_turn.available() {
            return unsupported("multi-turn conversations");
        }
        if request.reasoning.is_some() && !self.reasoning_effort.available() {
            return unsupported("reasoning effort");
        }
        if request.temperature.is_some() && !self.temperature.available() {
            return unsupported("temperature");
        }
        if request.max_output_tokens.is_some() && !self.max_output_tokens.available() {
            return unsupported("max output tokens");
        }
        Ok(())
    }
}
