//! [`Client`]: explicit provider selection, timeouts, cancellation, bounded retries,
//! authorized fallback and local structured-output validation.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{
    capabilities::{Billing, Capabilities},
    config::Config,
    error::{Error, Result},
    provider::{Availability, ModelInfo, Provider, ProviderId, Request, Response},
    retry::RetryPolicy,
    schema,
    streaming::Sink,
};

/// Builder for [`Client`].
#[derive(Default)]
pub struct ClientBuilder {
    providers: Vec<Arc<dyn Provider>>,
    retry: RetryPolicy,
    config: Config,
}

impl ClientBuilder {
    /// Register a provider (replaces one with the same id).
    pub fn provider(mut self, provider: impl Provider + 'static) -> Self {
        self.providers.push(Arc::new(provider));
        self
    }
    pub fn shared_provider(mut self, provider: Arc<dyn Provider>) -> Self {
        self.providers.push(provider);
        self
    }
    /// Opt in to retries. Default: none.
    pub fn retry(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }
    /// Client-level limits (prompt size) and default request timeout.
    pub fn config(mut self, config: Config) -> Self {
        self.config = config;
        self
    }
    pub fn build(self) -> Client {
        let providers = self.providers.into_iter().map(|p| (p.id(), p)).collect();
        Client {
            providers,
            retry: self.retry,
            config: self.config,
        }
    }
}

/// Explicit, caller-authorized fallback chain.
#[derive(Clone, Debug)]
pub struct Fallback {
    steps: Vec<(ProviderId, Option<String>)>,
    allow_metered: bool,
}

impl Fallback {
    /// First choice, with an optional model for that provider.
    pub fn first(provider: ProviderId, model: Option<&str>) -> Self {
        Self {
            steps: vec![(provider, model.map(str::to_owned))],
            allow_metered: false,
        }
    }
    /// Next choice. Models are provider specific, so each step names its own.
    pub fn then(mut self, provider: ProviderId, model: Option<&str>) -> Self {
        self.steps.push((provider, model.map(str::to_owned)));
        self
    }
    /// Authorize falling back to a pay-per-token provider when an earlier step is not
    /// metered. Without this such steps are skipped, never silently used.
    pub fn allow_metered(mut self) -> Self {
        self.allow_metered = true;
        self
    }
}

/// Entry point of the crate.
pub struct Client {
    providers: BTreeMap<ProviderId, Arc<dyn Provider>>,
    retry: RetryPolicy,
    config: Config,
}

impl Client {
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    /// Ids of registered providers.
    pub fn providers(&self) -> Vec<ProviderId> {
        self.providers.keys().copied().collect()
    }

    fn get(&self, id: ProviderId) -> Result<&Arc<dyn Provider>> {
        self.providers.get(&id).ok_or_else(|| Error::unavailable(id, "provider is not registered (is its Cargo feature enabled and was it added to the client?)"))
    }

    pub fn capabilities(&self, id: ProviderId) -> Result<Capabilities> {
        Ok(self.get(id)?.capabilities())
    }

    pub async fn availability(&self, id: ProviderId) -> Result<Availability> {
        Ok(self.get(id)?.availability().await)
    }

    /// Probe every registered provider concurrently. Sends no prompts.
    pub async fn detect(&self) -> Vec<(ProviderId, Availability)> {
        let mut set = tokio::task::JoinSet::new();
        for (id, provider) in &self.providers {
            let (id, provider) = (*id, provider.clone());
            set.spawn(async move {
                let probe =
                    tokio::time::timeout(Duration::from_secs(10), provider.availability()).await;
                (
                    id,
                    probe.unwrap_or(Availability::Unavailable {
                        reason: "probe timed out".into(),
                    }),
                )
            });
        }
        let mut out = Vec::new();
        while let Some(Ok(item)) = set.join_next().await {
            out.push(item);
        }
        out.sort_by_key(|(id, _)| *id);
        out
    }

    pub async fn models(&self, id: ProviderId) -> Result<Vec<ModelInfo>> {
        self.get(id)?.models().await
    }

    /// Generate with exactly the named provider.
    pub async fn generate(&self, id: ProviderId, request: &Request) -> Result<Response> {
        let provider = self.get(id)?;
        request.validate()?;
        self.preflight(provider.as_ref(), request, false)?;
        let mut attempt = 1;
        let response = loop {
            match self.guarded(request, id, provider.generate(request)).await {
                Err(error) => match self.retry.delay(attempt, &error) {
                    Some(delay) => {
                        self.guarded(request, id, async {
                            tokio::time::sleep(delay).await;
                            Ok(())
                        })
                        .await?;
                        attempt += 1;
                    }
                    None => return Err(error),
                },
                Ok(response) => break response,
            }
        };
        finish(request, response)
    }

