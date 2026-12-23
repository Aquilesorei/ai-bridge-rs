//! OpenRouter API (metered billing class). The `free_only` option of
//! [`OpenRouter::with_options`] additionally refuses any non-free model and asks OpenRouter to
//! refuse any non-free route (zamsse behavior, now optional).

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

pub struct OpenRouter(Compat);

impl OpenRouter {
    pub const DEFAULT_BASE: &'static str = "https://openrouter.ai/api/v1";

    pub fn new(key: impl Into<SecretString>) -> Result<Self> {
        Self::with_options(key, Self::DEFAULT_BASE, None, false, Config::default())
    }

    /// `free_only`: require a `:free` model and send a zero `max_price`.
    pub fn with_options(
        key: impl Into<SecretString>,
        base_url: &str,
        default_model: Option<&str>,
        free_only: bool,
        config: Config,
    ) -> Result<Self> {
        Compat::new(
            ProviderId::OpenRouter,
            Flavor::OpenRouter { free_only },
            base_url,
            key.into(),
            config,
            default_model.map(str::to_owned),
        )
        .map(Self)
    }
}

#[async_trait]
impl Provider for OpenRouter {
    fn id(&self) -> ProviderId {
        ProviderId::OpenRouter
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
