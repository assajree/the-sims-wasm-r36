#!/bin/bash
# ==============================================================================
# Tool: Sims Config (All-in-One Gamepad Remapper & Settings Manager TUI)
# Description: Interactive Linux ncurses dialog interface for The Sims 1 (R36H):
#                1. Control Presets (R36H Default, Classic Zoom on Y, View Map)
#                2. Remap Gamepad Buttons (X, Y, L1, R1, L2, R2, L3, R3, Select, Start)
#                3. Game Settings (Language, A/B Swap, Cursor Speed, Show FPS,
#                                  Scaling Filter, Thai Font Boost, Splash Delay)
#                4. Maintenance & Reset (Controls, sims.cfg, Warm-Boot Snapshot)
# Archetype: Archetype 3 (Multi-Config Interactive TUI Tool, Side-by-Side)
# Standard: Native /dev/tty1 Console + gptokeyb (Zero fb0_mirror)
# UI Language: 100% Pure ASCII English (Console Font Invariant)
# ==============================================================================

# 1. Root Privilege Escalation
if [ "$(id -u)" -ne 0 ]; then
    exec sudo -E "$0" "$@"
fi

export TERM=linux

# ------------------------------------------------------------------------------
# Dynamic Location & Target Resolution
# ------------------------------------------------------------------------------
REAL_SCRIPT="$(realpath "$0" 2>/dev/null || readlink -f "$0" 2>/dev/null || echo "$0")"
SCRIPT_DIR="$(cd "$(dirname "$REAL_SCRIPT")" && pwd)"
SCRIPT_NAME="$(basename "$REAL_SCRIPT")"

# ------------------------------------------------------------------------------
# Environment Detection & Gamepad Input Setup (Native /dev/tty1 + gptokeyb)
# ------------------------------------------------------------------------------
IS_SSH=0
if [ -n "$SSH_TTY" ] || [ -n "$SSH_CLIENT" ] || [ -n "$SSH_CONNECTION" ]; then
    IS_SSH=1
fi

GPTOKEYB_PID=""
GPTOKEYB_BIN=""
CHOICE_TMP="/tmp/sims_cfg_choice.$$"
GPTK_CONF="/tmp/sims_cfg_keys.gptk"

cleanup() {
    rm -f "$CHOICE_TMP" "$GPTK_CONF" 2>/dev/null || true
    if [ -n "$GPTOKEYB_PID" ]; then
        kill -9 "$GPTOKEYB_PID" 2>/dev/null || true
    fi
    pkill -9 -f "gptokeyb" 2>/dev/null || true
    killall -9 gptokeyb 2>/dev/null || true

    if [ "$IS_SSH" -eq 0 ]; then
        printf "\033c\e[?25h" > /dev/tty1 2>/dev/null || true
    fi
}
trap cleanup EXIT INT TERM HUP

if [ "$IS_SSH" -eq 0 ]; then
    if [ -x "/opt/inttools/gptokeyb" ]; then
        GPTOKEYB_BIN="/opt/inttools/gptokeyb"
    elif [ -x "/usr/local/bin/gptokeyb" ]; then
        GPTOKEYB_BIN="/usr/local/bin/gptokeyb"
    elif command -v gptokeyb >/dev/null 2>&1; then
        GPTOKEYB_BIN="$(command -v gptokeyb)"
    fi

    if [ -n "$GPTOKEYB_BIN" ]; then
        chmod 666 /dev/uinput 2>/dev/null || true
        export SDL_GAMECONTROLLERCONFIG_FILE="/opt/inttools/gamecontrollerdb.txt"
        pkill -9 -f "gptokeyb" 2>/dev/null || true
        killall -9 gptokeyb 2>/dev/null || true
        sleep 0.1

        # Dual-Frontend Dynamic A/B Button Resolution
        OK_BUTTON="b"
        CANCEL_BUTTON="a"
        PLAYFE_CFG="/home/ark/.config/playfe/playfe.cfg"
        if [ -f "$PLAYFE_CFG" ]; then
            SWAP_VAL=$(grep -i '^swap_ab=' "$PLAYFE_CFG" 2>/dev/null | cut -d'=' -f2 | tr -d ' "\r\n' | tr '[:upper:]' '[:lower:]')
            if [ "$SWAP_VAL" = "true" ] || [ "$SWAP_VAL" = "1" ]; then
                OK_BUTTON="a"
                CANCEL_BUTTON="b"
            else
                OK_BUTTON="b"
                CANCEL_BUTTON="a"
            fi
        elif [ -f "/var/cache/Switch_AB" ] || grep -q '<bool name="InvertButtons" value="true"' /home/ark/.emulationstation/es_settings.cfg 2>/dev/null; then
            OK_BUTTON="b"
            CANCEL_BUTTON="a"
        else
            OK_BUTTON="a"
            CANCEL_BUTTON="b"
        fi

        cat > "$GPTK_CONF" << EOF
