#!/usr/bin/env bash
# Run the same workspace checks as CI before submitting a change.
# From the repository root, run `bash scripts/check.sh` in the development shell.

set -euo pipefail

repository_root="$(git rev-parse --show-toplevel)"
cd "$repository_root"

bash scripts/test-secret-scan.sh
bash scripts/scan-secrets.sh

python3 scripts/check-coding-style.py
if [[ "$(uname -s)" == Linux ]]; then
    bash scripts/test-linux-installer.sh
fi

cargo fmt --all --check
cargo check --locked --target wasm32-unknown-unknown -p rintawa-sdk
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --all-features --no-deps
