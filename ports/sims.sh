#!/bin/bash
# playOS / PortMaster Launch Script for The Sims 1: Complete Collection (R36H Native ARM64)
# Hardware: RK3326 (Cortex-A35, Mali-G31 MP2 GLES2, 640x480 IPS, 1 GB RAM)

set -u

SCRIPT_DIR="$(dirname "$(readlink -f "$0")")"
GAMEDIR="$SCRIPT_DIR/sims"
DATA_DIR="$GAMEDIR/gamedata"
SAVE_DIR="$GAMEDIR/saves"
LOG_FILE="$GAMEDIR/sims.log"

mkdir -p "$SAVE_DIR"
cd "$GAMEDIR" || exit 1

if [ ! -f "$DATA_DIR/Sims.exe" ] || [ ! -f "$DATA_DIR/UIGraphics/UIGraphics.far" ]; then
    echo "Missing The Sims 1 Complete Collection assets in $DATA_DIR" | tee "$LOG_FILE"
    echo "Copy Sims.exe, gimex.dll, ijl10.dll, GameData/, UIGraphics/, UserData*, ExpansionPack* into:" | tee -a "$LOG_FILE"
    echo "  $DATA_DIR" | tee -a "$LOG_FILE"
    sleep 4
    exit 1
fi

# R36H / playOS Mali-G31 KMSDRM + GLES2 + ALSA bindings
export SDL_VIDEODRIVER=kmsdrm
export SDL_AUDIODRIVER=alsa
export SDL_VIDEO_GL_DRIVER=libGLESv2.so
export SDL_VIDEO_EGL_DRIVER=libEGL.so
export SDL_VIDEO_KMSDRM_REQUIRE_DRM_MASTER=0

