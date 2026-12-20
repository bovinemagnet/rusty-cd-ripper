#!/usr/bin/env bash
set -euo pipefail

# Run from the repository root. Optional argument: a new package output parent.
# Python 3.11+ is required; override its command with RCR_PYTHON if necessary.
RCR_PYTHON="${RCR_PYTHON:-python3}"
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

echo "==> 7. Testing release package evidence and validation"
"$RCR_PYTHON" -m unittest discover -s scripts/tests -v

echo "==> 8. Building a native development package with dependency evidence"
package_dir=$("$RCR_PYTHON" scripts/package-release.py --output "${1:-target/packages}")

echo "==> 9. Verifying package checksums and running the packaged CLI smoke test"
"$RCR_PYTHON" scripts/verify-package.py "$package_dir"/*.zip --smoke

echo "==> Automated development-package checks passed: $package_dir"
echo "==> Manual release gates still apply; see docs/RELEASE.md."
