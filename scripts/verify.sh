#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> cargo fmt --check"
cargo fmt --check

echo "==> cargo check --locked --workspace"
cargo check --locked --workspace

echo "==> cargo clippy"
cargo clippy -p morpheus-runtime -p morpheus-cli --all-targets --no-deps -- -D warnings

echo "==> cargo test --workspace"
env -u MORPHEUS_DISPATCH_DEPTH -u MORPHEUS_LIVE_CHILD cargo test --workspace

echo "==> cargo test -p morpheus-cli --test registry"
cargo test -p morpheus-cli --test registry

echo "==> cargo build --release --locked -p morpheus-cli"
cargo build --release --locked -p morpheus-cli

if [[ -n "${MORPHEUS_GATE_CMD:-}" ]]; then
    echo "==> external gate ($MORPHEUS_GATE_CMD)"
    env -u MORPHEUS_DISPATCH_DEPTH -u MORPHEUS_LIVE_CHILD bash -c "$MORPHEUS_GATE_CMD"
elif command -v morpheus-gate >/dev/null 2>&1; then
    echo "==> external gate (morpheus-gate)"
    env -u MORPHEUS_DISPATCH_DEPTH -u MORPHEUS_LIVE_CHILD morpheus-gate
fi
