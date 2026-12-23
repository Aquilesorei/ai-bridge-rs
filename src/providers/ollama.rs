//! Ollama through its local HTTP API. Extracted from zamsse `ollama.rs`
//! (URL safety, model listing, thinking detection, schema-format fallback, streaming).
//!
//! Not extracted: `ollama serve` lifecycle management, unloading and model pulls;
//! this crate starts no background processes.

use std::net::IpAddr;

use async_trait::async_trait;
use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::{
    capabilities::{Billing, Capabilities, Support},
    config::Config,
    error::{Error, Result},
    http,
    provider::{
        Availability, FinishReason, ModelInfo, Provider, ProviderId, ReasoningEffort, Request,
        Response, Role, Usage,
    },
    schema,
    streaming::{Collector, Ndjson, Sink, malformed},
};

const ID: ProviderId = ProviderId::Ollama;

/// Ollama connection and inference settings.
#[derive(Clone, Debug)]
pub struct OllamaSettings {
    /// Loopback or private-network address only (checked).
    pub base_url: String,
    pub model: Option<String>,
    pub context_length: usize,
    /// Value for Ollama's `keep_alive`, for example `"5m"` or `"0"`.
    pub keep_alive: String,
    pub config: Config,
}

impl Default for OllamaSettings {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:11434".into(),
            model: None,
            context_length: 4096,
            keep_alive: "5m".into(),
            config: Config::default(),
        }
    }
}

pub struct Ollama {
    base: Url,
    http: Client,
    settings: OllamaSettings,
}

/// Ollama must be local: loopback or private addresses, no credentials in the URL.
fn local_base(server: &str) -> Result<Url> {
    let bad =
        || Error::InvalidRequest("use a loopback or private-network Ollama HTTP(S) address".into());
    let mut url = Url::parse(server.trim()).map_err(|_| bad())?;
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
    let local = match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local(),
        Err(_) => host == "localhost",
    };
    if !local
        || !matches!(url.scheme(), "http" | "https")
        || url.path() != "/"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(bad());
    }
    if host == "localhost" {
        url.set_host(Some("127.0.0.1")).map_err(|_| bad())?;
    }
    Ok(url)
}

fn cloud_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(":cloud")
        || name.ends_with("-cloud")
        || name.trim_end_matches(":latest").ends_with("-cloud")
}

fn remote(metadata: &Value) -> bool {
    ["remote_model", "remote_host"]
        .iter()
        .any(|f| metadata[*f].as_str().is_some_and(|s| !s.is_empty()))
}

fn supports_chat(info: &Value) -> bool {
    info["capabilities"]
        .as_array()
        .is_none_or(|caps| caps.iter().any(|c| c == "completion"))
}

/// `(off, on)` values for Ollama's `think` field, if the model can think.
fn think_values(info: &Value) -> Option<(Value, Value)> {
    if let Some(values) = info.pointer("/thinking/values").and_then(Value::as_array) {
        let can_disable = values.contains(&json!(false));
        if can_disable && values.contains(&json!(true)) {
            return Some((json!(false), json!(true)));
        }
        let low = values.iter().find(|v| v.is_string())?;
        let off = if can_disable {
            json!(false)
        } else {
            low.clone()
        };
        let on = info
            .pointer("/thinking/default")
            .filter(|v| v.is_string() && values.contains(v) && **v != off)
            .or_else(|| values.iter().rev().find(|v| v.is_string() && **v != off))?;
        return Some((off, on.clone()));
    }
    let capable = info["capabilities"]
        .as_array()
        .is_some_and(|caps| caps.contains(&json!("thinking")));
    if capable && info.pointer("/details/family") == Some(&json!("gptoss")) {
        Some((json!("low"), json!("medium")))
    } else {
        capable.then_some((json!(false), json!(true)))
    }
}

impl Ollama {
    pub fn new(settings: OllamaSettings) -> Result<Self> {
        Ok(Self {
            base: local_base(&settings.base_url)?,
            http: http::build_client(&settings.config, false, false)?,
            settings,
        })
    }

    fn url(&self, path: &str) -> String {
        http::join(&self.base, path)
    }

    async fn get(&self, path: &str) -> Result<Value> {
        let response = self
            .http
            .get(self.url(path))
            .timeout(self.settings.config.timeouts.connect * 3)
            .send()
            .await
            .map_err(|e| self.transport(e))?;
        http::json(
            ID,
            response,
            self.settings.config.limits.max_response_bytes,
            &[],
        )
        .await
    }

    fn transport(&self, error: reqwest::Error) -> Error {
        if error.is_connect() {
            Error::unavailable(
                ID,
                "cannot reach Ollama; run `ollama serve` on the selected host",
            )
        } else {
            http::transport(ID, error)
        }
    }

