//! Structured JSON generation for priority recommendations.
//!
//! Runs offline against a canned answer by default, to show the full path: schema,
//! provider call, local validation, typed deserialization and what a bad answer looks like.
//! Set `AI_BRIDGE_LIVE=1` and `OLLAMA_MODEL=<installed model>` to ask a local Ollama instead.
//!
//!   cargo run --example structured_priorities --features ollama

use ai_bridge::{
    Availability, Billing, Capabilities, Client, Error, Provider, ProviderId, Request, Response,
    Support,
    providers::ollama::{Ollama, OllamaSettings},
};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
struct Recommendation {
    item: String,
    priority: u8,
    rationale: String,
}

#[derive(Debug, Deserialize)]
struct Plan {
    recommendations: Vec<Recommendation>,
}

/// Stand-in provider returning fixed text; lets the example run with no AI service.
struct Canned(&'static str);

#[async_trait::async_trait]
impl Provider for Canned {
    fn id(&self) -> ProviderId {
        ProviderId::Ollama
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            structured_output: Support::Native,
            system_prompt: Support::Native,
            ..Capabilities::none(Billing::Local)
        }
    }
    async fn availability(&self) -> Availability {
        Availability::Available {
            detail: Some("canned".into()),
        }
    }
    async fn generate(&self, _: &Request) -> ai_bridge::Result<Response> {
        Ok(Response::new(ProviderId::Ollama, self.0.to_owned()))
    }
}

fn request() -> Request {
    Request::new("Items: [disk 91% full on db-1, nightly backup failed twice, TLS cert expires in 40 days]. Rank them.")
        .system("You are an operations assistant. Rank maintenance items by urgency (1 = most urgent).")
        .schema(json!({
            "type": "object",
            "required": ["recommendations"],
            "properties": {"recommendations": {"type": "array", "minItems": 1, "items": {
                "type": "object",
                "required": ["item", "priority", "rationale"],
                "properties": {
                    "item": {"type": "string", "minLength": 1},
                    "priority": {"type": "integer", "minimum": 1, "maximum": 5},
                    "rationale": {"type": "string", "maxLength": 300}
                }}}}
        }))
}

#[tokio::main]
async fn main() -> ai_bridge::Result<()> {
    if std::env::var_os("AI_BRIDGE_LIVE").is_some() {
        let model = std::env::var("OLLAMA_MODEL").expect("set OLLAMA_MODEL");
        let client = Client::builder()
            .provider(Ollama::new(OllamaSettings::default())?)
            .build();
        let (plan, reply): (Plan, _) = client
            .generate_json(ProviderId::Ollama, &request().model(model))
            .await?;
        for r in &plan.recommendations {
            println!("P{} {} - {}", r.priority, r.item, r.rationale);
        }
        println!("usage: {:?}", reply.usage);
        return Ok(());
    }
    let good = r#"{"recommendations":[{"item":"disk on db-1","priority":1,"rationale":"91% full risks an outage"},{"item":"backup","priority":2,"rationale":"two failures in a row"}]}"#;
    let client = Client::builder().provider(Canned(good)).build();
    let (plan, _): (Plan, _) = client.generate_json(ProviderId::Ollama, &request()).await?;
    for r in &plan.recommendations {
        println!("P{} {} - {}", r.priority, r.item, r.rationale);
    }

    // The same pipeline rejects an answer that breaks the schema (priority out of range).
    let bad = r#"{"recommendations":[{"item":"disk","priority":9,"rationale":"x"}]}"#;
    let client = Client::builder().provider(Canned(bad)).build();
    match client
        .generate_json::<Plan>(ProviderId::Ollama, &request())
        .await
    {
        Err(Error::SchemaViolation { errors }) => println!("rejected untrusted answer: {errors:?}"),
        other => panic!("expected a schema violation, got {other:?}"),
    }
    Ok(())
}
