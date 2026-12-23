# Changelog

All notable changes are documented here. Format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, minor versions may contain breaking changes.

## [0.1.0]

Initial release. Tests use mock servers and mock executables; see [PROVIDERS.md](PROVIDERS.md)
for behavior not checked against the live providers.

### Added
- `Client` policy layer: explicit provider choice, capability checks, prompt size limits,
  per-request timeout and cancellation, opt-in bounded retry, opt-in `Fallback` chain
  (metered fallback requires `allow_metered()`).
- Providers, one Cargo feature each (`default = []`, `full` enables all): `chatgpt` (OAuth,
  PKCE, per-application credentials), `openai`, `openrouter`, `gemini`, `ollama`, `claude`
  (Claude Code CLI), `codex` (Codex CLI).
- Structured output: JSON Schema is passed natively where supported and always validated locally
  (`generate_json`, `generate_value`, `schema::validate`).
- Streaming (`Client::stream`) for ChatGPT, OpenAI, Gemini, Ollama and OpenRouter; SSE and NDJSON
  decoders with size limits.
- Typed, non-exhaustive `Error` with `is_retry_safe` and `allows_fallback`.
- `CredentialStore` with `FileStore` (private permissions, OS file lock) and `MemoryStore`;
  `SecretString` with redacting `Debug`; `KeyPool` key rotation.
- Examples for every provider (dry run unless `AI_BRIDGE_LIVE=1`) and an offline structured-output demo.
- Documentation (README, ARCHITECTURE, PROVIDERS, SECURITY) and a CI workflow that needs no credentials.

### Known limitations
- Claude Code CLI and Codex CLI providers do not stream.
- Subscription-based providers (ChatGPT, Claude Code, Codex) may stop working or be restricted by
  their vendors; no compatibility is guaranteed.
- Not published to crates.io; install through a Git dependency.
- Minimum supported Rust version is 1.89.
