//! ChatGPT subscription provider with this example's *own* identity and credential store.
//!
//!   cargo run --example chatgpt --features chatgpt            # show saved accounts
//!   cargo run --example chatgpt --features chatgpt -- sign-in # browser sign-in
//!   cargo run --example chatgpt --features chatgpt -- sign-out <account-id>
//!   AI_BRIDGE_LIVE=1 cargo run --example chatgpt --features chatgpt -- ask <model>
//!
//! Credentials live in `$XDG_DATA_HOME/ai-bridge-example/chatgpt-example/` (mode 0600).

use std::sync::Arc;

use ai_bridge::{
    Client, FileStore, Provider, Request,
    providers::chatgpt::{ChatGpt, ChatGptSettings, UrlOpener},
};

#[tokio::main]
async fn main() -> ai_bridge::Result<()> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/share"))
        })
        .expect("no data directory")
        .join("ai-bridge-example");
    let store = Arc::new(FileStore::new(data, "chatgpt-example")?);
    let mut settings = ChatGptSettings::new("chatgpt-example", "ai-bridge example", store);
    // Headless friendly: print the URL, then also try the system browser.
    let system = UrlOpener::system();
    settings.opener = UrlOpener::new(move |url| {
        println!("Opening your browser. If nothing happens, open this URL:\n{url}");
        system.open(url)
    });
    let chatgpt = ChatGpt::new(settings)?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("sign-in") => println!("signed in: {:?}", chatgpt.sign_in(None).await?),
        Some("sign-out") => println!(
            "{:?}",
            chatgpt.sign_out(args.get(1).expect("account id")).await?
        ),
        Some("ask") if std::env::var_os("AI_BRIDGE_LIVE").is_some() => {
            let model = args.get(1).expect("model id").clone();
            let client = Client::builder().provider(chatgpt).build();
            let reply = client
                .generate(
                    ai_bridge::ProviderId::ChatGpt,
                    &Request::new("Reply with the single word: pong").model(model),
                )
                .await?;
            println!("{} (usage: {:?})", reply.text, reply.usage);
        }
        _ => {
            println!("accounts: {:#?}", chatgpt.accounts().await?);
            println!("availability: {:?}", chatgpt.availability().await);
        }
    }
    Ok(())
}
