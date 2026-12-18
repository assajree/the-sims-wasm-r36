# Changelog

All notable changes to **The Sims 1: Complete Collection (R36H / R36S Native ARM64 Port)** are documented in this file.
Entries are written in plain, player-friendly English for use in release notes.

## [Unreleased]

## [1.0.0] - 2026-12-19

### Added
- Configurable in-game Graphic Options (`SIMS_GFX_SHADOWS="0"`, `SIMS_GFX_LIGHTING="0"`, `SIMS_GFX_TRANS_UI="0"`, `SIMS_GFX_TERRAIN="med"`, `SIMS_GFX_CHAR="low"`) and Live Picture-in-Picture toggle (`SIMS_GFX_PIP="0"`) in `sims.cfg`, `sims.sh`, `Sims_Config.sh`, and `sims-native-host`, with automatic `warmboot.snap` rebuild on config change and in-game option sync back to `sims.cfg` on exit.
- Opt-in popup dialog auto-mouse (`SIMS_AUTO_DIALOG_MOUSE="0"` default in `sims.cfg`, `--auto-dialog-mouse`, and `Auto Dialog Mouse` toggle in `Sims_Config.sh`) that snaps the cursor to the first button when a popup dialog opens, cycles buttons with D-Pad Left/Right (clamping at the first/last button), and restores the previous cursor position when the dialog closes.
- Thai Kedmanee 13-column layout in the On-Screen Keyboard (`osk.rs`) with `NotoLoopedThai-Regular.ttf` keycap rendering, `CP874` `WM_CHAR` injection, `Select` / `TH/EN` language toggle, and a Dark Blue The Sims 1 visual theme.
- Built-in sharded `wasm2c` + C-override patcher (`wasm2c_builder.rs`) inside `sims-builder` (`--backend auto|wasm2c|cwasm|both`), enabling Windows Drag & Drop and Linux single-command `sims_guest.aarch64.so` builds with a portable `toolchain/` kit (no Docker or Python required).
- Automatic warm-start snapshot (`warmboot.snap`) on exit (`Select + Start` / `SDL_QUIT`) when on Select-A-Family, Create-A-Family, or Create-A-Sim screens (`SIMS_EXIT_SNAP_FORCE="pick_family,create_family,create_sim"`), plus opt-in `SIMS_EXIT_SNAP_OTHER="off"` (`--exit-snap-other` and `Sims_Config.sh`) to auto-save before exiting on all other post-boot screens.

