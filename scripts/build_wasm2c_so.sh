#!/usr/bin/env bash
# Build sharded wasm2c native shared library `build_cache/sims_guest.<arch>.so`
# from `build_cache/sims_guest.wasm` using `sims1-r36h-aarch64-build:latest` (or inside Docker).
#
# Features:
# - Uses `wasm2c --num-outputs=256 -n simsguest` (cached by SHA256 of sims_guest.wasm).
# - Patches ONLY the shard(s) matching `overrides/overrides.txt` for 0-FFI host-side C overrides.
# - Compiles all 256 shards in parallel with `clang -O2 -fPIC -fvisibility=hidden`
#   (strictly `-O2`, never `-O3`, to keep `.text` L1I-friendly on RK3326 Cortex-A35).
# - Caches all 256 `.o` files under `build_cache/wasm2c_obj/<arch>/` for ~3-8s incremental rebuilds.
# - Links with `ld.lld -shared` -> `build_cache/sims_guest.<arch>.so`.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
IMAGE_TAG="sims1-r36h-aarch64-build:latest"

ARCH="x86_64"
WASM_IN=""
OUT_SO=""
JOBS=""
CLEAN_OBJ=0
NUM_OUTPUTS=256

while [ "$#" -gt 0 ]; do
    case "$1" in
        --arch)
            ARCH="$2"
            shift 2
            ;;
        --wasm)
            WASM_IN="$2"
            shift 2
            ;;
        --out)
            OUT_SO="$2"
            shift 2
            ;;
        --jobs|-j)
            JOBS="$2"
            shift 2
            ;;
        --clean)
            CLEAN_OBJ=1
            shift
            ;;
        -h|--help)
            echo "Usage: $0 [--arch x86_64|aarch64] [--wasm PATH] [--out PATH] [--jobs N] [--clean]"
            exit 0
            ;;
        *)
            echo "[build_wasm2c_so] Unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

case "$ARCH" in
    x86_64|aarch64) ;;
    *)
        echo "[build_wasm2c_so] Unsupported --arch '$ARCH' (expected x86_64 or aarch64)" >&2
        exit 2
        ;;
esac

# If running on the host (no wasm2c in PATH), transparently re-exec inside Docker.
if ! command -v wasm2c >/dev/null 2>&1 || ! command -v clang >/dev/null 2>&1; then
    DOCKER_ARGS=(--arch "$ARCH")
    [ -n "$WASM_IN" ] && DOCKER_ARGS+=(--wasm "$WASM_IN")
    [ -n "$OUT_SO" ] && DOCKER_ARGS+=(--out "$OUT_SO")
    [ -n "$JOBS" ] && DOCKER_ARGS+=(--jobs "$JOBS")
    [ "$CLEAN_OBJ" -eq 1 ] && DOCKER_ARGS+=(--clean)
    exec docker run --rm \
        -v "$REPO_ROOT:/work" \
        -w /work \
        "$IMAGE_TAG" \
        bash /work/scripts/build_wasm2c_so.sh "${DOCKER_ARGS[@]}"
fi

WABT_ROOT="${WABT_ROOT:-/usr/local/wabt}"
WASM_IN="${WASM_IN:-$REPO_ROOT/build_cache/sims_guest.wasm}"
OUT_SO="${OUT_SO:-$REPO_ROOT/build_cache/sims_guest.${ARCH}.so}"
RAW_DIR="$REPO_ROOT/build_cache/wasm2c_src/raw"
PATCHED_DIR="$REPO_ROOT/build_cache/wasm2c_src/patched"
OBJ_DIR="$REPO_ROOT/build_cache/wasm2c_obj/${ARCH}"
OVERRIDES_TXT="$REPO_ROOT/overrides/overrides.txt"
GLUE_C="$REPO_ROOT/overrides/runtime/wasm2c_glue.c"
JOBS="${JOBS:-$(nproc)}"

if [ ! -f "$WASM_IN" ]; then
    echo "[build_wasm2c_so] ERROR: input WASM not found: $WASM_IN" >&2
    exit 1
fi

TOTAL_T0=$(date +%s)
mkdir -p "$RAW_DIR" "$PATCHED_DIR" "$OBJ_DIR"

# 1. Run `wasm2c --num-outputs=256 -n simsguest` only when sims_guest.wasm changes.
WASM_SHA="$(sha256sum "$WASM_IN" | awk '{print $1}')"
STAMP_FILE="$RAW_DIR/.wasm2c.stamp"
EXPECTED_STAMP="v1|simsguest|${NUM_OUTPUTS}|${WASM_SHA}"

