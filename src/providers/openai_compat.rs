//! Chat Completions wire format shared by OpenAI and OpenRouter (new; the zamsse
//! OpenRouter code is generalized here, its database/dotenv key lookup is dropped).

use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::{
    capabilities::{Billing, Capabilities, Support},
    config::Config,
    credentials::SecretString,
    error::{Error, Result},
    http,
    provider::{
        Availability, FinishReason, ModelInfo, ProviderId, ReasoningEffort, Request, Response,
        Role, Usage,
    },
    schema,
    streaming::{Collector, Sink, malformed},
};

// Each provider feature constructs one variant; the other is dead when it is disabled.
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flavor {
    OpenAi,
    OpenRouter { free_only: bool },
}

pub(crate) struct Compat {
    pub id: ProviderId,
    pub flavor: Flavor,
    pub base: Url,
    pub key: SecretString,
    pub http: Client,
    pub config: Config,
    pub default_model: Option<String>,
}

impl Compat {
    pub fn new(
        id: ProviderId,
        flavor: Flavor,
        base: &str,
        key: SecretString,
        config: Config,
        default_model: Option<String>,
    ) -> Result<Self> {
        Ok(Self {
            id,
            flavor,
            base: http::checked_base(id, base)?,
            key,
            http: http::build_client(&config, false, true)?,
            config,
            default_model,
        })
    }