guide = esc
back = esc
start = enter
up = up
down = down
left = left
right = right
left_analog_up = up
left_analog_down = down
left_analog_left = left
left_analog_right = right
${OK_BUTTON} = enter
${CANCEL_BUTTON} = esc
EOF

        TARGET_NAME="$SCRIPT_NAME"
        [ "$TARGET_NAME" = "bash" ] || [ "$TARGET_NAME" = "sh" ] && TARGET_NAME="Sims_Config.sh"
        "$GPTOKEYB_BIN" -1 "$TARGET_NAME" -c "$GPTK_CONF" &
        GPTOKEYB_PID=$!
        sleep 0.2
    fi

    setfont /usr/share/consolefonts/Lat7-TerminusBold20x10.psf.gz -C /dev/tty1 2>/dev/null || \
    setfont /usr/share/consolefonts/Lat7-Terminus16.psf.gz -C /dev/tty1 2>/dev/null || true
    printf "\033c\e[?25l" > /dev/tty1 2>/dev/null || true

    DIALOG_IN="/dev/tty1"
    DIALOG_OUT="/dev/tty1"
    export TERM=linux
else
    DIALOG_IN="/dev/stdin"
    DIALOG_OUT="/dev/stdout"
    [ -z "$TERM" ] || [ "$TERM" = "unknown" ] && export TERM=linux
fi

if ! command -v dialog >/dev/null 2>&1; then
    echo "[!] ERROR: 'dialog' package is not installed." >&2
    [ "$IS_SSH" -eq 0 ] && printf "\n[!] ERROR: 'dialog' package is not installed.\n" > /dev/tty1 2>/dev/null && sleep 4
    exit 1
fi

# ------------------------------------------------------------------------------
# 2. Locate Sims Port Directory
# ------------------------------------------------------------------------------
SIMS_DIR=""
for cand in "$SCRIPT_DIR/sims" /roms/ports/sims /roms2/ports/sims; do
    if [ -d "$cand" ] && { [ -f "$cand/sims-r36h.aarch64" ] || [ -f "$cand/sims.cfg" ]; }; then
        SIMS_DIR="$(cd "$cand" && pwd)"
        break
    fi
done

if [ -z "$SIMS_DIR" ]; then
    dialog --backtitle "The Sims 1 Config Manager" --title "Port Not Found" \
        --msgbox "\n  [!] Could not locate the 'sims/' port folder.\n\n  Checked:\n    - $SCRIPT_DIR/sims\n    - /roms/ports/sims\n    - /roms2/ports/sims\n\n  Press OK or Enter to exit." \
        13 58 < "$DIALOG_IN" > "$DIALOG_OUT" 2>/dev/null
    exit 1
fi

SIMS_CFG="$SIMS_DIR/sims.cfg"
CONTROLS_CFG="$SIMS_DIR/controls.cfg"
SNAP_FILE="$SIMS_DIR/saves/warmboot.snap"
LEGACY_SNAP_FILE="$SIMS_DIR/saves/warmboot_v1.snap"

# ------------------------------------------------------------------------------
# 3. Configuration State (sims.cfg & controls.cfg)
# ------------------------------------------------------------------------------
SIMS_LANG="Thai"
SIMS_FILTER="linear"
SIMS_AUDIO_RATE="44100"
SIMS_CURSOR_SCALE="1.0"
SIMS_CURSOR_SPEED="480"
SIMS_CURSOR_SPEED_NORMAL="480"
SIMS_CURSOR_SPEED_FAST="640"
SIMS_SLOW_MOUSE_SPEED="224"
SIMS_SWAP_AB="auto"
SIMS_SPLASH_SECONDS="10"
SIMS_FONT_BOOST="0"
SIMS_SHOW_FPS="0"
SIMS_FPS_CAP="30"
SIMS_FPS_CAP_MODE="guest"
SIMS_COLD_BOOT_MODE="smooth"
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

CTRL_PRESET="R36H_Default"
BTN_X="floor_toggle"
BTN_Y="slow_mouse"
BTN_L1="speed_down"
BTN_R1="speed_up"
BTN_L2="wall_up"
BTN_R2="wall_down"
BTN_L3="cursor_speed"
BTN_R3="osk"
BTN_SELECT="switch_sim"
BTN_START="play_pause"

load_sims_cfg() {
    if [ -f "$SIMS_CFG" ]; then
        # shellcheck disable=SC1090
        source "$SIMS_CFG" 2>/dev/null || true
    fi
}

