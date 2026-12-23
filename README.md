# ai-bridge

One async Rust API over several AI back ends: ChatGPT sign-in, the OpenAI API, Claude Code CLI,
Codex CLI, Ollama, Gemini and OpenRouter. Application-independent: no GUI framework, no
database, no telemetry, no background tasks.

> **Status: 0.1.0.** The test suite runs against mock servers and mock executables, not live
> services. See [Provider notes](PROVIDERS.md#unverified-behavior) for what has
> not been checked against the real providers, especially the subscription-based ones.

Repository: <https://github.com/Aquilesorei/ai-bridge-rs> · crate `ai-bridge` · import `ai_bridge`
· minimum Rust **1.89** (edition 2024).

## Installation

Not published on crates.io. Add it as a Git dependency and enable only the providers you need:

```toml
[dependencies]
ai-bridge = { git = "https://github.com/Aquilesorei/ai-bridge-rs", tag = "v0.1.0", features = ["ollama", "gemini"] }
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
```

Pin a `tag` or `rev`; a `branch` can change under you. A local checkout also works:
`ai-bridge = { path = "../ai-bridge-rs", ... }`.

### Feature flags

`default = []`: with no features you get only the core types (`Client`, `Request`, `Error`,
schema validation, credential stores). Each provider is opt-in and pulls in only what it needs.

| Feature | Provider | Extra dependencies |
|---|---|---|
| `chatgpt` | ChatGPT (OAuth sign-in) | reqwest, ring, base64, httparse, uuid |
| `openai` | OpenAI API | reqwest |
| `openrouter` | OpenRouter API | reqwest |
| `gemini` | Google Gemini API | reqwest |
| `ollama` | Ollama (local) | reqwest |
| `claude` | Claude Code CLI (`claude -p`) | tempfile (no HTTP stack) |
| `codex` | Codex CLI (`codex exec`) | tempfile (no HTTP stack) |
| `full` | all of the above | all of the above |

Other feature names in `Cargo.toml` (`http`, `rest`, `sse`, `cli`, ...) are internal building
blocks. Do not enable them directly; they may change without notice.

## Providers at a glance

| Provider | Auth | Billing class | Streaming |
|---|---|---|---|
| ChatGPT | browser OAuth (PKCE), your own `app_id` + credential store | subscription | yes |
| OpenAI API | API key | metered (per token) | yes |
| Claude Code CLI | the installed `claude` CLI's own login | subscription (see note) | no |
| Codex CLI | the installed `codex` CLI's own login | subscription (see note) | no |
| Ollama | none; loopback/private addresses only | local | yes |
| Gemini API | API key(s), rotated | metered | yes |
| OpenRouter API | API key | metered | yes |

Full per-capability matrix: [PROVIDERS.md](PROVIDERS.md).

### Authentication requirements

* **API-key providers** (OpenAI, Gemini, OpenRouter): you pass the key (`SecretString`). The
  crate never reads environment variables on its own and never logs keys.
* **CLI providers** (Claude, Codex): the CLI must be installed and already logged in. This crate
  does not log in for you and does not read the CLI's credentials. By default it removes API-key
  variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, ...) from the child process so the CLI uses
  its login; set `allow_api_key_env` to opt into API billing.
* **ChatGPT**: you provide a stable `app_id`, a display name and a `CredentialStore`. Call
  `sign_in` once; tokens are stored under your `app_id`. Applications never share credentials.
* **Ollama**: a running local server. Never started or stopped by this crate.

### Billing and subscription considerations

* Every provider has a billing class: `Local`, `Subscription` or `Metered`. Metered providers
  charge per token; **a loop or retry can cost real money.**
* Nothing falls back to another provider unless you build a `Fallback`. Falling back from a
  subscription or local provider to a metered one additionally requires `.allow_metered()`.
* Retries are off by default and only repeat errors that cannot duplicate a billable request.
* **Subscription providers (ChatGPT, Claude Code, Codex) are not guaranteed to work.** Whether a
  given plan, account, automation use or third-party application is permitted is decided by the
  provider's terms, not by this crate, and can change at any time. Check the provider's current
  terms before using subscription access in an application you distribute. This crate gives no
  assurance of compatibility, quota or continued availability.
* Examples are dry runs unless you set `AI_BRIDGE_LIVE=1`, because live calls use quota or cost money.

## Usage

### Basic generation

```rust
use ai_bridge::{providers::ollama::{Ollama, OllamaSettings}, Client, ProviderId, Request};

#[tokio::main]
async fn main() -> ai_bridge::Result<()> {
    let client = Client::builder()
        .provider(Ollama::new(OllamaSettings::default())?)
        .build();
    let reply = client
        .generate(ProviderId::Ollama, &Request::new("Say hi").model("llama3"))
        .await?;
    println!("{}", reply.text);
    Ok(())
}
```

`Request` also supports `.system(..)`, multi-turn via `Request::conversation(..)`,
`.reasoning(..)`, `.temperature(..)`, `.max_output_tokens(..)`, `.timeout(..)` and
`.cancel_token(..)`. An option the chosen provider cannot honor fails with `Error::Unsupported`;
it is never silently dropped.

### Structured JSON generation

Pass a JSON Schema. It is enforced natively where the provider supports it and **always validated
locally** before you receive it. Output that does not match yields `Error::SchemaViolation`.

