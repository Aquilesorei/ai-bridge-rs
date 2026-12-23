//! Gemini provider. Prints capabilities and availability (no prompt is sent).
//! Set AI_BRIDGE_LIVE=1 to send one real request, which may use your quota or bill you.
//!
//! cargo run --example gemini --features gemini

use ai_bridge::{Client, Provider, Request};

#[tokio::main]
async fn main() -> ai_bridge::Result<()> {
    use ai_bridge::{SecretString, providers::gemini::Gemini};
    let key = SecretString::from_env("GEMINI_API_KEY").expect("set GEMINI_API_KEY");
    let provider = Gemini::new(key)?;
    println!("capabilities: {:#?}", provider.capabilities());
    println!("availability: {:?}", provider.availability().await);
    if std::env::var_os("AI_BRIDGE_LIVE").is_none() {
        println!("dry run: set AI_BRIDGE_LIVE=1 to send a request");
        return Ok(());
    }
    let id = provider.id();
    let client = Client::builder().provider(provider).build();
    let reply = client
        .generate(id, &Request::new("Reply with the single word: pong"))
        .await?;
    println!("{} (usage: {:?})", reply.text, reply.usage);
    Ok(())
}
