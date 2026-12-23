//! Google Gemini API. Generalized from zamsse `ai.rs` (Gemini section) and
//! `key_management.rs`: key rotation survives as [`KeyPool`], the database, `.env`,
//! import-log and model-catalog coupling is gone.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::{
    capabilities::{Billing, Capabilities, Support},
    config::Config,
    credentials::{KeyPool, SecretString},
    error::{Error, Result},
    http,
    provider::{
        Availability, FinishReason, ModelInfo, Provider, ProviderId, ReasoningEffort, Request,
        Response, Role, Usage,
    },
    schema,
    streaming::{Collector, Sink, malformed},
};

const ID: ProviderId = ProviderId::Gemini;

pub struct Gemini {
    base: Url,
    keys: KeyPool,
    http: Client,
    config: Config,
    default_model: String,
}

impl Gemini {
    pub const DEFAULT_BASE: &'static str = "https://generativelanguage.googleapis.com/v1beta";
    pub const DEFAULT_MODEL: &'static str = "gemini-3-flash-preview";

    pub fn new(key: impl Into<SecretString>) -> Result<Self> {
        Self::with_options([key.into()], Self::DEFAULT_BASE, None, Config::default())
    }

    /// Several keys are used least-recently-first; a rate-limited key rests for the
    /// server's `Retry-After`, a rejected key is dropped.
    pub fn with_options(
        keys: impl IntoIterator<Item = SecretString>,
        base_url: &str,
        default_model: Option<&str>,
        config: Config,
    ) -> Result<Self> {
        Ok(Self {
            base: http::checked_base(ID, base_url)?,
            keys: KeyPool::new(keys),
            http: http::build_client(&config, false, true)?,
            config,
            default_model: default_model
                .unwrap_or(Self::DEFAULT_MODEL)
                .trim_start_matches("models/")
                .to_owned(),
        })
    }

    fn model<'a>(&'a self, request: &'a Request) -> &'a str {
        request
            .model
            .as_deref()
            .unwrap_or(&self.default_model)
            .trim_start_matches("models/")
    }

    fn body(&self, request: &Request) -> Result<Value> {
        let model = self.model(request);
        let contents: Vec<_> = request.messages.iter()
            .map(|m| json!({"role": if m.role == Role::User { "user" } else { "model" }, "parts": [{"text": m.content}]})).collect();
        let mut config = json!({});
        if let Some(schema) = &request.schema {
            config["responseMimeType"] = json!("application/json");
            config["responseSchema"] = schema::gemini_schema(schema.clone());
        }
        if let Some(t) = request.temperature {
            config["temperature"] = json!(t);
        }
        if let Some(n) = request.max_output_tokens {
            config["maxOutputTokens"] = json!(n);
        }
        if let Some(effort) = request.reasoning {
            config["thinkingConfig"] = thinking(model, effort)?;
        }
        let mut body = json!({"contents": contents, "generationConfig": config});
        if let Some(system) = &request.system {
            body["systemInstruction"] = json!({"parts": [{"text": system}]});
        }
        Ok(body)
    }

    /// Send with key rotation. Only rejected (not processed) requests are re-sent.
    async fn send(
        &self,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<reqwest::Response> {
        let mut excluded = Vec::new();
        let mut last = Error::unavailable(ID, "no usable API key");
        for _ in 0..self.keys.len().max(1) {
            let Some((index, key)) = self.keys.pick(&excluded) else {
                break;
            };
            let url = http::join(&self.base, path);
            let request = match body {
                Some(body) => self.http.post(url).json(body),
                None => self.http.get(url),
            };
            let response = request
                .query(query)
                .header("x-goog-api-key", key.expose())
                .send()
                .await
                .map_err(|e| http::transport(ID, e))?;
            match http::check_status(ID, response, &[&key]).await {
                Ok(response) => return Ok(response),
                Err(error @ Error::RateLimited { .. }) => {
                    self.keys.cooldown(
                        index,
                        error.retry_after().unwrap_or(Duration::from_secs(60)),
                    );
                    excluded.push(index);
                    last = error;
                }
                Err(error @ Error::Auth { .. }) => {
                    self.keys.mark_dead(index);
                    excluded.push(index);
                    last = error;
                }
                Err(error) => return Err(error),
            }
        }
        Err(last)
    }

    fn absorb(
        &self,
        payload: &Value,
        out: &mut Response,
        collector: &mut Collector<'_, '_>,
    ) -> Result<bool> {
        if payload.get("error").is_some_and(|e| !e.is_null()) {
            return Err(Error::protocol(ID, "the stream reported an error"));
        }
        if payload
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
            .is_some_and(|r| r != "BLOCK_REASON_UNSPECIFIED")
        {
            return Err(Error::Refused { provider: ID });
        }
        if let Some(u) = payload.get("usageMetadata") {
            out.usage = Usage::new(
                u["promptTokenCount"].as_u64(),
                u["candidatesTokenCount"].as_u64(),
                u["totalTokenCount"].as_u64(),
            );
        }
        if let Some(v) = payload["modelVersion"].as_str() {
            out.model = Some(v.to_owned());
        }
        let candidate = &payload["candidates"][0];
        for part in candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|p| p["thought"] != true)
        {
            if let Some(text) = part["text"].as_str() {
                collector.push(text)?;
            }
        }
        match candidate["finishReason"].as_str() {
            None | Some("FINISH_REASON_UNSPECIFIED") => Ok(false),
            Some("STOP") => Ok(true),
            Some("MAX_TOKENS") => {
                out.finish = FinishReason::Length;
                Ok(true)
            }
            Some("SAFETY" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "RECITATION") => {
                Err(Error::Refused { provider: ID })
            }
            Some(_) => {
                out.finish = FinishReason::Other;
                Ok(true)
            }
        }
    }
}