```rust
use ai_bridge::{providers::gemini::Gemini, Client, ProviderId, Request, SecretString};
use serde::Deserialize;

#[derive(Deserialize)]
struct Pick { priority: u8 }

# async fn demo() -> ai_bridge::Result<()> {
let key = SecretString::from_env("GEMINI_API_KEY").expect("GEMINI_API_KEY not set");
let client = Client::builder().provider(Gemini::new(key)?).build();

let request = Request::new("Rank this task: fix the login bug")
    .system("You are an ops assistant")
    .schema(serde_json::json!({
        "type": "object",
        "required": ["priority"],
        "additionalProperties": false,
        "properties": { "priority": { "type": "integer", "minimum": 1, "maximum": 5 } }
    }));

let (pick, response): (Pick, _) = client.generate_json(ProviderId::Gemini, &request).await?;
println!("priority {} (usage: {:?})", pick.priority, response.usage);
# Ok(()) }
```

`generate_value` returns the validated `serde_json::Value` instead. Local validation implements a
documented subset of JSON Schema and fails closed on keywords it does not understand
(see `schema::validate`). A runnable offline version: `examples/structured_priorities.rs`.

### Streaming

```rust
# use ai_bridge::*;
# async fn demo(client: Client) -> Result<()> {
let mut sink = |delta: &str| print!("{delta}");
let response = client
    .stream(ProviderId::Ollama, &Request::new("Tell me a story").model("llama3"), &mut sink)
    .await?;
println!("\n[{:?}]", response.finish);
# Ok(()) }
```

Limitations:

* **Claude Code CLI and Codex CLI do not stream** in this crate. `stream` on them returns
  `Error::Unsupported`; use `generate`.
* Streaming requests are **never retried** (a partial answer cannot be replayed).
* The sink receives raw text deltas. With a schema, the complete text is validated only after the
  stream ends, so partial output can be invalid until then.
* The sink is a synchronous `&mut dyn FnMut(&str) + Send`; there is no `Stream` type.
* Per-event and total size limits apply (`Config { limits, .. }`); exceeding them is an error.

### Error handling

`Error` is `#[non_exhaustive]`; match on the variant, never the message. Messages never contain
prompts, responses or credentials.

```rust
# use ai_bridge::*;
# async fn demo(client: Client, request: Request) {
match client.generate(ProviderId::OpenAi, &request).await {
    Ok(reply) => println!("{}", reply.text),
    Err(Error::RateLimited { retry_after, .. }) => eprintln!("slow down: {retry_after:?}"),
    Err(Error::Auth { .. }) => eprintln!("check credentials / login"),
    Err(Error::QuotaExceeded { .. }) => eprintln!("plan or billing quota exhausted"),
    Err(Error::SchemaViolation { errors }) => eprintln!("bad model output: {errors:?}"),
    Err(Error::Timeout { .. }) => eprintln!("timed out; the provider may still have processed it"),
    Err(e) => eprintln!("failed: {e}"),
}
# }
```

`Error::is_retry_safe()` and `Error::allows_fallback()` say whether repeating or re-routing could
duplicate a billable request.

### Opt-in retry and fallback

```rust
# use ai_bridge::*;
# async fn demo(ollama: impl Provider + 'static, request: Request) -> Result<()> {
let client = Client::builder()
    .provider(ollama)
    .retry(RetryPolicy::bounded(3))             // default policy never retries
    .build();
let plan = Fallback::first(ProviderId::Ollama, Some("llama3"))
    .then(ProviderId::Gemini, None)
    .allow_metered();                            // required to fall back to a paid provider
let reply = client.generate_with_fallback(&plan, &request).await?;
println!("{} (tried first: {:?})", reply.text, reply.fallbacks_tried);
# Ok(()) }
```

### ChatGPT sign-in (subscription)

```rust
use std::sync::Arc;
use ai_bridge::{providers::chatgpt::{ChatGpt, ChatGptSettings}, Client, FileStore};

# async fn demo() -> ai_bridge::Result<()> {
let store = Arc::new(FileStore::new("/path/to/your/app/data", "my-app")?);
let chatgpt = ChatGpt::new(ChatGptSettings::new("my-app", "My App", store))?;
chatgpt.sign_in(None).await?;                    // opens the browser once
let client = Client::builder().provider(chatgpt).build();
# Ok(()) }
```

See `examples/chatgpt.rs` and the caveats in [PROVIDERS.md](PROVIDERS.md).

## Examples

Every example is a **dry run** (capabilities and availability, no prompt sent) unless
`AI_BRIDGE_LIVE=1` is set.

```sh
cargo run --example ollama     --features ollama      # OLLAMA_MODEL=... AI_BRIDGE_LIVE=1
cargo run --example openai     --features openai      # OPENAI_API_KEY
cargo run --example openrouter --features openrouter  # OPENROUTER_API_KEY
cargo run --example gemini     --features gemini      # GEMINI_API_KEY
cargo run --example claude     --features claude
cargo run --example codex      --features codex
cargo run --example chatgpt    --features chatgpt -- sign-in
cargo run --example structured_priorities --features ollama  # offline validated JSON demo
```

## Development

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
scripts/check-features.sh     # every feature alone, warnings denied
```

CI runs these without credentials or network access to any AI service. See
[CONTRIBUTING.md](CONTRIBUTING.md), [ARCHITECTURE.md](ARCHITECTURE.md),
[SECURITY.md](SECURITY.md) and [CHANGELOG.md](CHANGELOG.md).

## License

Licensed under the [MIT License](LICENSE).