### Improved
- Extended `SIMS_AUTO_DIALOG_MOUSE` to support Select-A-Family (`cWinPickFamily`), Create-A-Family (`cWinDesignFamily`), and Create-A-Sim (`cWinDesignCharacter`) with 2D D-Pad navigation, auto-OSK on text boxes, and screen shortcuts (`B`/`Start`/`L1`/`R1`/`L2`/`R2`), plus `SIMS_DIALOG_MOUSE_RESTORE="0"` default (`--dialog-mouse-restore`, `Sims_Config.sh`) to toggle cursor restoration on close.
- Changed `L1`/`R1` (`SpeedDown`/`SpeedUp`) to wrap cleanly across speeds `1 ↔ 2 ↔ 3` (`1→2→3→1` / `3→2→1→3`, skipping Pause `P`, which remains on `Start`).
- Reorganized gamepad mappings and `Select` hotkeys: removed Build/Buy mode button mappings (`X` = Floor Up/Down, `Y` = Hold Cursor Slow precision at constant `SIMS_SLOW_MOUSE_SPEED="224"` px/s with `CURSOR SLOW` OSD, `L3` = permanent 2-tier `NORMAL`/`FAST` cursor speed toggle persisted to `sims.cfg`), `Select + Y` = 1:1 Pixel Zoom with OSD (without cursor speed slowdown), and `Select + R3` = runtime FPS overlay toggle.
- Replaced the horizontal `y=500` GPU Smooth Pan split with True Curved-HUD separation (`op=46` clean World capture, `op=47` atomic frame publish, ARM64 NEON pixel-exact HUD mask + 3×3 hole-fill, and single-pass 3-texture Mali-G31 GLES2 compositing) supporting Full and Compact HUDs across Live/Buy/Build/Options (kept opt-in with `SIMS_GPU_SMOOTH_PAN="0"` default).
- Aligned `ports/sims.sh` fallback `SIMS_FPS_CAP="20"` with `sims.cfg` and updated CI/install docs for dual-backend (`.so` / `.cwasm`) support.
- Added configurable `SIMS_COLD_BOOT_MODE` (`smooth` `12/20 ms` default, `fast` `8/50 ms`) in `sims.cfg`, `sims.sh`, `Sims_Config.sh`, and `--cold-boot-mode`, and honored `SIMS_FPS_CAP` during cold-boot loading while yielding idle time to the background loader.
- Redesigned the nostalgic warm-start splash screen (`splash.rs`) to match cold-boot styling: 16px caption font without bullet separators, slide-in/hold/slide-out handoff marquee (`SIMS_SPLASH_SLIDE_MS=1800` / `SIMS_SPLASH_HOLD_MS=1500` tunable in `sims.cfg`), centered skip hint, and a top-left version/backend badge (`v<version> (so|cwasm)`).
- Added `10s (Default)` option to `Sims_Config.sh` (`SPLASH`) and changed the default `SIMS_SPLASH_SECONDS` from `30` to `10` across `sims.cfg`, `sims.sh`, and `Sims_Config.sh`.
- Improved Create-A-Family (`cWinDesignFamily`) D-Pad navigation: pressing Down from the Family Name always focuses the Add Sim button, pressing Left from right-side buttons focuses family Sims (no-op when empty) with Left/Right switching between Sims, and returning from Create-A-Sim (`cWinDesignCharacter`) focuses Add Sim.
- Improved Create/Edit-A-Sim (`cWinDesignCharacter`) auto-mouse UX: auto-opens the OSK immediately on screen entry (with the Sim name box focused), routes D-Pad Down/Up cleanly through the Bio `TextInput` before Done/Confirm, auto-docks the OSK to top/bottom based on cursor Y so it never covers the active text field, centers D-Pad focus on each personality bar row so D-Pad Left/Right cleanly moves between columns, and uses the Right Analog Stick Left/Right (with auto-repeat) to decrease/increase the focused personality trait across the full `0..10` range.
- Enabled `SIMS_AUTO_DIALOG_MOUSE="1"` by default across `sims.cfg`, `sims.sh`, `Sims_Config.sh`, and `sims-native-host` (keeping `SIMS_DIALOG_MOUSE_RESTORE="0"`).
- Added dedicated `SIMS_AUTO_DIALOG_MOUSE` support for the in-game Help dialog (`HelpDialog`): snaps to the currently active topic row on open (falling back to the top visible row), auto-clicks topics on D-Pad Up/Down (with automatic scrollbar scrolling at the top/bottom visible rows), scrolls the topic list via Right Analog Up/Down while suppressing background camera pan, ignores D-Pad Left/Right, and closes via the system Cancel button (`B` / `ok_is_b`).
- Extended `SIMS_AUTO_DIALOG_MOUSE` to the in-game Options panel (`cWinOptions`): auto-snaps across main and subpages (Graphic/Sound/Play, including `cWinTriRadio` and `cTSWinSlider`), supports D-Pad/Right-Stick Left/Right audio slider adjustment, 2-step `B` Cancel back/close, and `Select + X` (`F5`) shortcut to open Options.

## [0.4.0] - 2026-12-16

### Added
- Host-side C + ARM64 NEON override implementations (`overrides/src/sprite_shaded.c`, `sprite_cutout.c`, `sprite_pal16.c`, `iso_zspan.c`, `iso_zspan_alpha_rev.c`, `iso_zsprite_flipped.c`, `rect_alpha_blend.c`, `dirty_rect_add.c`) with shared LUT/NEON helpers (`overrides/include/sims_shade_lut.h`) and centralized slot registry/diagnostics (`overrides/src/registry.c`, `11/11` slots) printed in `--profile-boot`.
- Dual-backend sharded `wasm2c` native guest loader (`sims_guest.{x86_64,aarch64}.so` via `dlopen`) alongside Wasmtime `.cwasm`, with `SIMS_BACKEND="auto"` selection in `sims.sh` and `--no-c-overrides` diagnostic flag.
- Host-side editable C override layer (`overrides/overrides.txt`, `overrides/include/sims_guest_api.h`, `overrides/src/sample_override.c` for `0x005b8dba` `StringHash`) and incremental 256-shard builder (`scripts/build_wasm2c_so.sh`).
- Manual warm-start snapshot hotkey (`Select + L2`) with minimalist `SAVING...` top-left OSD and automatic input lock during capture.