save_sims_cfg() {
    cat > "$SIMS_CFG" << EOF
# The Sims 1 (R36H) User Configuration
# Generated by Sims_Config.sh
SIMS_LANG="${SIMS_LANG}"
SIMS_FILTER="${SIMS_FILTER}"
SIMS_AUDIO_RATE="${SIMS_AUDIO_RATE}"
SIMS_CURSOR_SCALE="${SIMS_CURSOR_SCALE}"
SIMS_CURSOR_SPEED="${SIMS_CURSOR_SPEED}"
SIMS_CURSOR_SPEED_NORMAL="${SIMS_CURSOR_SPEED_NORMAL}"
SIMS_CURSOR_SPEED_FAST="${SIMS_CURSOR_SPEED_FAST}"
SIMS_SLOW_MOUSE_SPEED="${SIMS_SLOW_MOUSE_SPEED}"
SIMS_SWAP_AB="${SIMS_SWAP_AB}"
SIMS_SPLASH_SECONDS="${SIMS_SPLASH_SECONDS}"
SIMS_FONT_BOOST="${SIMS_FONT_BOOST}"
SIMS_SHOW_FPS="${SIMS_SHOW_FPS}"
SIMS_FPS_CAP="${SIMS_FPS_CAP}"
SIMS_FPS_CAP_MODE="${SIMS_FPS_CAP_MODE}"
SIMS_COLD_BOOT_MODE="${SIMS_COLD_BOOT_MODE}"
SIMS_PAN_MODE="${SIMS_PAN_MODE}"
SIMS_PAN_SPEED="${SIMS_PAN_SPEED}"
SIMS_PAN_INVERT="${SIMS_PAN_INVERT}"
SIMS_GPU_SMOOTH_PAN="${SIMS_GPU_SMOOTH_PAN}"
SIMS_PAN_LOD="${SIMS_PAN_LOD}"
SIMS_ISO_CULL="${SIMS_ISO_CULL}"
SIMS_BACKEND="${SIMS_BACKEND}"
SIMS_AUTO_DIALOG_MOUSE="${SIMS_AUTO_DIALOG_MOUSE}"
SIMS_DIALOG_MOUSE_RESTORE="${SIMS_DIALOG_MOUSE_RESTORE}"
SIMS_EXIT_SNAP_FORCE="${SIMS_EXIT_SNAP_FORCE}"
SIMS_EXIT_SNAP_OTHER="${SIMS_EXIT_SNAP_OTHER}"
SIMS_GFX_SHADOWS="${SIMS_GFX_SHADOWS}"
SIMS_GFX_LIGHTING="${SIMS_GFX_LIGHTING}"
SIMS_GFX_TRANS_UI="${SIMS_GFX_TRANS_UI}"
SIMS_GFX_TERRAIN="${SIMS_GFX_TERRAIN}"
SIMS_GFX_CHAR="${SIMS_GFX_CHAR}"
SIMS_GFX_PIP="${SIMS_GFX_PIP}"
EOF
}

load_controls_cfg() {
    if [ -f "$CONTROLS_CFG" ]; then
        while IFS='=' read -r key val || [ -n "$key" ]; do
            key=$(echo "$key" | tr -d ' \r\n' | tr '[:lower:]' '[:upper:]')
            val=$(echo "$val" | cut -d'#' -f1 | tr -d ' "\r\n' | tr '[:upper:]' '[:lower:]')
            [ -z "$key" ] || [ "${key:0:1}" = "#" ] && continue
            case "$key" in
                PRESET) CTRL_PRESET="$val" ;;
                X)      BTN_X="$val" ;;
                Y)      BTN_Y="$val" ;;
                L1)     BTN_L1="$val" ;;
                R1)     BTN_R1="$val" ;;
                L2)     BTN_L2="$val" ;;
                R2)     BTN_R2="$val" ;;
                L3)     BTN_L3="$val" ;;
                R3)     BTN_R3="$val" ;;
                SELECT) BTN_SELECT="$val" ;;
                START)  BTN_START="$val" ;;
            esac
        done < "$CONTROLS_CFG"
    fi
}

save_controls_cfg() {
    cat > "$CONTROLS_CFG" << EOF
# The Sims 1 (R36H) Custom Gamepad Bindings
# Generated by Sims_Config.sh
PRESET=${CTRL_PRESET}
X=${BTN_X}
Y=${BTN_Y}
L1=${BTN_L1}
R1=${BTN_R1}
L2=${BTN_L2}
R2=${BTN_R2}
L3=${BTN_L3}
R3=${BTN_R3}
SELECT=${BTN_SELECT}
START=${BTN_START}
EOF
}

action_label() {
    case "$1" in
        slow_mouse)   echo "Cursor Slow (Hold)" ;;
        cursor_speed) echo "Cycle Cursor Speed" ;;
        speed_down)   echo "Game Speed Down" ;;
        speed_up)     echo "Game Speed Up" ;;
        wall_down)    echo "Walls Down (End)" ;;
        wall_up)      echo "Walls Up (Home)" ;;
        floor_toggle) echo "Floor Up/Down" ;;
        zoom_1x1)     echo "Toggle 1:1 Zoom" ;;
        osk)          echo "On-Screen Keyboard" ;;
        switch_sim)   echo "Switch Sim (Space)" ;;
        play_pause)   echo "Smart Play/Pause" ;;
        rotate_left)  echo "Rotate Left (,)" ;;
        rotate_right) echo "Rotate Right (.)" ;;
        zoom_in)      echo "Camera Zoom In (+)" ;;
        zoom_out)     echo "Camera Zoom Out (-)" ;;
        escape)       echo "Escape / Cancel" ;;
        none)         echo "Disabled (None)" ;;
        *)            echo "$1" ;;
    esac
}

