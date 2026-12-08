#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
IMAGE_TAG="sims1-r36h-aarch64-build:latest"
CACHE_VOL="sims1-cargo-cache"

FAST_MODE=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --fast)
            FAST_MODE=1
            shift
            ;;
        -h|--help)
            echo "Usage: $0 [--fast]"
            echo "  (default)  Build with --release (lto=thin) for R36H FPS benchmarks & releases."
            echo "  --fast     Build with --profile release-fast (lto=false) for quick R36H dev/debug iterations."
            exit 0
            ;;
        *)
            echo "[build-aarch64] Unknown argument: $1 (use --fast or --help)" >&2
            exit 2
            ;;
    esac
done

if [ "$FAST_MODE" -eq 1 ]; then
    CARGO_PROFILE_ARGS="--profile release-fast"
    TARGET_SUBDIR="release-fast"
    PROFILE_LABEL="release-fast (lto=false, dev/debug only)"
    echo "[build-aarch64] WARNING: --fast disables LTO (dev/debug only — use default --release for FPS benchmarks & releases)"
else
    CARGO_PROFILE_ARGS="--release"
    TARGET_SUBDIR="release"
    PROFILE_LABEL="release (lto=thin)"
fi

echo "[build-aarch64] Building cross-compile Docker image ($IMAGE_TAG)..."
docker build -f "$SCRIPT_DIR/Dockerfile.aarch64" -t "$IMAGE_TAG" "$SCRIPT_DIR"

echo "[build-aarch64] Cross-compiling sims-r36h.aarch64 (wasmtime 51 runtime-only, no Cranelift, lld linker, profile=$PROFILE_LABEL)..."
docker run --rm \
    -v "$REPO_ROOT:/work" \
    -v "$CACHE_VOL:/cargo-cache" \
    -e RUSTUP_HOME=/cargo-cache/rustup \
    -e CARGO_TARGET_DIR=/cargo-cache/target \
    -e CARGO_PROFILE_ARGS="$CARGO_PROFILE_ARGS" \
    -e TARGET_SUBDIR="$TARGET_SUBDIR" \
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
# shellcheck disable=SC2086
cargo build $CARGO_PROFILE_ARGS --no-default-features --target aarch64-unknown-linux-gnu --bin sims-native-host
T1=$(date +%s)
echo "[build-aarch64] Cargo build ($TARGET_SUBDIR) finished in $((T1 - T0))s (RUSTFLAGS=${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-none})"

OUT=/work/build_cache/sims-r36h.aarch64
cp "/cargo-cache/target/aarch64-unknown-linux-gnu/${TARGET_SUBDIR}/sims-native-host" "$OUT"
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
