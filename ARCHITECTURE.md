# Architecture

```
Client ──► Provider (trait) ──► HTTP (reqwest, rustls) | subprocess (claude / codex)
  │             ▲
  │             └─ capabilities(), availability(), models(), generate(), stream()
  ├─ preflight: request validation, prompt size limit, capability check  (never silent)
  ├─ guard:     timeout + CancellationToken around the provider future
  ├─ retry:     RetryPolicy, opt-in, retry-safe errors only
  ├─ fallback:  Fallback chain, caller built, metered steps need allow_metered()
  └─ finish:    parse + validate structured output locally
```

## Modules

| File | Role |
|---|---|
| `provider.rs` | `Provider` trait, `Request`, `Response`, `Usage`, `ProviderId`, `ModelInfo` |
| `capabilities.rs` | `Capabilities`, `Support`, `Billing`, request check |
| `client.rs` | `Client`, `Fallback`: the only place policy lives |
| `error.rs` | typed `Error`; helpers `is_retry_safe`, `allows_fallback` |
| `retry.rs` | bounded exponential backoff with jitter, honors `Retry-After` |
| `schema.rs` | `strict_schema`, `gemini_schema`, `validate` (JSON Schema subset, fails closed) |
| `streaming.rs` | `Sse` and `Ndjson` incremental decoders, bounded `Collector` |
| `credentials.rs` | `SecretString`, `CredentialStore` (+`FileStore`, `MemoryStore`), `KeyPool` |
| `config.rs` | `Limits`, `Timeouts` |
| `http.rs` (internal) | one reqwest client per provider, bounded bodies, status → `Error`, SSE read loop |
| `providers/openai_compat.rs` (internal) | Chat Completions wire format for OpenAI + OpenRouter |
| `providers/cli.rs` (internal) | shell-free, bounded, killable subprocess runner |
| `providers/chatgpt/` | `auth.rs` OAuth + JWT, `storage.rs` accounts on a `CredentialStore`, `mod.rs` provider |

## Decisions

* **Features gate code, not just dependencies.** `default = []`. reqwest/ring/base64/httparse/uuid
  are optional; CLI providers need no HTTP stack at all. Internal features (`http`, `rest`, `sse`,
  `checked-base`, `openai-compat`, `cli`) keep each provider feature free of dead code
  (`scripts/check-features.sh` compiles each alone with warnings denied).
* **Policy in `Client`, mechanics in providers.** Providers are thin and independently testable;
  timeouts, cancellation, retries, fallback and schema validation behave identically everywhere.
* **Cancellation safety.** Everything for a call runs inside one future. Dropping it closes the
  HTTP request or kills the child (`kill_on_drop`). The one exception is the ChatGPT refresh-token
  exchange, which is spawned so a cancelled caller cannot lose a rotated refresh token.
* **Refresh-token rotation.** `CredentialStore::lock` is held across *read → exchange → write*.
  `FileStore` uses an OS file lock (cross-process); `MemoryStore` a mutex (in-process). A keyring
  backend must provide its own lock.
* **No background activity.** No threads or tasks outlive a call (except `Client::detect`, which
  joins its own probes). Ollama is never started or unloaded for you.
* **Streaming API.** A `&mut dyn FnMut(&str) + Send` sink keeps the trait object-safe and avoids a
  `futures`/`Stream` dependency; the final `Response` is returned at the end.
* **Strict vs. local schema.** Providers get a strict-mode schema (all properties required, closed
  objects). Local validation uses *your* original schema, so optional fields stay optional.
* **Billing classes** (`Local`, `Subscription`, `Metered`) are part of `ProviderId`/`Capabilities`
  so policy code (fallback) can reason about cost without provider-specific knowledge.