run_menu() {
    local title="$1"
    local prompt="$2"
    local default_item="$3"
    shift 3
    dialog \
        --backtitle "The Sims 1 Config | $SIMS_DIR" \
        --title "$title" \
        --default-item "$default_item" \
        --ok-label "Select" \
        --cancel-label "Back" \
        --menu "$prompt" \
        18 64 10 \
        "$@" \
        2> "$CHOICE_TMP" < "$DIALOG_IN" > "$DIALOG_OUT"
    local ret=$?
    PICK=$(cat "$CHOICE_TMP" 2>/dev/null | tr -d ' "\r\n')
    rm -f "$CHOICE_TMP"
    return $ret
}

show_msg() {
    local title="$1"
    local body="$2"
    dialog \
        --backtitle "The Sims 1 Config | $SIMS_DIR" \
        --title "$title" \
        --msgbox "\n$body\n\n  Press OK or Enter to continue." \
        13 60 < "$DIALOG_IN" > "$DIALOG_OUT" 2>/dev/null
}

# ------------------------------------------------------------------------------
# 4. Submenus
# ------------------------------------------------------------------------------
menu_presets() {
    while true; do
        if ! run_menu "Control Presets" "\nSelect a gamepad control preset:" "1" \
            "1" "R36H Default (X=Build, Y=Buy, L1/R1=Speed, L2/R2=Wall)" \
            "2" "Classic Zoom-on-Y (Y=1:1 Zoom, X=Mode Cycle, R3=Esc)" \
            "3" "View Current Button Mapping"; then
            return
        fi
        case "$PICK" in
            1)
                CTRL_PRESET="R36H_Default"
                BTN_X="floor_toggle"
                BTN_Y="slow_mouse"
                BTN_L1="speed_down"
                BTN_R1="speed_up"
                BTN_L2="wall_up"
                BTN_R2="wall_down"
                BTN_L3="cursor_speed"
                BTN_R3="osk"
                BTN_SELECT="switch_sim"
                BTN_START="play_pause"
                save_controls_cfg
                show_msg "Preset Applied" "  Applied 'R36H Default' control preset."
                ;;
            2)
                CTRL_PRESET="Classic_Zoom_Y"
                BTN_X="floor_toggle"
                BTN_Y="zoom_1x1"
                BTN_L1="speed_down"
                BTN_R1="speed_up"
                BTN_L2="wall_up"
                BTN_R2="wall_down"
                BTN_L3="cursor_speed"
                BTN_R3="escape"
                BTN_SELECT="switch_sim"
                BTN_START="play_pause"
                save_controls_cfg
                show_msg "Preset Applied" "  Applied 'Classic Zoom-on-Y' control preset."
                ;;
            3)
                local summary
                summary="  Preset : $CTRL_PRESET\n"
                summary+="  A / B  : Clicks (SIMS_SWAP_AB=$SIMS_SWAP_AB)\n"
                summary+="  D-Pad  : Camera Zoom (+/-) & Rotate (, / .)\n"
                summary+="  X      : $(action_label "$BTN_X")\n"
                summary+="  Y      : $(action_label "$BTN_Y")\n"
                summary+="  L1/R1  : $(action_label "$BTN_L1") / $(action_label "$BTN_R1")\n"
                summary+="  L2/R2  : $(action_label "$BTN_L2") / $(action_label "$BTN_R2")\n"
                summary+="  L3/R3  : $(action_label "$BTN_L3") / $(action_label "$BTN_R3")\n"
                summary+="  Select : $(action_label "$BTN_SELECT")\n"
                summary+="  Start  : $(action_label "$BTN_START")\n"
                summary+="  Sel+R3 : Toggle 1:1 Pixel Zoom (Always Active)\n"
                summary+="  Sel+St : Clean Quit (Always Active)"
                dialog --backtitle "The Sims 1 Config" --title "Current Mapping" \
                    --msgbox "\n$summary\n\n  Press OK or Enter to continue." \
                    19 64 < "$DIALOG_IN" > "$DIALOG_OUT" 2>/dev/null
                ;;
        esac
    done
}