if [ ! -f "$STAMP_FILE" ] || [ "$(cat "$STAMP_FILE" 2>/dev/null || true)" != "$EXPECTED_STAMP" ] || [ ! -f "$RAW_DIR/sims_guest.h" ]; then
    echo "[build_wasm2c_so] Running wasm2c --num-outputs=${NUM_OUTPUTS} -n simsguest on $(basename "$WASM_IN")..."
    rm -f "$RAW_DIR"/sims_guest*.c "$RAW_DIR"/sims_guest*.h
    T0=$(date +%s)
    wasm2c --num-outputs="$NUM_OUTPUTS" -n simsguest "$WASM_IN" -o "$RAW_DIR/sims_guest.c"
    T1=$(date +%s)
    printf '%s\n' "$EXPECTED_STAMP" > "$STAMP_FILE"
    echo "[build_wasm2c_so] wasm2c finished in $((T1 - T0))s"
else
    echo "[build_wasm2c_so] wasm2c raw shards cached (sha256=${WASM_SHA:0:12})"
fi

# 2. Patch ONLY hooked guest functions listed in `overrides/overrides.txt` + emit `sims_override_slots.h`.
python3 "$REPO_ROOT/scripts/patch_wasm2c_overrides.py" \
    --overrides "$OVERRIDES_TXT" \
    --raw-dir "$RAW_DIR" \
    --patched-dir "$PATCHED_DIR" \
    --prefix simsguest

# 3. Configure architecture-specific clang flags (strictly -O2, zero software bounds check).
if [ "$ARCH" = "aarch64" ]; then
    TARGET_FLAGS=(--target=aarch64-linux-gnu -mcpu=cortex-a35)
    STRIP_TOOL="aarch64-linux-gnu-strip"
    READELF_TOOL="aarch64-linux-gnu-readelf"
else
    TARGET_FLAGS=(--target=x86_64-linux-gnu)
    STRIP_TOOL="strip"
    READELF_TOOL="readelf"
fi

COMMON_CFLAGS=(
    "${TARGET_FLAGS[@]}"
    -O2
    -fPIC
    -fvisibility=hidden
    -std=gnu11
    -DNDEBUG
    -DWASM_RT_USE_MMAP=1
    -DWASM_RT_MEMCHECK_GUARD_PAGES=1
    -DWASM_RT_USE_SEGUE=0
    -DWASM_RT_STACK_EXHAUSTION_HANDLER=1
    -I"$WABT_ROOT/include"
    -I"$WABT_ROOT/share/wabt/wasm2c"
    -I"$REPO_ROOT/overrides/include"
    -I"$RAW_DIR"
    -I"$PATCHED_DIR"
    -Wno-unused-function
    -Wno-unused-variable
    -Wno-unused-parameter
    -Wno-tautological-constant-out-of-range-compare
)

