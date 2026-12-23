# Security and privacy

## Guarantees and where they are tested

| Property | Mechanism | Test |
|---|---|---|
| No credential logging | the crate has no logging; `SecretString` has a redacting `Debug`; provider errors strip URLs and the active key | `http_tests::openai::maps_http_failures…`, `credentials::secrets_do_not_debug_print` |
| No prompt/response logging | none exists; errors carry provider codes and clipped (≤300 chars) provider messages only | same |
| No silent billing switch | `Billing` classes; `Fallback` skips metered steps without `allow_metered()`; CLI children get `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `OPENAI_API_KEY`, `CODEX_API_KEY` removed unless `allow_api_key_env`; ChatGPT never uses an API key | `tests/client.rs::fallback…`, `claude::…without_metered_env`, `chatgpt::subscription_authorization…` |
| Untrusted output | every schema'd answer is parsed and validated locally; unsupported schema keywords fail closed | `schema::tests`, `tests/client.rs::structured_output…` |
| Bounded sizes | `Limits`: response bytes, stream event bytes, prompt bytes; CLI stdout capped (child killed) | `openai::rejects_refusals…oversized`, `claude::oversized_output…`, `streaming::tests` |
| Credential isolation | credentials are namespaced by `app_id` (directory *and* store key); no default path; nothing reads another app's storage | `chatgpt::applications_cannot_see_each_others_accounts`, `credentials::file_store…isolates` |
| Private storage | `FileStore`: dir `0700`, files `0600`, atomic replace, rejects symlinks/hard links/loose modes | `credentials::file_store_*` |
| OAuth hardening | PKCE S256, state checked before anything else, nonce + audience + issuer + expiry + RS256 signature on the identity token, loopback callback checks the `Host` header, advertised endpoints must share the issuer origin, subject must match when re-authorizing | `chatgpt::auth::tests`, `chatgpt::tests::full_sign_in…`, `sign_in_rejects_forged_state…` |
| Transport | cloud endpoints must be `https` (loopback `http` allowed for tests/proxies), no redirects are followed, no credentials in URLs; Gemini key travels in a header, never the query | `openai::lists_models_and_validates_base_urls`, `gemini::builds_requests…` |
| Local-only Ollama | loopback/private addresses only, proxies disabled | `ollama::only_local_addresses…` |
| CLI containment | argv vector (no shell), empty scratch cwd, Claude `--tools ""`, no sessions/slash commands/settings, Codex `--sandbox read-only --ephemeral`, children killed on cancel/timeout | `claude::runs_restricted…`, `claude::cancellation_kills…`, `codex::runs_exec_read_only…` |
| Never run model output | the crate never executes, evals or shells out with model text; it is returned as data | by construction (see `cli.rs`) |
| No telemetry, no mandatory services | none present | — |

## Your responsibilities

* Treat `Response::text` as untrusted data. Validate before acting on it.
* Provider error *messages* may echo fragments of your input. They are clipped, but do not forward
  them to untrusted parties verbatim.
* **Windows:** `FileStore` relies on ACL inheritance of the chosen directory and does not encrypt
  (it does not use DPAPI). Implement `CredentialStore` over the Windows Credential Manager or DPAPI.
* **System keyrings:** implement `CredentialStore` (four async methods). `lock` must serialize
  refresh-token rotation; in-process mutex is enough when only one process uses the account.
* Give every application its own `app_id`, display name and store location. Do **not** point an
  application at another application's credential directory.
* Retries and fallback are opt-in; enabling them accepts the duplicate-request semantics documented
  on `Error::is_retry_safe` / `Error::allows_fallback`.

## Reporting

Report vulnerabilities privately through GitHub: repository **Security → Report a vulnerability**
(<https://github.com/Aquilesorei/ai-bridge-rs/security/advisories/new>). Do not open a public
issue for a security problem, and never paste real credentials, tokens or prompts into a report.