pick_action_for_button() {
    local btn_name="$1"
    local cur_val="$2"
    if ! run_menu "Remap Button: $btn_name" "\nChoose action for $btn_name (current: $(action_label "$cur_val")):" "$cur_val" \
        "slow_mouse"   "Cursor Slow Precision (Hold)" \
        "cursor_speed" "Toggle Cursor Speed (NORMAL/FAST)" \
        "speed_down"   "Game Speed Down (3 -> 2 -> 1 -> P)" \
        "speed_up"     "Game Speed Up (P -> 1 -> 2 -> 3)" \
        "wall_down"    "Walls Down (End)" \
        "wall_up"      "Walls Up (Home)" \
        "floor_toggle" "Toggle Floor Up/Down (PgUp/PgDn)" \
        "zoom_1x1"     "Toggle 1:1 Pixel Zoom" \
        "osk"          "Toggle On-Screen Keyboard (OSK)" \
        "switch_sim"   "Switch Sim / Rotate Object (Space)" \
        "play_pause"   "Smart Play/Pause & Return to Live" \
        "rotate_left"  "Rotate Camera Left (,)" \
        "rotate_right" "Rotate Camera Right (.)" \
        "zoom_in"      "Camera Zoom In (+)" \
        "zoom_out"     "Camera Zoom Out (-)" \
        "escape"       "Escape / Cancel (Esc)" \
        "none"         "Disabled (None)"; then
        return 1
    fi
    return 0
}

menu_remap() {
    local last_btn="X"
    while true; do
        if ! run_menu "Remap Gamepad Buttons" "\nSelect a button to remap (Select+Start always quits):" "$last_btn" \
            "X"      "$(action_label "$BTN_X")" \
            "Y"      "$(action_label "$BTN_Y")" \
            "L1"     "$(action_label "$BTN_L1")" \
            "R1"     "$(action_label "$BTN_R1")" \
            "L2"     "$(action_label "$BTN_L2")" \
            "R2"     "$(action_label "$BTN_R2")" \
            "L3"     "$(action_label "$BTN_L3")" \
            "R3"     "$(action_label "$BTN_R3")" \
            "SELECT" "$(action_label "$BTN_SELECT")" \
            "START"  "$(action_label "$BTN_START")"; then
            return
        fi
        last_btn="$PICK"
        local cur=""
        case "$last_btn" in
            X)      cur="$BTN_X" ;;
            Y)      cur="$BTN_Y" ;;
            L1)     cur="$BTN_L1" ;;
            R1)     cur="$BTN_R1" ;;
            L2)     cur="$BTN_L2" ;;
            R2)     cur="$BTN_R2" ;;
            L3)     cur="$BTN_L3" ;;
            R3)     cur="$BTN_R3" ;;
            SELECT) cur="$BTN_SELECT" ;;
            START)  cur="$BTN_START" ;;
        esac
        if pick_action_for_button "$last_btn" "$cur"; then
            case "$last_btn" in
                X)      BTN_X="$PICK" ;;
                Y)      BTN_Y="$PICK" ;;
                L1)     BTN_L1="$PICK" ;;
                R1)     BTN_R1="$PICK" ;;
                L2)     BTN_L2="$PICK" ;;
                R2)     BTN_R2="$PICK" ;;
                L3)     BTN_L3="$PICK" ;;
                R3)     BTN_R3="$PICK" ;;
                SELECT) BTN_SELECT="$PICK" ;;
                START)  BTN_START="$PICK" ;;
            esac
            CTRL_PRESET="Custom"
            save_controls_cfg
            show_msg "Button Saved" "  Mapped $last_btn -> $(action_label "$PICK")"
        fi
    done
}

