//! OpenAI API through an API key (Chat Completions). Metered billing.

use async_trait::async_trait;

use super::openai_compat::{Compat, Flavor};
use crate::{
    capabilities::Capabilities,
    config::Config,
    credentials::SecretString,
    error::Result,
    provider::{Availability, ModelInfo, Provider, ProviderId, Request, Response},
    streaming::Sink,
};

/// OpenAI API provider.
pub struct OpenAi(Compat);

impl OpenAi {
    pub const DEFAULT_BASE: &'static str = "https://api.openai.com/v1";

    /// `key` is used only for requests to the configured base URL.
    pub fn new(key: impl Into<SecretString>) -> Result<Self> {
        Self::with_options(key, Self::DEFAULT_BASE, None, Config::default())
    }

    /// Custom base URL (https, or loopback http), default model and limits.
    pub fn with_options(
        key: impl Into<SecretString>,
        base_url: &str,
        default_model: Option<&str>,
        config: Config,
    ) -> Result<Self> {
        Compat::new(
            ProviderId::OpenAi,
            Flavor::OpenAi,
            base_url,
            key.into(),
            config,
            default_model.map(str::to_owned),
        )
        .map(Self)
    }
}

#[async_trait]
impl Provider for OpenAi {
    fn id(&self) -> ProviderId {
        ProviderId::OpenAi
    }
    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
    async fn availability(&self) -> Availability {
        self.0.availability()
    }
    async fn models(&self) -> Result<Vec<ModelInfo>> {
        self.0.models().await
    }
    async fn generate(&self, request: &Request) -> Result<Response> {
        self.0.generate(request).await
    }
    async fn stream(&self, request: &Request, sink: Sink<'_>) -> Result<Response> {
        self.0.stream(request, sink).await
    }
}
