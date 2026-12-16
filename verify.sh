#!/bin/sh
# One entry point for the workspace law.
#   ./verify.sh inspect   -> print contracts.inspect
#   ./verify.sh           -> edges + contract snapshot + clippy + tests
set -eu

ROOT="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
cd "$ROOT"

if [ "${1:-}" = "inspect" ]; then
    exec cat contracts.inspect
fi

cargo xtask verify
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
echo "verify ok"
