#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
IMAGE_TAG="sims1-r36h-aarch64-build:latest"
CACHE_VOL="sims1-cargo-cache"

docker run --rm \
    -v "$REPO_ROOT:/work" \
    -v "$CACHE_VOL:/cargo-cache" \
    -e RUSTUP_HOME=/cargo-cache/rustup \
    -e CARGO_TARGET_DIR=/cargo-cache/target \
    -w /work/crates/native-host \
    "$IMAGE_TAG" bash -c '
set -euo pipefail
export PATH="/usr/local/cargo/bin:$PATH"
mkdir -p /cargo-cache/registry /cargo-cache/git
rm -rf /usr/local/cargo/registry /usr/local/cargo/git
ln -s /cargo-cache/registry /usr/local/cargo/registry
ln -s /cargo-cache/git /usr/local/cargo/git

cargo test --profile release-fast --bin sims-native-host "$@"
' -- "$@"