menu_graphics() {
    local last_opt="SHADOWS"
    while true; do
        local sh_lbl="OFF"
        [ "$SIMS_GFX_SHADOWS" = "1" ] && sh_lbl="ON"
        local lt_lbl="OFF"
        [ "$SIMS_GFX_LIGHTING" = "1" ] && lt_lbl="ON"
        local tr_lbl="OFF"
        [ "$SIMS_GFX_TRANS_UI" = "1" ] && tr_lbl="ON"
        local pip_lbl="OFF"
        [ "$SIMS_GFX_PIP" = "1" ] && pip_lbl="ON"
        if ! run_menu "Graphic Options & PiP" "\nConfigure in-game graphics (rebuilds warmboot.snap on change):" "$last_opt" \
            "SHADOWS" "Shadows           : $sh_lbl" \
            "LIGHT"   "Lighting          : $lt_lbl" \
            "TRANS"   "UI Transparency   : $tr_lbl" \
            "TERRAIN" "Terrain Detail    : $SIMS_GFX_TERRAIN" \
            "CHAR"    "Character Detail  : $SIMS_GFX_CHAR" \
            "PIP"     "Live PiP          : $pip_lbl" \
            "RESET"   "Reset Graphic Options to Default"; then
            return
        fi
        last_opt="$PICK"
        case "$last_opt" in
            SHADOWS)
                if run_menu "Shadows" "\nToggle object & Sim shadows:" "$SIMS_GFX_SHADOWS" \
                    "0" "OFF (Default - faster)" \
                    "1" "ON"; then
                    SIMS_GFX_SHADOWS="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_GFX_SHADOWS set to $SIMS_GFX_SHADOWS."
                fi
                ;;
            LIGHT)
                if run_menu "Lighting" "\nToggle dynamic room/object lighting:" "$SIMS_GFX_LIGHTING" \
                    "0" "OFF (Default - faster)" \
                    "1" "ON"; then
                    SIMS_GFX_LIGHTING="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_GFX_LIGHTING set to $SIMS_GFX_LIGHTING."
                fi
                ;;
            TRANS)
                if run_menu "UI Transparency" "\nToggle semi-transparent control panel:" "$SIMS_GFX_TRANS_UI" \
                    "0" "OFF (Default - opaque)" \
                    "1" "ON (Transparent UI)"; then
                    SIMS_GFX_TRANS_UI="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_GFX_TRANS_UI set to $SIMS_GFX_TRANS_UI."
                fi
                ;;
            TERRAIN)
                if run_menu "Terrain Detail" "\nSelect terrain detail level:" "$SIMS_GFX_TERRAIN" \
                    "low"  "Low" \
                    "med"  "Medium (Default)" \
                    "high" "High"; then
                    SIMS_GFX_TERRAIN="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_GFX_TERRAIN set to $SIMS_GFX_TERRAIN."
                fi
                ;;
            CHAR)
                if run_menu "Character Detail" "\nSelect Sim character detail level:" "$SIMS_GFX_CHAR" \
                    "low"  "Low (Default - fastest)" \
                    "med"  "Medium" \
                    "high" "High"; then
                    SIMS_GFX_CHAR="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_GFX_CHAR set to $SIMS_GFX_CHAR."
                fi
                ;;
            PIP)
                if run_menu "Live Picture-in-Picture (PiP)" "\nToggle Live PiP window in game:" "$SIMS_GFX_PIP" \
                    "0" "OFF (Default)" \
                    "1" "ON"; then
                    SIMS_GFX_PIP="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_GFX_PIP set to $SIMS_GFX_PIP."
                fi
                ;;
            RESET)
                SIMS_GFX_SHADOWS="0"
                SIMS_GFX_LIGHTING="0"
                SIMS_GFX_TRANS_UI="0"
                SIMS_GFX_TERRAIN="med"
                SIMS_GFX_CHAR="low"
                SIMS_GFX_PIP="0"
                save_sims_cfg
                show_msg "Reset Complete" "  Graphic Options & PiP reset to defaults."
                ;;
        esac
    done
}

