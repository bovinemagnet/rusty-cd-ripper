#!/usr/bin/env bash
set -euo pipefail

# Reproducible release verification & checksum generation script (PRD §7 Delivery, A12).
echo "==> 1. Checking formatting"
cargo fmt --all -- --check

echo "==> 2. Running strict clippy across all targets"
cargo clippy --workspace --all-targets --locked -- -D warnings

echo "==> 3. Running default feature test suite"
cargo test --workspace --locked

echo "==> 4. Running optional mp3 feature test suite"
cargo test --workspace --features rcr-app/mp3 --locked

echo "==> 5. Running optional accuraterip-online feature test suite"
cargo test --workspace --features rcr-app/accuraterip-online --locked

echo "==> 6. Verifying single GPUI version in dependency tree"
cargo tree -p rcr-desktop -i gpui

echo "==> 7. Building release CLI and desktop binaries"
cargo build --release --locked -p rcr-cli -p rcr-desktop

echo "==> 8. Generating SHA-256 package checksums"
if command -v shasum >/dev/null 2>&1; then
  shasum -a 256 target/release/rcr target/release/rcr-desktop
elif command -v sha256sum >/dev/null 2>&1; then
  sha256sum target/release/rcr target/release/rcr-desktop
fi

echo "==> All release verification checks passed."
