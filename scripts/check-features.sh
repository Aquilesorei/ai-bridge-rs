#!/bin/sh
# Compile every feature in isolation and the full set, with and without tests.
# Usage: scripts/check-features.sh
set -eu
cd "$(dirname "$0")/.."
run() { echo "== cargo check $*"; cargo check -q "$@"; }
run --no-default-features
for f in chatgpt openai claude codex ollama gemini openrouter; do
    run --no-default-features --features "$f" --lib
    RUSTFLAGS="-D warnings" run --no-default-features --features "$f" --lib
done
run --no-default-features --features "openai,claude" --lib
run --no-default-features --features "chatgpt,ollama,gemini" --lib
run --all-features --all-targets
echo "== cargo test --no-default-features"; cargo test -q --no-default-features
echo "feature matrix OK"