    pub fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: Support::Native,
            structured_output: Support::Native,
            system_prompt: Support::Native,
            multi_turn: Support::Native,
            reasoning_effort: Support::Native,
            temperature: Support::Native,
            max_output_tokens: Support::Native,
            model_listing: Support::Native,
            token_usage: Support::Native,
            billing: Billing::Metered,
        }
    }

    pub fn availability(&self) -> Availability {
        if self.key.is_empty() {
            Availability::Unavailable {
                reason: "no API key configured".into(),
            }
        } else {
            Availability::Available {
                detail: Some("API key configured (not verified)".into()),
            }
        }
    }

    pub fn body(&self, request: &Request, stream: bool) -> Result<Value> {
        let model = request
            .model
            .clone()
            .or_else(|| self.default_model.clone())
            .ok_or_else(|| Error::InvalidRequest(format!("{}: choose a model", self.id)))?;
        if let Flavor::OpenRouter { free_only: true } = self.flavor
            && !(model == "openrouter/free" || model.ends_with(":free"))
        {
            return Err(Error::InvalidRequest(
                "free-only mode needs a `:free` model or `openrouter/free`".into(),
            ));
        }
        let mut messages = Vec::new();
        if let Some(system) = &request.system {
            messages.push(json!({"role": "system", "content": system}));
        }
        for m in &request.messages {
            messages.push(json!({"role": if m.role == Role::User { "user" } else { "assistant" }, "content": m.content}));
        }
        let mut body = json!({"model": model, "messages": messages});
        if let Some(schema) = &request.schema {
            body["response_format"] = json!({"type": "json_schema", "json_schema": {
                "name": "response", "strict": true, "schema": schema::strict_schema(schema.clone())}});
        }
        if let Some(effort) = request.reasoning {
            if effort == ReasoningEffort::Max {
                return Err(Error::Unsupported {
                    provider: self.id,
                    capability: "reasoning effort `max`",
                });
            }
            match self.flavor {
                Flavor::OpenAi => body["reasoning_effort"] = json!(effort.as_str()),
                Flavor::OpenRouter { .. } => body["reasoning"] = json!({"effort": effort.as_str()}),
            }
        }
        if let Some(t) = request.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(n) = request.max_output_tokens {
            match self.flavor {
                Flavor::OpenAi => body["max_completion_tokens"] = json!(n),
                Flavor::OpenRouter { .. } => body["max_tokens"] = json!(n),
            }
        }
        if let Flavor::OpenRouter { free_only } = self.flavor {
            let mut provider = json!({"require_parameters": request.schema.is_some()});
            if free_only {
                provider["max_price"] = json!({"prompt": 0, "completion": 0, "request": 0});
            }
            body["provider"] = provider;
        }
        if stream {
            body["stream"] = json!(true);
            body["stream_options"] = json!({"include_usage": true});
        }
        Ok(body)
    }

    async fn post(
        &self,
        body: &Value,
        timeout: Option<std::time::Duration>,
    ) -> Result<reqwest::Response> {
        let mut request = self
            .http
            .post(http::join(&self.base, "chat/completions"))
            .bearer_auth(self.key.expose())
            .json(body);
        if let Some(t) = timeout {
            request = request.timeout(t);
        }
        request
            .send()
            .await
            .map_err(|e| http::transport(self.id, e))
    }

    fn usage(payload: &Value) -> Option<Usage> {
        let u = payload.get("usage").filter(|u| u.is_object())?;
        Usage::new(
            u["prompt_tokens"].as_u64(),
            u["completion_tokens"].as_u64(),
            u["total_tokens"].as_u64(),
        )
    }

    fn finish(reason: Option<&str>) -> FinishReason {
        match reason {
            Some("stop") | None => FinishReason::Stop,
            Some("length") => FinishReason::Length,
            _ => FinishReason::Other,
        }
    }

    /// OpenRouter reports some failures inside a 200 body or a stream event.
    fn embedded_error(&self, payload: &Value) -> Option<Error> {
        let error = payload.get("error").filter(|e| !e.is_null())?;
        let status = error["code"]
            .as_u64()
            .and_then(|c| u16::try_from(c).ok())
            .and_then(|c| reqwest::StatusCode::from_u16(c).ok())
            .unwrap_or(reqwest::StatusCode::BAD_GATEWAY);
        Some(http::status_error(
            self.id,
            status,
            payload,
            None,
            None,
            &[&self.key],
        ))
    }

    pub async fn generate(&self, request: &Request) -> Result<Response> {
        let body = self.body(request, false)?;
        let response = self.post(&body, None).await?;
        let payload = http::json(
            self.id,
            response,
            self.config.limits.max_response_bytes,
            &[&self.key],
        )
        .await?;
        if let Some(error) = self.embedded_error(&payload) {
            return Err(error);
        }
        let choice = &payload["choices"][0];
        if choice["message"]["refusal"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
        {
            return Err(Error::Refused { provider: self.id });
        }
        let text = choice
            .pointer("/message/content")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::protocol(self.id, "answer has no text content"))?;
        if text.len() > self.config.limits.max_response_bytes {
            return Err(Error::TooLarge {
                what: "response",
                limit: self.config.limits.max_response_bytes,
            });
        }
        let mut out = Response::new(self.id, text.to_owned());
        out.model = payload["model"].as_str().map(str::to_owned);
        out.usage = Self::usage(&payload);
        out.finish = Self::finish(choice["finish_reason"].as_str());
        Ok(out)
    }

    pub async fn stream(&self, request: &Request, sink: Sink<'_>) -> Result<Response> {
        let body = self.body(request, true)?;
        let response = self.post(&body, None).await?;
        let response = http::check_status(self.id, response, &[&self.key]).await?;
        let mut collector = Collector::new(self.config.limits.max_response_bytes, Some(sink));
        let mut out = Response::new(self.id, String::new());
        let mut finished = false;
        let id = self.id;
        http::read_sse(self.id, response, &self.config, |data| {
            if data == b"[DONE]" {
                return if finished {
                    Ok(Some(()))
                } else {
                    Err(Error::protocol(id, "stream ended without a finish reason"))
                };
            }
            let event: Value = serde_json::from_slice(data).map_err(|_| malformed(id))?;
            if let Some(error) = self.embedded_error(&event) {
                return Err(error);
            }
            if let Some(model) = event["model"].as_str() {
                out.model = Some(model.to_owned());
            }
            if let Some(usage) = Self::usage(&event) {
                out.usage = Some(usage);
            }
            let choice = &event["choices"][0];
            if choice["delta"]["refusal"]
                .as_str()
                .is_some_and(|r| !r.is_empty())
            {
                return Err(Error::Refused { provider: id });
            }
            if let Some(delta) = choice["delta"]["content"].as_str() {
                collector.push(delta)?;
            }
            if let Some(reason) = choice["finish_reason"].as_str() {
                finished = true;
                out.finish = Self::finish(Some(reason));
            }
            Ok(None)
        })
        .await?;
        out.text = collector.text;
        Ok(out)
    }

    pub async fn models(&self) -> Result<Vec<ModelInfo>> {
        let response = self
            .http
            .get(http::join(&self.base, "models"))
            .bearer_auth(self.key.expose())
            .timeout(self.config.timeouts.connect * 3)
            .send()
            .await
            .map_err(|e| http::transport(self.id, e))?;
        let payload = http::json(
            self.id,
            response,
            self.config.limits.max_response_bytes,
            &[&self.key],
        )
        .await?;
        let items = payload["data"]
            .as_array()
            .ok_or_else(|| Error::protocol(self.id, "unreadable model list"))?;
        let free_only = matches!(self.flavor, Flavor::OpenRouter { free_only: true });
        let mut models: Vec<_> = items
            .iter()
            .filter_map(|item| {
                let id = item["id"].as_str()?;
                (!free_only || id.ends_with(":free"))
                    .then(|| ModelInfo::simple(id, item["name"].as_str()))
            })
            .collect();
        models.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(models)
    }
}
