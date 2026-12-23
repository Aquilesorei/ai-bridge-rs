# Contributing

Thanks for helping. Keep changes small and focused.

## Ground rules

* **No live AI requests in tests or CI.** Use the mock HTTP server (`src/http.rs`) and mock
  executables already used by the provider tests. Never commit real keys, tokens, prompts from
  real accounts, or captured live responses containing personal data.
* **Never access someone's credentials.** Tests must not read `~/.claude`, `~/.codex`, ChatGPT token
  files or API-key environment variables.
* No logging of prompts, responses or credentials. The crate has no logging by design.
* Unsupported options must fail with `Error::Unsupported`, never be dropped silently.
* Anything that could repeat a billable request must stay opt-in.
* Do not promise provider behavior you have not verified; put unverified items in `PROVIDERS.md`.

## Setup

Rust 1.89 or newer (edition 2024).

```sh
git clone https://github.com/Aquilesorei/ai-bridge-rs
cd ai-bridge-rs
```

## Checks (same as CI)

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
scripts/check-features.sh        # each provider feature alone, warnings denied
```

New provider code goes behind its own Cargo feature; `cargo check --no-default-features` and each
single feature must stay warning-free.

## Pull requests

* One topic per PR; explain the why. Add or update tests and docs (`README.md`, `PROVIDERS.md`,
  `CHANGELOG.md` under an "Unreleased" heading).
* Security problems: do not open an issue. See [SECURITY.md](SECURITY.md).
* Contributions are licensed under the [MIT License](LICENSE), the same as the project.