    /// Generate and deserialize. The request must carry a schema; the answer is
    /// validated against it before deserialization.
    pub async fn generate_json<T: DeserializeOwned>(
        &self,
        id: ProviderId,
        request: &Request,
    ) -> Result<(T, Response)> {
        let response = self.generate_checked(id, request).await?;
        parse_typed(response)
    }

    /// Like [`Client::generate_json`] but returns the raw validated JSON value.
    pub async fn generate_value(
        &self,
        id: ProviderId,
        request: &Request,
    ) -> Result<(Value, Response)> {
        let response = self.generate_checked(id, request).await?;
        let value = schema::parse_json_text(&response.text)
            .map_err(|e| Error::SchemaViolation { errors: vec![e] })?;
        Ok((value, response))
    }

    async fn generate_checked(&self, id: ProviderId, request: &Request) -> Result<Response> {
        if request.schema.is_none() {
            return Err(Error::InvalidRequest(
                "structured generation needs a schema".into(),
            ));
        }
        self.generate(id, request).await
    }

    /// Stream text deltas into `sink`. No retries (a partial answer cannot be replayed);
    /// returns the complete response at the end.
    pub async fn stream(
        &self,
        id: ProviderId,
        request: &Request,
        sink: Sink<'_>,
    ) -> Result<Response> {
        let provider = self.get(id)?;
        request.validate()?;
        self.preflight(provider.as_ref(), request, true)?;
        let response = self
            .guarded(request, id, provider.stream(request, sink))
            .await?;
        finish(request, response)
    }

    /// Try each step in order, only when `fallback` authorizes it and only after errors
    /// that cannot hide an in-flight billable request ([`Error::allows_fallback`]).
    /// Cancellation and timeouts stop the chain.
    pub async fn generate_with_fallback(
        &self,
        fallback: &Fallback,
        request: &Request,
    ) -> Result<Response> {
        let first_billing = fallback.steps.first().map(|(id, _)| id.billing());
        let mut tried = Vec::new();
        let mut last = None;
        for (id, model) in &fallback.steps {
            if id.billing() == Billing::Metered
                && first_billing != Some(Billing::Metered)
                && !fallback.allow_metered
            {
                last = Some(Error::unavailable(
                    *id,
                    "fallback to a pay-per-token provider was not authorized",
                ));
                tried.push(*id);
                continue;
            }
            let mut step = request.clone();
            step.model = model.clone();
            match self.generate(*id, &step).await {
                Ok(mut response) => {
                    response.fallbacks_tried = tried;
                    return Ok(response);
                }
                Err(error) if error.allows_fallback() => {
                    tried.push(*id);
                    last = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or_else(|| Error::InvalidRequest("empty fallback chain".into())))
    }

    fn preflight(&self, provider: &dyn Provider, request: &Request, streaming: bool) -> Result<()> {
        if request.prompt_bytes() > self.config.limits.max_prompt_bytes {
            return Err(Error::TooLarge {
                what: "prompt",
                limit: self.config.limits.max_prompt_bytes,
            });
        }
        provider
            .capabilities()
            .check(provider.id(), request, streaming)
    }

    /// Apply the request timeout and cancellation. Dropping the future aborts the HTTP
    /// request or kills the child process, so cancellation leaves nothing running.
    async fn guarded<T>(
        &self,
        request: &Request,
        id: ProviderId,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let timeout = request.timeout.unwrap_or(self.config.timeouts.request);
        let cancelled = async {
            match &request.cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = cancelled => Err(Error::Cancelled),
            result = tokio::time::timeout(timeout, work) => result.unwrap_or(Err(Error::Timeout { provider: id })),
        }
    }
}

/// Locally validate structured answers: never trust the provider's own enforcement.
fn finish(request: &Request, response: Response) -> Result<Response> {
    if let Some(schema) = &request.schema {
        let value = schema::parse_json_text(&response.text)
            .map_err(|e| Error::SchemaViolation { errors: vec![e] })?;
        schema::validate(schema, &value).map_err(|errors| Error::SchemaViolation { errors })?;
    }
    Ok(response)
}

fn parse_typed<T: DeserializeOwned>(response: Response) -> Result<(T, Response)> {
    let value = schema::parse_json_text(&response.text)
        .map_err(|e| Error::SchemaViolation { errors: vec![e] })?;
    let typed = serde_json::from_value(value).map_err(|e| Error::SchemaViolation {
        errors: vec![format!("does not match the target type: {e}")],
    })?;
    Ok((typed, response))
}