fn thinking(model: &str, effort: ReasoningEffort) -> Result<Value> {
    use ReasoningEffort::*;
    if model.starts_with("gemini-3") {
        let level = match effort {
            None | Minimal if model.contains("flash") => "minimal",
            None | Minimal | Low => "low",
            Medium => "medium",
            High | XHigh | Max => "high",
        };
        Ok(json!({"thinkingLevel": level}))
    } else if model.starts_with("gemini-2.5") {
        let budget = match effort {
            None => 0,
            Minimal => 512,
            Low => 1024,
            Medium => 8192,
            High => 24576,
            XHigh | Max => 32768,
        };
        Ok(json!({"thinkingBudget": budget}))
    } else {
        Err(Error::Unsupported {
            provider: ID,
            capability: "reasoning effort for this model",
        })
    }
}

#[async_trait]
impl Provider for Gemini {
    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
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

    async fn availability(&self) -> Availability {
        if self.keys.is_empty() {
            Availability::Unavailable {
                reason: "no API key configured".into(),
            }
        } else {
            Availability::Available {
                detail: Some("API key configured (not verified)".into()),
            }
        }
    }

    async fn models(&self) -> Result<Vec<ModelInfo>> {
        let mut models = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..20 {
            let mut query = vec![("pageSize", "100")];
            if let Some(t) = &token {
                query.push(("pageToken", t));
            }
            let response = self.send("models", &query, None).await?;
            let payload =
                http::json(ID, response, self.config.limits.max_response_bytes, &[]).await?;
            for item in payload["models"].as_array().into_iter().flatten() {
                let generates = item["supportedGenerationMethods"]
                    .as_array()
                    .is_some_and(|m| m.iter().any(|m| m == "generateContent"));
                if let (true, Some(name)) = (
                    generates,
                    item["name"]
                        .as_str()
                        .and_then(|n| n.strip_prefix("models/")),
                ) {
                    models.push(ModelInfo::simple(name, item["displayName"].as_str()));
                }
            }
            token = payload["nextPageToken"]
                .as_str()
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            if token.is_none() {
                models.sort_by(|a, b| {
                    a.display_name
                        .to_lowercase()
                        .cmp(&b.display_name.to_lowercase())
                });
                models.dedup_by(|a, b| a.id == b.id);
                return Ok(models);
            }
        }
        Err(Error::protocol(ID, "model list has too many pages"))
    }

    async fn generate(&self, request: &Request) -> Result<Response> {
        let body = self.body(request)?;
        let path = format!("models/{}:generateContent", self.model(request));
        let response = self.send(&path, &[], Some(&body)).await?;
        let payload = http::json(ID, response, self.config.limits.max_response_bytes, &[]).await?;
        let mut out = Response::new(ID, String::new());
        let mut collector = Collector::new(self.config.limits.max_response_bytes, None);
        self.absorb(&payload, &mut out, &mut collector)?;
        if collector.text.is_empty() {
            return Err(Error::protocol(ID, "answer has no text"));
        }
        out.text = collector.text;
        out.model
            .get_or_insert_with(|| self.model(request).to_owned());
        Ok(out)
    }

    async fn stream(&self, request: &Request, sink: Sink<'_>) -> Result<Response> {
        let body = self.body(request)?;
        let path = format!("models/{}:streamGenerateContent", self.model(request));
        let response = self.send(&path, &[("alt", "sse")], Some(&body)).await?;
        let mut out = Response::new(ID, String::new());
        let mut collector = Collector::new(self.config.limits.max_response_bytes, Some(sink));
        http::read_sse(ID, response, &self.config, |data| {
            let event: Value = serde_json::from_slice(data).map_err(|_| malformed(ID))?;
            Ok(self.absorb(&event, &mut out, &mut collector)?.then_some(()))
        })
        .await?;
        if collector.text.trim().is_empty() {
            return Err(Error::protocol(ID, "answer has no text"));
        }
        out.text = collector.text;
        out.model
            .get_or_insert_with(|| self.model(request).to_owned());
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_controls_follow_the_model_family() {
        assert_eq!(
            thinking("gemini-3-flash-preview", ReasoningEffort::None).unwrap()["thinkingLevel"],
            "minimal"
        );
        assert_eq!(
            thinking("gemini-3-pro", ReasoningEffort::None).unwrap()["thinkingLevel"],
            "low"
        );
        assert_eq!(
            thinking("gemini-2.5-flash", ReasoningEffort::None).unwrap()["thinkingBudget"],
            0
        );
        assert!(thinking("gemini-2.0-flash", ReasoningEffort::Low).is_err());
    }
}