FLAGS_STAMP="$OBJ_DIR/.cflags.stamp"
CURRENT_FLAGS="${COMMON_CFLAGS[*]}"
if [ "$CLEAN_OBJ" -eq 1 ] || [ ! -f "$FLAGS_STAMP" ] || [ "$(cat "$FLAGS_STAMP" 2>/dev/null || true)" != "$CURRENT_FLAGS" ]; then
    echo "[build_wasm2c_so] Cleaning object cache for ${ARCH}..."
    rm -f "$OBJ_DIR"/*.o
    printf '%s\n' "$CURRENT_FLAGS" > "$FLAGS_STAMP"
fi

# 4. Determine stale shards (comparing mtime against source, sims_guest.h, sims_guest-impl.h) and compile in parallel.
HDR_H="$RAW_DIR/sims_guest.h"
HDR_IMPL="$RAW_DIR/sims_guest-impl.h"
SLOTS_H="$PATCHED_DIR/sims_override_slots.h"
TYPES_H="$REPO_ROOT/overrides/include/sims_types.h"

BUILD_LIST=()
ALL_OBJS=()

for i in $(seq 0 $((NUM_OUTPUTS - 1))); do
    RAW_SRC="$RAW_DIR/sims_guest_${i}.c"
    SRC="$RAW_SRC"
    IS_PATCHED=0
    if [ -f "$PATCHED_DIR/sims_guest_${i}.c" ]; then
        SRC="$PATCHED_DIR/sims_guest_${i}.c"
        IS_PATCHED=1
    fi
    OBJ="$OBJ_DIR/sims_guest_${i}.o"
    ALL_OBJS+=("$OBJ")
    PREV_SRC="$(cat "${OBJ}.src" 2>/dev/null || true)"
    if [ ! -f "$OBJ" ] || [ "$PREV_SRC" != "$SRC" ] || [ "$SRC" -nt "$OBJ" ] || [ "$HDR_H" -nt "$OBJ" ] || [ "$HDR_IMPL" -nt "$OBJ" ] || { [ "$IS_PATCHED" -eq 1 ] && [ "$TYPES_H" -nt "$OBJ" ]; }; then
        BUILD_LIST+=("${SRC}|${OBJ}")
    fi
done

GLUE_OBJ="$OBJ_DIR/wasm2c_glue.o"
ALL_OBJS+=("$GLUE_OBJ")
if [ ! -f "$GLUE_OBJ" ] || [ "$GLUE_C" -nt "$GLUE_OBJ" ] || [ "$HDR_H" -nt "$GLUE_OBJ" ] || [ "$SLOTS_H" -nt "$GLUE_OBJ" ] || [ "$TYPES_H" -nt "$GLUE_OBJ" ]; then
    BUILD_LIST+=("${GLUE_C}|${GLUE_OBJ}")
fi

echo "[build_wasm2c_so] Compiling ${#BUILD_LIST[@]} / $((NUM_OUTPUTS + 1)) object(s) for ${ARCH} using ${JOBS} parallel jobs (clang -O2)..."
if [ "${#BUILD_LIST[@]}" -gt 0 ]; then
    T0=$(date +%s)
    export CLANG_FLAGS_SERIALIZED
    CLANG_FLAGS_SERIALIZED="$(printf '%s\n' "${COMMON_CFLAGS[@]}")"
    printf '%s\n' "${BUILD_LIST[@]}" | xargs -P "$JOBS" -I {} bash -c '
        set -euo pipefail
        pair="$1"
        src="${pair%%|*}"
        obj="${pair##*|}"
        mapfile -t cflags <<< "$CLANG_FLAGS_SERIALIZED"
        clang "${cflags[@]}" -c "$src" -o "${obj}.tmp"
        mv -f "${obj}.tmp" "$obj"
        echo "$src" > "${obj}.src"
    ' _ {}
    T1=$(date +%s)
    echo "[build_wasm2c_so] Compiled ${#BUILD_LIST[@]} object(s) in $((T1 - T0))s"
fi

# 5. Link all objects with `ld.lld -shared`.
echo "[build_wasm2c_so] Linking $(basename "$OUT_SO") with ld.lld..."
T0=$(date +%s)
mkdir -p "$(dirname "$OUT_SO")"
RSP_FILE="$OBJ_DIR/objects.rsp"
printf '%s\n' "${ALL_OBJS[@]}" > "$RSP_FILE"

clang "${TARGET_FLAGS[@]}" \
    -shared \
    -fuse-ld=lld \
    -Wl,-soname,"$(basename "$OUT_SO")" \
    -Wl,--build-id=none \
    "@$RSP_FILE" \
    -lm -lpthread \
    -o "${OUT_SO}.tmp"

"$STRIP_TOOL" --strip-unneeded "${OUT_SO}.tmp"
mv -f "${OUT_SO}.tmp" "$OUT_SO"
T1=$(date +%s)
TOTAL_T1=$(date +%s)

echo "=== $(basename "$OUT_SO") Verification ==="
ls -lh "$OUT_SO"
"$READELF_TOOL" -h "$OUT_SO" | grep -E "Class:|Machine:" || true
echo "--- Dynamic NEEDED ---"
"$READELF_TOOL" -d "$OUT_SO" | grep NEEDED || true
echo "--- Exported dynamic symbols ---"
"$READELF_TOOL" --dyn-syms -W "$OUT_SO" | awk '$4 == "FUNC" && $5 == "GLOBAL" && $7 != "UND" {print $8}' | sort
echo "--- Max GLIBC version required ---"
"$READELF_TOOL" --version-info "$OUT_SO" | grep -oE "GLIBC_[0-9]+\.[0-9]+" | sort -Vu | tail -n 5 || true
echo "[build_wasm2c_so] Done in $((TOTAL_T1 - TOTAL_T0))s (link=$((T1 - T0))s) -> $OUT_SO"