    async fn show(&self, model: &str) -> Result<Value> {
        if cloud_name(model) {
            return Err(Error::InvalidRequest(
                "this Ollama model uses cloud inference; choose a local model".into(),
            ));
        }
        let response = self
            .http
            .post(self.url("api/show"))
            .json(&json!({"model": model}))
            .timeout(self.settings.config.timeouts.connect * 3)
            .send()
            .await
            .map_err(|e| self.transport(e))?;
        let info = http::json(
            ID,
            response,
            self.settings.config.limits.max_response_bytes,
            &[],
        )
        .await?;
        if remote(&info) {
            return Err(Error::InvalidRequest(
                "this model uses Ollama cloud inference; choose a local model".into(),
            ));
        }
        if !supports_chat(&info) {
            return Err(Error::InvalidRequest(
                "this installed model cannot generate text".into(),
            ));
        }
        Ok(info)
    }

    async fn chat_body(&self, request: &Request, stream: bool) -> Result<Value> {
        let model = request
            .model
            .as_deref()
            .or(self.settings.model.as_deref())
            .filter(|m| !m.trim().is_empty())
            .ok_or_else(|| Error::InvalidRequest("choose an installed Ollama model".into()))?;
        // Only inspect the model when its metadata decides the request shape.
        let info = if request.reasoning.is_some() {
            Some(self.show(model).await?)
        } else if cloud_name(model) {
            return Err(Error::InvalidRequest(
                "this Ollama model uses cloud inference; choose a local model".into(),
            ));
        } else {
            None
        };
        let mut messages = Vec::new();
        if let Some(system) = &request.system {
            messages.push(json!({"role": "system", "content": system}));
        }
        for m in &request.messages {
            messages.push(json!({"role": if m.role == Role::User { "user" } else { "assistant" }, "content": m.content}));
        }
        let mut options = json!({"num_ctx": self.settings.context_length});
        if let Some(t) = request.temperature {
            options["temperature"] = json!(t);
        }
        if let Some(n) = request.max_output_tokens {
            options["num_predict"] = json!(n);
        }
        let mut body = json!({"model": model, "messages": messages, "stream": stream, "truncate": false, "shift": false,
            "options": options, "keep_alive": self.settings.keep_alive});
        if let Some(schema) = &request.schema {
            body["format"] = schema::strict_schema(schema.clone());
        }
        if let (Some(effort), Some(info)) = (request.reasoning, &info) {
            let (off, on) = think_values(info).ok_or(Error::Unsupported {
                provider: ID,
                capability: "reasoning effort for this model",
            })?;
            body["think"] = if effort == ReasoningEffort::None {
                off
            } else {
                on
            };
        }
        Ok(body)
    }

    fn finish(record: &Value, out: &mut Response) {
        out.usage = Usage::new(
            record["prompt_eval_count"].as_u64(),
            record["eval_count"].as_u64(),
            None,
        );
        if record["done_reason"] == "length" {
            out.finish = FinishReason::Length;
        }
    }
}

