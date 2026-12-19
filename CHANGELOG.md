# Changelog

All notable changes to **The Sims 1: Complete Collection (R36H / R36S Port)** are documented in this file.
Entries are written in plain, player-friendly English for use in release notes.

## [Unreleased]

## [1.0.0] - 2026-12-19

### Added
- **Full controller support (enabled by default)** across popup dialogs, Help, Options, Select-A-Family, Create-A-Family, and Create/Edit-A-Sim — automatic cursor snapping, D-Pad navigation, Right Stick scrolling/trait sliders, auto-opening keyboard on text boxes (moving out of the way automatically), handy button shortcuts (`B` to go back/close, `Select + X` for Options), and an option to restore the cursor on close.
- Configurable in-game Graphic Options (Shadows, Lighting, Transparent UI, Terrain/Character detail) and Live Picture-in-Picture (`OFF` by default to keep frame rates smooth), manageable in `Sims_Config` and automatically synced with your settings.
- Thai Kedmanee layout in the On-Screen Keyboard with crisp Thai key labels, easy Thai/English switching (`Select`), and a classic dark-blue Sims 1 theme.
- Portable `wasm2c` builder for Windows (drag & drop) and Linux (single command) with everything bundled — no Docker or Python required.
- Automatic fast-resume snapshot saving when exiting from Select-A-Family, Create-A-Family, or Create-A-Sim screens (with an optional setting to auto-save on other screens too).

### Improved
- Simplified game speed buttons (`L1`/`R1`) to cycle cleanly between speeds `1`, `2`, and `3` (`Start` handles Play/Pause).
- Reorganized default gamepad controls: `X` toggles floors, holding `Y` slows the cursor for precision, `L3` switches permanently between Normal and Fast cursor speed, `Select + Y` toggles 1:1 Pixel Zoom, and `Select + R3` toggles the FPS counter.
- Improved cold-boot loading options (`smooth` by default, or `fast`) while respecting your chosen FPS cap.
- Refreshed the warm-start loading splash with cleaner scrolling tips, a centered skip hint, a small version badge, and a shorter default duration (**10 seconds**, down from 30 seconds).

## [0.4.0] - 2026-12-16

### Added
- Switched to the faster native `wasm2c` engine with custom speed optimizations built in for RK3326 handhelds.
- Manual fast-resume snapshot hotkey (`Select + L2`) with a minimalist `SAVING...` indicator and automatic input lock while saving.

### Improved
- Much faster sprite, shadow, and isometric rendering during gameplay and camera panning.
- Compressed fast-resume snapshots (~44 MB instead of ~135 MB), cutting save time to under 2 seconds.
- Lowered the default FPS cap from `30` to `20` for steadier pacing and better battery life.

### Fixed
- Fixed visual/performance slowdowns on overlapping floor and sprite tiles.
- Prevented unwanted auto-saves while family creation screens or popup dialogs are open.
- Fixed looping music stuttering or going out of sync after saving a snapshot or heavy loading.

## [0.3.0] - 2026-12-12

### Added
- Configurable FPS cap (`10`, `15`, `20`, `30`, `60`, or unlimited) to balance smoothness and battery life.
- Thai language set as the default in `sims.cfg`.

### Improved
- Faster gameplay rendering and smoother camera panning by skipping empty and off-screen tiles.

## [0.2.0] - 2026-12-08

### Added
- Built-in On-Screen Keyboard toggled with `R3` for naming Sims and entering text.
- Quick `1:1` Pixel Zoom toggle (`Select + R3`) and configurable camera pan inversion in `sims.cfg`.
- Automatic fast-resume save migration across updates.

### Improved
- Smoother camera panning and higher overall frame rates across gameplay and 3D characters.
- Faster build times for cross-compiling the port.

## [0.1.0] - 2026-12-03

### Added
- First playable R36H / R36S native ARM64 port with display, audio, and safe read-only game files.
- Native Thai text rendering and Thai loading screen support.
- Gamepad-to-mouse controls, OS-aware A/B button mapping, optional FPS counter, and on-device `Sims_Config` settings menu.
- Automated releases and cross-platform PC builder.
