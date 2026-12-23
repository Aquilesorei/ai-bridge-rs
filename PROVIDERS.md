# Providers

Legend: ✅ native · ◐ emulated by the bridge · ❌ refused with `Error::Unsupported`.
Check at runtime with `client.capabilities(id)`.

| | ChatGPT | OpenAI | Claude CLI | Codex CLI | Ollama | Gemini | OpenRouter |
|---|---|---|---|---|---|---|---|
| Billing class | subscription | metered | subscription | subscription | local | metered | metered |
| Streaming | ✅ | ✅ | ❌ | ❌ | ✅ | ✅ | ✅ |
| Structured output (native) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| System instructions | ✅ | ✅ | ✅ | ◐ (prompt prefix) | ✅ | ✅ | ✅ |
| Multi-turn | ✅ | ✅ | ◐ (transcript) | ◐ (transcript) | ✅ | ✅ | ✅ |
| Reasoning effort | ✅ | ✅ (≠`max`) | ✅ (≥`low`) | ✅ (`minimal`–`xhigh`) | ◐ (model must support `think`) | ✅ (Gemini 2.5/3) | ✅ (≠`max`) |
| Temperature | ❌ | ✅ | ❌ | ❌ | ✅ | ✅ | ✅ |
| Max output tokens | ❌ | ✅ | ❌ | ❌ | ✅ | ✅ | ✅ |
| Model listing | ✅ | ✅ | ❌ | ❌ | ✅ (local, chat-capable) | ✅ | ✅ |
| Token usage | ✅ | ✅ | ✅ | ❌ | ✅ | ✅ | ✅ |

## Unverified behavior

The test suite uses mock servers and mock executables; nothing here has been checked against the
live services. Verify each item with your own account before relying on it.

1. **ChatGPT OAuth** (`chatgpt`): dynamic client registration, scopes, the consent-screen name,
   the token, refresh and revoke endpoints, and the `/v1/responses` and `/v1/models` response
   shapes are implemented from observed behavior, not from published documentation. Whether
   your application may use this sign-in flow with a given plan is determined by OpenAI's terms.
   Endpoints may change or be withdrawn, and no subscription compatibility is guaranteed.
   An `earliest_refresh_at` given as an RFC 3339 string is not parsed (numeric values are);
   tokens are then renewed 60 s before expiry.
2. **Claude Code CLI**: the flags `-p --output-format json --tools "" --no-session-persistence
   --disable-slash-commands --setting-sources "" --system-prompt --json-schema --model --effort`
   were checked against `claude --help`, not exercised. The `--effort` value mapping and the
   exact wording of login and quota failures (matched by substring) are unverified.
3. **Codex CLI**: `exec`, `--sandbox read-only`, `--skip-git-repo-check`, `--ephemeral`,
   `--color never`, `-C`, `-o`, `--output-schema`, `-m` and the stdin prompt (`-`) were checked
   against `codex exec --help`, not exercised. `-c model_reasoning_effort="…"` is marked
   deprecated there and will need replacing. Auth and quota failures are matched by substring.
4. **Gemini**: the `thinkingConfig` mapping (`thinkingLevel` for `gemini-3*`, `thinkingBudget`
   for `gemini-2.5*`) and the default model `gemini-3-flash-preview` may be out of date. Model
   names change often; pass your own.
5. **OpenAI / OpenRouter**: standard Chat Completions. Accepted `reasoning_effort` values depend
   on the model. OpenRouter `provider.max_price` and `require_parameters` are unverified.
6. **Ollama**: `think` handling depends on the server version's `/api/show` metadata.

## Provider notes

* **ChatGPT.** Construct with your own `app_id`, `display_name` and a `CredentialStore`.
  `sign_in` opens the browser through `UrlOpener` (default: platform opener; supply your own to print
  the URL). Accounts: `accounts`, `select_account`, `sign_in(Some(id))` (re-authorize, same identity
  required), `sign_out` (revokes remotely; `SignOut::LocalOnly` if unconfirmed). Plan usage needs
  both scopes `resource.invoke` and `chatgpt.tokens.use.direct`; without them requests fail with
  `Error::Auth` *before* any network call.
* **Claude / Codex.** Binary discovery: explicit path → `PATH` → `~/.local/bin` → `~/.cargo/bin`.
  `availability()` runs `--version` only. Run in an empty temp directory with tools/filesystem
  restricted as described in SECURITY.md. `allow_api_key_env` opts into API-key billing.
* **Ollama.** Never started, pulled or unloaded by this crate. Cloud-routed models are refused.
* **Gemini.** Several keys rotate (`KeyPool`): a rate-limited key rests for `Retry-After`; a key
  Google rejects is dropped; only *rejected* requests are re-sent to the next key.
* **OpenRouter.** `free_only` mode requires a `:free` model (or `openrouter/free`) and sends
  `max_price: 0`.