### Improved
- Accelerated flipped Z-alpha sprite/span rendering, 2D RGB565 constant-alpha rectangle compositing, and dirty-rect insertion on `wasm2c` (`0x004bd1e9`, `0x004bd781`, `0x0049911a`, `0x005cddcf`) via native C + Cortex-A35 NEON overrides with direct native C-to-C span dispatch.
- Accelerated hot isometric sprite/cutout and Z-span rendering on `wasm2c` (`0x004b6f85`, `0x004b738d`, `0x004b7808`, `0x0049f7a1`, `0x0049fac2`, `0x004bcef1`) via native C + Cortex-A35 NEON overrides, eliminating `Spr2DecodeRow (op=32)` overhead on `0x004b7808`.
- Multi-core LZ4 warm-start snapshots (`SNAP_VERSION = 6`), cutting `warmboot.snap` size from ~135 MiB to ~44 MiB and SD write time to ~1.8 s.
- Lowered default `SIMS_FPS_CAP` from `30` to `20` in `sims.cfg` for steadier pacing and battery life.

### Fixed
- Eliminated false aliasing fallbacks (`fb(17)` / `mask=0x20000` and `fb(19)` / `mask=0x80000`) in `IsoZMaskDrawWhole` (`op=41`) and `IsoMaskedDrawWhole` (`op=42`) on interleaved guest heaps by tracking mask and color SPR2 source ranges separately (`m_src_range` / `c_src_range`).
- Eliminated false aliasing fallbacks (`mask=0x4000`, `fb(14)`) in `IsoFloorTileUnclipped` (`op=43`) and `IsoFloorTileClipped` (`op=44`) on interleaved guest heaps by replacing merged range bounds with two-tier per-row/per-column exact disjoint checks and tightened `this` field write ranges.
- Deferred auto-refresh snapshots while transient modals (Create-A-Family, Select-A-Family, dialogs) are open via `gWinMgr` vtable inspection, with net no-op save-journal tail handling for cancelled family creation and clean `1.2 s` post-modal settle delay.
- Prevented post-stall DirectSound looping music stutter/desync after snapshot saves or heavy modal loads by anchoring `GetCurrentPosition()` to the mixer read cursor and pausing the host virtual clock during snapshot writes.

## [0.3.0] - 2026-12-12

### Added
- Configurable FPS cap (`10`, `15`, `20`, `30`, `60`, or unlimited) supporting both guest and host frame-pacing modes.
- Thai language set as the default in `sims.cfg`.

### Improved
- Faster isometric rendering and camera panning via top-culling, empty-tile skipping, inline Wasm leaf kernels, and whole-function SPR2/floor lifting.

## [0.2.0] - 2026-12-08

### Added
- On-Screen Keyboard (OSK) toggled with `R3` for naming Sims and entering text.
- Quick zoom toggle via `Select + R3` and configurable analog pan inversion in `sims.cfg`.
- Automatic `warmboot.snap` save migration.

### Improved
- Smoother camera panning and higher frame rates across gameplay and D3D rendering (Dynamic Pan LOD, multi-core D3D, and native AOT/compiler optimizations).
- Faster ARM64 cross-compilation and AOT build times with parallel Wasmtime compilation and `release-fast` build profile.

## [0.1.0] - 2026-12-03

### Added
- Initial R36H / R36S native ARM64 port (Phase 1 MVP) with SDL2/GLES2 KMSDRM display, ALSA audio, and isolated save overlay.
- Native Thai localization (CP874 / `0x41e`) with pure-Rust GDI `DrawTextA` font rendering and Thai loading marquee.
- R36H gamepad-to-mouse controls, OS-aware A/B button mapping, FPS OSD, and `Sims_Config.sh` TUI configurator.
- GitHub Actions release workflow and cross-platform `sims-builder`.
