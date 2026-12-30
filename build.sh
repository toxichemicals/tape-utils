#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "$0")" && pwd)"
cd "$ROOT"
mkdir -p builds

# Build the Rust tapepack package builder without needing tapepack installed.
cargo build --release --manifest-path tapepack/Cargo.toml

# Build the Crystal tape package manager.
(
  cd tape
  shards install
  crystal build --release tape.cr -o "$ROOT/builds/tape"
)
install -m755 tapepack/target/release/tapepack builds/tapepack
printf 'Built tools in %s/builds\n' "$ROOT"
