#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
IMAGE_TAG="sims1-r36h-aarch64-build:latest"
CACHE_VOL="sims1-cargo-cache"

echo "[build-aarch64] Building cross-compile Docker image ($IMAGE_TAG)..."
docker build -f "$SCRIPT_DIR/Dockerfile.aarch64" -t "$IMAGE_TAG" "$SCRIPT_DIR"

echo "[build-aarch64] Cross-compiling sims-r36h.aarch64 (wasmtime 51 runtime-only, no Cranelift, lld linker)..."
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

rustup target add aarch64-unknown-linux-gnu >/dev/null 2>&1 || true

# Build strictly with --no-default-features so Cranelift is excluded from target binary.
T0=$(date +%s)
cargo build --release --no-default-features --target aarch64-unknown-linux-gnu --bin sims-native-host
T1=$(date +%s)
echo "[build-aarch64] Cargo build finished in $((T1 - T0))s (RUSTFLAGS=${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-none})"

OUT=/work/build_cache/sims-r36h.aarch64
cp /cargo-cache/target/aarch64-unknown-linux-gnu/release/sims-native-host "$OUT"
aarch64-linux-gnu-strip --strip-unneeded "$OUT"

echo "=== ARM64 Binary Verification ==="
ls -lh "$OUT"
file "$OUT" || true
aarch64-linux-gnu-readelf -h "$OUT" | grep -E "Class:|Machine:"
echo "--- Dynamic NEEDED ---"
aarch64-linux-gnu-readelf -d "$OUT" | grep NEEDED
echo "--- Max GLIBC version required ---"
aarch64-linux-gnu-readelf --version-info "$OUT" | grep -oE "GLIBC_[0-9]+\.[0-9]+" | sort -Vu | tail -n 5
echo "--- Cranelift symbol check (must be 0) ---"
aarch64-linux-gnu-nm -D "$OUT" 2>/dev/null | grep -i cranelift | wc -l || true
strings "$OUT" | grep -i "cranelift_codegen" | wc -l || true
'

echo "[build-aarch64] Done -> $REPO_ROOT/build_cache/sims-r36h.aarch64"