menu_settings() {
    local last_opt="LANG"
    while true; do
        local fps_label="OFF"
        [ "$SIMS_SHOW_FPS" = "1" ] && fps_label="ON"
        local fps_mode_label="Guest (60Hz Cursor)"
        [ "$SIMS_FPS_CAP_MODE" = "both" ] && fps_mode_label="Both (Max Battery)"
        local dialog_mouse_label="OFF"
        [ "$SIMS_AUTO_DIALOG_MOUSE" = "1" ] && dialog_mouse_label="ON"
        local dialog_restore_label="OFF"
        [ "$SIMS_DIALOG_MOUSE_RESTORE" = "1" ] && dialog_restore_label="ON"
        local exit_snap_label="OFF"
        case "${SIMS_EXIT_SNAP_OTHER,,}" in 1|on|true|yes) exit_snap_label="ON" ;; esac
        if ! run_menu "Game Settings (sims.cfg)" "\nSelect a setting to modify:" "$last_opt" \
            "LANG"    "Language          : $SIMS_LANG" \
            "GFX"     "Graphic Options   : Terr=$SIMS_GFX_TERRAIN Char=$SIMS_GFX_CHAR PiP=$SIMS_GFX_PIP" \
            "SWAPAB"  "A/B Click Mapping : $SIMS_SWAP_AB" \
            "SPEED"   "Cursor Speed      : $SIMS_CURSOR_SPEED px/s" \
            "DIALOG"  "Auto Dialog Mouse : $dialog_mouse_label" \
            "DLGRST"  "Dialog Mouse Rest : $dialog_restore_label" \
            "EXITSNAP" "Auto-Save on Exit : $exit_snap_label (Other Screens)" \
            "FPS"     "Show FPS Overlay  : $fps_label" \
            "FPSCAP"  "FPS Cap           : ${SIMS_FPS_CAP} FPS" \
            "FPSMODE" "FPS Cap Mode      : $fps_mode_label" \
            "COLDBOOT" "Cold Boot Mode    : $SIMS_COLD_BOOT_MODE" \
            "FILTER"  "Scaling Filter    : $SIMS_FILTER" \
            "FONT"    "Thai Font Boost   : +$SIMS_FONT_BOOST px" \
            "SPLASH"  "Splash Delay      : ${SIMS_SPLASH_SECONDS}s"; then
            return
        fi
        last_opt="$PICK"
        case "$last_opt" in
            GFX)
                menu_graphics
                ;;
            LANG)
                if run_menu "Game Language" "\nSelect game language:" "$SIMS_LANG" \
                    "Thai"      "Thai (Native CP874 + NotoLoopedThai)" \
                    "USEnglish" "English (US Original)"; then
                    SIMS_LANG="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_LANG set to $SIMS_LANG."
                fi
                ;;
            SWAPAB)
                if run_menu "A/B Click Mapping" "\nSelect which button acts as Left Mouse Click:" "$SIMS_SWAP_AB" \
                    "auto" "Auto-detect from playOS / ArkOS OK button" \
                    "b"    "Force B = Left Click, A = Right Click" \
                    "a"    "Force A = Left Click, B = Right Click"; then
                    SIMS_SWAP_AB="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_SWAP_AB set to $SIMS_SWAP_AB."
                fi
                ;;
            SPEED)
                if run_menu "Virtual Cursor Speed" "\nSelect Left Stick maximum cursor speed:" "$SIMS_CURSOR_SPEED" \
                    "320" "320 px/s (Slow / High Precision)" \
                    "480" "480 px/s (Balanced Default)" \
                    "640" "640 px/s (Fast)" \
                    "800" "800 px/s (Very Fast)"; then
                    SIMS_CURSOR_SPEED="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_CURSOR_SPEED set to $SIMS_CURSOR_SPEED px/s."
                fi
                ;;
            DIALOG)
                if run_menu "Auto Dialog Mouse" "\nAuto-snap cursor to Popup & Family/Sim Creation screens & D-Pad nav:" "$SIMS_AUTO_DIALOG_MOUSE" \
                    "0" "OFF (Default manual cursor)" \
                    "1" "ON (Auto-snap & D-Pad navigation)"; then
                    SIMS_AUTO_DIALOG_MOUSE="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_AUTO_DIALOG_MOUSE set to $SIMS_AUTO_DIALOG_MOUSE."
                fi
                ;;
            DLGRST)
                if run_menu "Dialog Mouse Restore" "\nRestore previous cursor position when dialog/screen closes:" "$SIMS_DIALOG_MOUSE_RESTORE" \
                    "1" "ON (Restore previous cursor position)" \
                    "0" "OFF (Default — keep cursor at last button)"; then
                    SIMS_DIALOG_MOUSE_RESTORE="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_DIALOG_MOUSE_RESTORE set to $SIMS_DIALOG_MOUSE_RESTORE."
                fi
                ;;
            FPS)
                if run_menu "Show FPS Overlay" "\nToggle top-right GPU FPS badge:" "$SIMS_SHOW_FPS" \
                    "0" "OFF (Hidden)" \
                    "1" "ON (Show Guest FPS)"; then
                    SIMS_SHOW_FPS="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_SHOW_FPS set to $SIMS_SHOW_FPS."
                fi
                ;;
            FPSCAP)
                if run_menu "FPS Cap" "\nSelect target FPS cap (auto-bypassed during loading):" "$SIMS_FPS_CAP" \
                    "10" "10 FPS (Extreme battery saving / ultra-low heat)" \
                    "15" "15 FPS (High battery saving / very low heat)" \
                    "20" "20 FPS (Low power / cooler handheld)" \
                    "30" "30 FPS (Recommended: steady pacing & battery)" \
                    "60" "60 FPS (Full speed / 60 Hz VSync)"; then
                    SIMS_FPS_CAP="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_FPS_CAP set to ${SIMS_FPS_CAP} FPS."
                fi
                ;;
            FPSMODE)
                if run_menu "FPS Cap Mode" "\nSelect what the FPS cap applies to:" "$SIMS_FPS_CAP_MODE" \
                    "guest" "Guest Only (Smooth 60 Hz Cursor & OSK)" \
                    "both"  "Guest + GPU Display (Max Battery Saving)"; then
                    SIMS_FPS_CAP_MODE="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_FPS_CAP_MODE set to $SIMS_FPS_CAP_MODE."
                fi
                ;;
            FILTER)
                if run_menu "GLES2 Scaling Filter" "\nSelect 800x600 -> 640x480 scaling filter:" "$SIMS_FILTER" \
                    "linear"  "Linear (Smooth downscale)" \
                    "nearest" "Nearest (Sharp pixels)"; then
                    SIMS_FILTER="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_FILTER set to $SIMS_FILTER."
                fi
                ;;
            FONT)
                if run_menu "Thai Font Size Boost" "\nAdjust Thai GDI font size boost:" "$SIMS_FONT_BOOST" \
                    "0" "+0 px (Original size)" \
                    "1" "+1 px (Slightly larger)" \
                    "2" "+2 px (Large for 3.5 inch screen)" \
                    "3" "+3 px (Extra large)"; then
                    SIMS_FONT_BOOST="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_FONT_BOOST set to +$SIMS_FONT_BOOST px."
                fi
                ;;
            SPLASH)
                if run_menu "Nostalgic Splash Delay" "\nWarm-start splash screen duration (Start skips anytime):" "$SIMS_SPLASH_SECONDS" \
                    "0"  "0s (Instant entry to Neighborhood)" \
                    "5"  "5 seconds" \
                    "10" "10 seconds (Default)" \
                    "15" "15 seconds" \
                    "30" "30 seconds (Classic)"; then
                    SIMS_SPLASH_SECONDS="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_SPLASH_SECONDS set to ${SIMS_SPLASH_SECONDS}s."
                fi
                ;;
            COLDBOOT)
                if run_menu "Cold Boot Mode" "\nLoading screen smoothness vs boot speed (honors FPS Cap):" "$SIMS_COLD_BOOT_MODE" \
                    "smooth" "Smooth (Default; ~18-20 FPS at Cap=20, ~0.6s vs fast)" \
                    "fast"   "Fast (Fastest cold boot, ~15-17 FPS)"; then
                    SIMS_COLD_BOOT_MODE="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_COLD_BOOT_MODE set to $SIMS_COLD_BOOT_MODE."
                fi
                ;;
            EXITSNAP)
                local cur_exit_snap="off"
                case "${SIMS_EXIT_SNAP_OTHER,,}" in 1|on|true|yes) cur_exit_snap="on" ;; esac
                if run_menu "Auto-Save on Exit (Other Screens)" "\nSave warmboot.snap before exiting on all other screens (Family/CAS always force-saved):" "$cur_exit_snap" \
                    "off" "OFF (Default — only forced screens save on exit)" \
                    "on"  "ON (Auto-save snapshot before exit on all screens)"; then
                    SIMS_EXIT_SNAP_OTHER="$PICK"
                    save_sims_cfg
                    show_msg "Saved" "  SIMS_EXIT_SNAP_OTHER set to $SIMS_EXIT_SNAP_OTHER."
                fi
                ;;
        esac
    done
}

