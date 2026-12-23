//! Claude Code CLI provider. Prints capabilities and availability (no prompt is sent).
//! Set AI_BRIDGE_LIVE=1 to send one real request, which may use your quota or bill you.
//!
//! cargo run --example claude --features claude

use ai_bridge::{Client, Provider, Request};

#[tokio::main]
async fn main() -> ai_bridge::Result<()> {
    use ai_bridge::providers::claude::{Claude, ClaudeSettings};
    let provider = Claude::new(ClaudeSettings::default());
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