#[async_trait]
impl Provider for Ollama {
    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: Support::Native,
            structured_output: Support::Native,
            system_prompt: Support::Native,
            multi_turn: Support::Native,
            // Boolean or level `think`; availability depends on the model, checked per request.
            reasoning_effort: Support::Emulated,
            temperature: Support::Native,
            max_output_tokens: Support::Native,
            model_listing: Support::Native,
            token_usage: Support::Native,
            billing: Billing::Local,
        }
    }

    async fn availability(&self) -> Availability {
        match self.get("api/version").await {
            Ok(v) => Availability::Available {
                detail: v["version"].as_str().map(|v| format!("Ollama {v}")),
            },
            Err(error) => Availability::Unavailable {
                reason: error.to_string(),
            },
        }
    }

    async fn models(&self) -> Result<Vec<ModelInfo>> {
        let (tags, ps) = tokio::try_join!(self.get("api/tags"), self.get("api/ps"))?;
        let loaded = ps["models"]
            .as_array()
            .ok_or_else(|| Error::protocol(ID, "invalid loaded model list"))?;
        tags["models"]
            .as_array()
            .ok_or_else(|| Error::protocol(ID, "invalid installed model list"))?
            .iter()
            .filter(|m| {
                !cloud_name(m["name"].as_str().unwrap_or_default())
                    && !remote(m)
                    && supports_chat(m)
            })
            .map(|m| {
                let name = m["name"]
                    .as_str()
                    .ok_or_else(|| Error::protocol(ID, "missing model name"))?;
                let mut info = ModelInfo::simple(name, None);
                info.local = true;
                info.display_name = if loaded.iter().any(|l| l["name"] == name) {
                    format!("{name} (loaded)")
                } else {
                    name.to_owned()
                };
                Ok(info)
            })
            .collect()
    }

    async fn generate(&self, request: &Request) -> Result<Response> {
        let mut body = self.chat_body(request, false).await?;
        let limit = self.settings.config.limits.max_response_bytes;
        let chat = |body: &Value| {
            let call = self.http.post(self.url("api/chat")).json(body).send();
            async move {
                let response = call.await.map_err(|e| self.transport(e))?;
                http::json(ID, response, limit, &[]).await
            }
        };
        let result = match chat(&body).await {
            // Older servers take the string "json" but reject schema objects.
            Err(Error::Http { message, .. })
                if message.contains("unmarshal")
                    && message.contains("format")
                    && body["format"].is_object() =>
            {
                let hint = format!("\nReturn JSON matching this schema: {}", body["format"]);
                let last = body["messages"].as_array().map_or(0, Vec::len) - 1;
                body["messages"][last]["content"] = json!(format!(
                    "{}{hint}",
                    body["messages"][last]["content"]
                        .as_str()
                        .unwrap_or_default()
                ));
                body["format"] = json!("json");
                chat(&body).await?
            }
            other => other?,
        };
        if let Some(reason) = result["error"].as_str() {
            return Err(Error::Http {
                provider: ID,
                status: 500,
                code: None,
                message: crate::error::clip(reason, 200),
                request_id: None,
            });
        }
        if result["done"] == false {
            return Err(Error::protocol(ID, "incomplete chat response"));
        }
        let content = result
            .pointer("/message/content")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::protocol(ID, "missing message content"))?;
        if content.len() > limit {
            return Err(Error::TooLarge {
                what: "response",
                limit,
            });
        }
        let mut out = Response::new(ID, content.to_owned());
        out.model = result["model"].as_str().map(str::to_owned);
        Self::finish(&result, &mut out);
        Ok(out)
    }

    async fn stream(&self, request: &Request, sink: Sink<'_>) -> Result<Response> {
        let body = self.chat_body(request, true).await?;
        let response = self
            .http
            .post(self.url("api/chat"))
            .json(&body)
            .send()
            .await
            .map_err(|e| self.transport(e))?;
        let mut response = http::check_status(ID, response, &[]).await?;
        let config = self.settings.config;
        let mut collector = Collector::new(config.limits.max_response_bytes, Some(sink));
        let mut out = Response::new(ID, String::new());
        let mut framing = Ndjson::default();
        loop {
            let chunk = tokio::time::timeout(config.timeouts.stream_idle, response.chunk())
                .await
                .map_err(|_| Error::Timeout { provider: ID })?
                .map_err(|e| http::transport(ID, e))?;
            let Some(chunk) = chunk else {
                return Err(Error::protocol(ID, "stream ended before it completed"));
            };
            let done = framing.push(&chunk, config.limits.max_event_bytes, |line| {
                let record: Value = serde_json::from_slice(line).map_err(|_| malformed(ID))?;
                if let Some(error) = record["error"].as_str() {
                    return Err(Error::Http {
                        provider: ID,
                        status: 500,
                        code: None,
                        message: crate::error::clip(error, 200),
                        request_id: None,
                    });
                }
                if let Some(content) = record.pointer("/message/content").and_then(Value::as_str) {
                    collector.push(content)?;
                }
                if record["done"] == true {
                    out.model = record["model"].as_str().map(str::to_owned);
                    Self::finish(&record, &mut out);
                    return Ok(Some(()));
                }
                Ok(None)
            })?;
            if done.is_some() {
                out.text = collector.text;
                return Ok(out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_addresses_are_accepted() {
        for ok in [
            "http://127.0.0.1:11434",
            "http://localhost:11434",
            "http://192.168.1.4:11434",
            "http://[::1]:11434",
        ] {
            assert!(local_base(ok).is_ok(), "{ok}");
        }
        for bad in [
            "https://example.com",
            "http://8.8.8.8:11434",
            "http://127.0.0.1/x",
            "http://u:p@127.0.0.1",
            "ftp://127.0.0.1",
            "http://127.0.0.1/?a=1",
        ] {
            assert!(local_base(bad).is_err(), "{bad}");
        }
        assert_eq!(
            local_base("http://localhost:1").unwrap().host_str(),
            Some("127.0.0.1")
        );
    }

    #[test]
    fn thinking_values_follow_model_metadata() {
        assert_eq!(
            think_values(&json!({"capabilities":["completion","thinking"]})),
            Some((json!(false), json!(true)))
        );
        assert_eq!(
            think_values(
                &json!({"capabilities":["completion","thinking"],"details":{"family":"gptoss"}})
            ),
            Some((json!("low"), json!("medium")))
        );
        assert_eq!(think_values(&json!({"capabilities":["completion"]})), None);
        assert_eq!(
            think_values(&json!({"thinking":{"values":["low","high"],"default":"high"}})),
            Some((json!("low"), json!("high")))
        );
    }

    #[test]
    fn cloud_models_are_recognized() {
        assert!(
            cloud_name("gpt-oss:120b-cloud")
                && cloud_name("x:cloud")
                && !cloud_name("llama3:latest")
        );
    }
}
