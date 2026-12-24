#!/usr/bin/env bash
# Local mirror of .github/workflows/ci.yml (Linux). Run before pushing a PR.
# Requires: cargo/rustfmt/clippy, node/npm, Xvfb, x11-utils and imagemagick.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "== repository lints =="
node scripts/lint.mjs

echo "== rustfmt =="
cargo fmt --all -- --check

echo "== clippy =="
cargo clippy --workspace --all-targets --all-features -- -D warnings

echo "== cargo test =="
cargo test --workspace

if [[ ! -d apps/desktop/node_modules ]]; then
  echo "== npm ci =="
  (cd apps/desktop && npm ci)
fi

echo "== frontend build + embedded debug binary =="
(cd apps/desktop && npm run build && npm run tauri build -- --debug --no-bundle)

echo "== headless desktop smoke (Xvfb) =="
scripts/smoke.sh target/debug/wren

echo "== ci: all checks passed =="
