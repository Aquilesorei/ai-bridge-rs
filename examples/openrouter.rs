//! OpenRouter provider. Prints capabilities and availability (no prompt is sent).
//! Set AI_BRIDGE_LIVE=1 to send one real request, which may use your quota or bill you.
//!
//! cargo run --example openrouter --features openrouter

use ai_bridge::{Client, Provider, Request};

#[tokio::main]
async fn main() -> ai_bridge::Result<()> {
    use ai_bridge::{SecretString, providers::openrouter::OpenRouter};
    let key = SecretString::from_env("OPENROUTER_API_KEY").expect("set OPENROUTER_API_KEY");
    let provider = OpenRouter::with_options(
        key,
        OpenRouter::DEFAULT_BASE,
        None,
        true,
        Default::default(),
    )?;
    println!("capabilities: {:#?}", provider.capabilities());
    println!("availability: {:?}", provider.availability().await);
    if std::env::var_os("AI_BRIDGE_LIVE").is_none() {
        println!("dry run: set AI_BRIDGE_LIVE=1 to send a request");
        return Ok(());
    }
    let id = provider.id();
    let client = Client::builder().provider(provider).build();
    let reply = client
        .generate(
            id,
            &Request::new("Reply with the single word: pong").model("openrouter/free"),
        )
        .await?;
    println!("{} (usage: {:?})", reply.text, reply.usage);
    Ok(())
}