menu_maintenance() {
    while true; do
        local snap_status="Missing"
        if [ -f "$SNAP_FILE" ] || [ -f "$LEGACY_SNAP_FILE" ]; then
            snap_status="Present"
        fi
        if ! run_menu "Maintenance & Reset" "\nReset configs or clear warm-boot snapshot ($snap_status):" "1" \
            "1" "Reset Controls to R36H Default (controls.cfg)" \
            "2" "Reset Game Settings to Default (sims.cfg)" \
            "3" "Reset Warm-Boot Snapshot ($snap_status)"; then
            return
        fi
        case "$PICK" in
            1)
                CTRL_PRESET="R36H_Default"
                BTN_X="floor_toggle"
                BTN_Y="slow_mouse"
                BTN_L1="speed_down"
                BTN_R1="speed_up"
                BTN_L2="wall_up"
                BTN_R2="wall_down"
                BTN_L3="cursor_speed"
                BTN_R3="osk"
                BTN_SELECT="switch_sim"
                BTN_START="play_pause"
                save_controls_cfg
                show_msg "Reset Complete" "  Controls reset to R36H Default."
                ;;
            2)
                SIMS_LANG="Thai"
                SIMS_FILTER="linear"
                SIMS_AUDIO_RATE="44100"
                SIMS_CURSOR_SCALE="1.0"
                SIMS_CURSOR_SPEED="480"
SIMS_CURSOR_SPEED_NORMAL="480"
SIMS_CURSOR_SPEED_FAST="640"
SIMS_SLOW_MOUSE_SPEED="224"
                SIMS_SWAP_AB="auto"
                SIMS_SPLASH_SECONDS="10"
                SIMS_FONT_BOOST="0"
                SIMS_SHOW_FPS="0"
                SIMS_FPS_CAP="30"
                SIMS_FPS_CAP_MODE="guest"
                SIMS_COLD_BOOT_MODE="smooth"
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
                save_sims_cfg
                show_msg "Reset Complete" "  sims.cfg reset to defaults."
                ;;
            3)
                if [ -f "$SNAP_FILE" ] || [ -f "$LEGACY_SNAP_FILE" ]; then
                    rm -f "$SNAP_FILE" "$LEGACY_SNAP_FILE"
                    show_msg "Snapshot Cleared" "  Removed warmboot.snap.\n  Next launch will cold-boot and rebuild it."
                else
                    show_msg "No Snapshot" "  warmboot.snap does not exist."
                fi
                ;;
        esac
    done
}

# ------------------------------------------------------------------------------
# 5. Main Loop
# ------------------------------------------------------------------------------
load_sims_cfg
load_controls_cfg

MAIN_LAST="1"
while true; do
    if ! run_menu "The Sims 1 Config Manager" "\nLang: $SIMS_LANG | Cap: ${SIMS_FPS_CAP} (${SIMS_FPS_CAP_MODE}) | OSD: $SIMS_SHOW_FPS\nSelect a category:" "$MAIN_LAST" \
        "1" "Control Presets & View Mapping" \
        "2" "Remap Gamepad Buttons (controls.cfg)" \
        "3" "Game Settings (sims.cfg)" \
        "4" "Maintenance & Reset" \
        "5" "Exit"; then
        exit 0
    fi
    MAIN_LAST="$PICK"
    case "$PICK" in
        1) menu_presets ;;
        2) menu_remap ;;
        3) menu_settings ;;
        4) menu_maintenance ;;
        5) exit 0 ;;
    esac
done