# Boost RK3326 CPU / Mali GPU / DRAM clocks during gameplay and restore on exit
SUDO="${ESUDO:-sudo}"
CLOCK_STATE=""
for gov in /sys/devices/system/cpu/cpufreq/policy*/scaling_governor \
           /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor \
           /sys/class/devfreq/*/governor; do
    [ -f "$gov" ] || continue
    old="$(cat "$gov" 2>/dev/null || true)"
    if [ -n "$old" ] && echo performance | $SUDO tee "$gov" >/dev/null 2>&1; then
        CLOCK_STATE="$CLOCK_STATE $gov=$old"
    fi
done
restore_clocks() {
    for entry in $CLOCK_STATE; do
        echo "${entry#*=}" | $SUDO tee "${entry%%=*}" >/dev/null 2>&1 || true
    done
}
trap restore_clocks EXIT

# Maximize free RAM before mmap-loading guest AOT binary
sync
echo 3 | $SUDO tee /proc/sys/vm/drop_caches >/dev/null 2>&1 || true

# Optional user config overrides (SIMS_LANG, SIMS_FILTER, SIMS_AUDIO_RATE, SIMS_CURSOR_SCALE, SIMS_CURSOR_SPEED, SIMS_SWAP_AB, SIMS_SHOW_FPS, SIMS_FPS_CAP, SIMS_FPS_CAP_MODE, SIMS_SPLASH_SECONDS, SIMS_FONT_BOOST, SIMS_PAN_MODE, SIMS_PAN_SPEED, SIMS_PAN_INVERT, SIMS_GPU_SMOOTH_PAN, SIMS_PAN_LOD, SIMS_ISO_CULL, SIMS_BACKEND)
SIMS_LANG="Thai"
SIMS_FILTER="linear"
SIMS_AUDIO_RATE="44100"
SIMS_CURSOR_SCALE="1.0"
SIMS_CURSOR_SPEED="480"
SIMS_CURSOR_SPEED_NORMAL="480"
SIMS_CURSOR_SPEED_FAST="640"
SIMS_SLOW_MOUSE_SPEED="224"
SIMS_SWAP_AB="auto"
SIMS_SHOW_FPS="0"
SIMS_FPS_CAP="20"
SIMS_FPS_CAP_MODE="guest"
SIMS_COLD_BOOT_MODE="smooth"
SIMS_PROFILE="0"
SIMS_SPLASH_SECONDS="10"
SIMS_SPLASH_SLIDE_MS="1800"
SIMS_SPLASH_HOLD_MS="1500"
SIMS_FONT_BOOST="0"
SIMS_PAN_MODE="smooth"
SIMS_PAN_SPEED="320"
SIMS_PAN_INVERT="1"
SIMS_GPU_SMOOTH_PAN="0"
SIMS_PAN_LOD="auto"
SIMS_ISO_CULL="1"
SIMS_BACKEND="auto"
SIMS_AUTO_DIALOG_MOUSE="1"
SIMS_DIALOG_MOUSE_RESTORE="0"
SIMS_EXIT_SNAP_FORCE="pick_family,create_family,create_sim"
SIMS_EXIT_SNAP_OTHER="off"
SIMS_GFX_SHADOWS="0"
SIMS_GFX_LIGHTING="0"
SIMS_GFX_TRANS_UI="0"
SIMS_GFX_TERRAIN="med"
SIMS_GFX_CHAR="low"
SIMS_GFX_PIP="0"
if [ -f "$GAMEDIR/sims.cfg" ]; then
    # shellcheck disable=SC1091
    source "$GAMEDIR/sims.cfg"
fi
export SIMS_SPLASH_SLIDE_MS SIMS_SPLASH_HOLD_MS

# Select guest backend binary:
#   "auto"     -> prefer sims_guest.aarch64.so (wasm2c native) if present, else sims_guest.aarch64.cwasm
#   "wasm2c"   -> force sims_guest.aarch64.so
#   "wasmtime" -> force sims_guest.aarch64.cwasm
GUEST_BIN="$GAMEDIR/sims_guest.aarch64.cwasm"
case "$SIMS_BACKEND" in
    wasm2c|so)
        GUEST_BIN="$GAMEDIR/sims_guest.aarch64.so"
        ;;
    wasmtime|cwasm)
        GUEST_BIN="$GAMEDIR/sims_guest.aarch64.cwasm"
        ;;
    *)
        if [ -f "$GAMEDIR/sims_guest.aarch64.so" ]; then
            GUEST_BIN="$GAMEDIR/sims_guest.aarch64.so"
        fi
        ;;
esac

# Migrate legacy warmboot_v1.snap -> warmboot.snap seamlessly on first launch
if [ -f "$SAVE_DIR/warmboot_v1.snap" ] && [ ! -f "$SAVE_DIR/warmboot.snap" ]; then
    mv "$SAVE_DIR/warmboot_v1.snap" "$SAVE_DIR/warmboot.snap"
fi

EXTRA_ARGS=()
if [ "$SIMS_SHOW_FPS" = "1" ] || [ "$SIMS_SHOW_FPS" = "true" ]; then
    EXTRA_ARGS+=(--show-fps)
fi
if [ "$SIMS_PROFILE" = "1" ] || [ "$SIMS_PROFILE" = "true" ]; then
    EXTRA_ARGS+=(--profile-boot)
fi
if [ "$SIMS_GPU_SMOOTH_PAN" = "0" ] || [ "$SIMS_GPU_SMOOTH_PAN" = "false" ]; then
    EXTRA_ARGS+=(--no-gpu-smooth-pan)
fi
if [ "$SIMS_ISO_CULL" = "0" ] || [ "$SIMS_ISO_CULL" = "false" ]; then
    EXTRA_ARGS+=(--no-iso-cull)
fi

echo "Launching The Sims 1 (R36H Native ARM64, guest=$(basename "$GUEST_BIN"))..." > "$LOG_FILE"
"$GAMEDIR/sims-r36h.aarch64" \
    --game-dir "$DATA_DIR" \
    --save-dir "$SAVE_DIR" \
    --guest "$GUEST_BIN" \
    --metadata "$GAMEDIR/sims_guest.meta.json" \
    --snapshot "$SAVE_DIR/warmboot.snap" \
    --splash-seconds "$SIMS_SPLASH_SECONDS" \
    --font-dir "$GAMEDIR/fonts" \
    --font-size-boost "$SIMS_FONT_BOOST" \
    --lang "$SIMS_LANG" \
    --filter "$SIMS_FILTER" \
    --audio-rate "$SIMS_AUDIO_RATE" \
    --cursor-scale "$SIMS_CURSOR_SCALE" \
    --cursor-speed "$SIMS_CURSOR_SPEED" \
    --cursor-speed-normal "$SIMS_CURSOR_SPEED_NORMAL" \
    --cursor-speed-fast "$SIMS_CURSOR_SPEED_FAST" \
    --slow-mouse-speed "$SIMS_SLOW_MOUSE_SPEED" \
    --swap-ab "$SIMS_SWAP_AB" \
    --pan-mode "$SIMS_PAN_MODE" \
    --pan-speed "$SIMS_PAN_SPEED" \
    --pan-invert "$SIMS_PAN_INVERT" \
    --pan-lod "$SIMS_PAN_LOD" \
    --fps-cap "$SIMS_FPS_CAP" \
    --fps-cap-mode "$SIMS_FPS_CAP_MODE" \
    --cold-boot-mode "$SIMS_COLD_BOOT_MODE" \
    --auto-dialog-mouse "$SIMS_AUTO_DIALOG_MOUSE" \
    --dialog-mouse-restore "$SIMS_DIALOG_MOUSE_RESTORE" \
    --exit-snap-force "$SIMS_EXIT_SNAP_FORCE" \
    --exit-snap-other "$SIMS_EXIT_SNAP_OTHER" \
    --gfx-shadows "$SIMS_GFX_SHADOWS" \
    --gfx-lighting "$SIMS_GFX_LIGHTING" \
    --gfx-trans-ui "$SIMS_GFX_TRANS_UI" \
    --gfx-terrain "$SIMS_GFX_TERRAIN" \
    --gfx-char "$SIMS_GFX_CHAR" \
    --gfx-pip "$SIMS_GFX_PIP" \
    --controls-cfg "$GAMEDIR/controls.cfg" \
    --sims-cfg "$GAMEDIR/sims.cfg" \
    "${EXTRA_ARGS[@]}" \
    >> "$LOG_FILE" 2>&1

EXIT_CODE=$?
echo "The Sims 1 exited with status $EXIT_CODE" >> "$LOG_FILE"
exit $EXIT_CODE
