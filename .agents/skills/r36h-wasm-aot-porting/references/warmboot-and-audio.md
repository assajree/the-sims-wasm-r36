# Boot I/O, Warm-Start Snapshots & Stall-Safe Audio Reference

Detailed runbook extracted from [SKILL.md](../SKILL.md) §8 covering boot I/O optimization, multi-core LZ4 warm-start snapshots, Win32 modal guards, KMSDRM quiet snapshot UX, and stall-safe DirectSound streaming audio.

## 1. Boot Profiling, Read-Only `mmap` I/O & Zero-Alloc Dispatch
- **Profile before tuning**: Sample `env.blockTrace(guest_va)` + per-API exec/wait + `FdPool` I/O counts (`--profile-boot`) to isolate real bottlenecks.
- **Avoid read amplification on `.far`/`.iff` random seeks**: Do NOT use large user-space read-ahead blocks (e.g. `128 KiB`) for tiny ~222 B random archive header reads. Use read-only `libc::mmap(PROT_READ, MAP_PRIVATE)` (`MMAP_POOL_CAPACITY = 96..128`) + stack-buffered zero-copy `ReadFile` (`<= 4 KiB`) + persistent VFS index cache (`vfs_index_v1.json`) + `BTreeMap::range` for `FindFirstFileA`.
- **Zero-allocation Win32 dispatch**: Use stack `[u32; 16]` args, borrow `&Binding`, lazy-sync `SharedGuestMemory` via `committed_bytes()`, inline `Interlocked*`, and skip full `service_host_locked` on uncontended `LeaveCriticalSection`.

## 2. Architecture-Independent Multi-Core LZ4 Warm-Start Snapshots (`SNAP_VERSION = 6`)
- **Cross-architecture portability (`x86_64 <-> aarch64`)**: Guest 32-bit RAM, 16 Wasm register globals, `fpuControl`, and `sims_runtime::{Process, Kernel}` are identical across x86_64 and ARM64. Resume mid-function without Wasm stack serialization via `RESUME_NEXT` + compact `sims_guest.blocks.bin` (`blocksByFunc`) + `runAt` loop. Re-link `Display`, `Events`, `Registry`, `Files` lazy readers, and `CursorState` handles on restore; carry `mono_offset_ms` so Win32/audio clocks stay monotonic.
- **Multi-core chunked LZ4 (`lz4_flex`, zero C-sysroot)**:
  - Keep `SnapshotHeader` **uncompressed** so version/CRC mismatches fail fast without decompressing invalid payloads.
  - Compress `ProcessSnapshot`, `KernelSnapshot`, and coalesced non-zero 4 KiB RAM runs split into `<= 2 MiB` chunks in parallel via `std::thread::scope` (capped at `1..=8` workers, 4 cores on RK3326).
  - Empirical R36H impact: `warmboot.snap` shrinks from `~135 MiB` -> **`~43.6 MiB`** and writes to SD in **`~1.77 s`** (vs `~10+ s` uncompressed).
- **Positional `postcard` compatibility trap**: `snapshot.rs` serializes `ProcessSnapshot` / `KernelSnapshot` via `postcard` (positional binary format — does **not** support `#[serde(default)]` for newly added fields). Adding a serialized field to `Surface`/`Graphics`/`Kernel`/`Audio`/`Buffer` breaks existing `warmboot.snap` files and forces a ~3–4 min cold boot. Mark runtime-only fields `#[serde(skip)]` (or `#[serde(skip, default = "...")]`) and flush any deferred state (`sync_graphics_surfaces`, `sync_cs_from_guest`) before saving.
- **Auto-invalidation on codegen changes**: Checking only `version`, `lang`, `entry`, `func_count`, and journal CRC misses compiler/kernel changes that preserve `func_count`. Store `blocks_crc32` (of `sims_guest.blocks.bin`) + bump `SNAP_VERSION` in `SnapshotHeader`, and zero-clear volatile host-reserved guest RAM pages (`IDX_CACHE_ADDR`, `HOST_FLAGS_ADDR`) on restore.

## 3. Save-Journal Net No-Op Validation & `gWinMgr::DoModal` Vtable Modal Guard
- **Save-Journal Net No-Op Check (`sms1_tail_is_net_noop`)**:
  - `Sims.exe` appends ~3.6 KiB `UserData/options.iff` on exit, and entering **Create-A-Family -> Cancel** writes >8 KiB of temporary family/character files and then deletes them in `save_journal.sms1`.
  - A naive `tail <= 8 KiB` tolerance rejects cancelled Create-A-Family tails (forcing a cold boot or triggering unwanted refreshes). Instead, parse append-only `SMS1` frames (`magic = 0x31534d53`, CRC32-verified JSON `Sms1Change`) after `expected_len`: ignore `options.iff`, track freshly created vs deleted paths, and treat the tail as compatible whenever no pre-existing file was deleted and every file created in the tail was also deleted within the same tail.
- **`gWinMgr::DoModal` Vtable Modal Guard (Never check `modal_cur != 0` alone!)**:
  - **Pitfall**: In *The Sims 1* (`gWinMgr` at `0x006fe8f4`, `DoModal` at `0x5daa44`), **top-level neighborhood maps themselves** (`cWinNeighborhood` `0x670714`, `cWinDowntown`, `cWinVacation`, `cWinStudiotown`, `cWinMagicland` `0x670564`) run inside `gWinMgr::DoModal`. Checking `*(gWinMgr + 0x24) != 0` blocks **both** Initial Cold-Boot Capture and Post-Save Auto-Refresh on all Neighborhood screens!
  - **Fix**: Dereference both `gWinMgr + 0x24` (`modal_cur`) and `gWinMgr + 0x28` (`modal_root`), read the object's vtable (`[ptr]`), and block auto-refresh **only** when the vtable is in `BLOCKED_MODAL_VTABLES` (`cWinPickFamily`, `cWinDesignFamily`, `cWinDesignCharacter`, `cWinPetSelectDlg`, `cWinClothingChoiceDlg`, `cWinTransformMeDlg`, `cTSWinMsgBox`, `cTSWinDlg`, `cTSWinGenDlg`, picture/radio/budget/lot-desc dialogs). Log `modal_vt={:#x}` on every capture for diagnostics.
- **Modal-Exit Settle Timer Reset (Prevent OSD flashing on closing modal)**:
  - **Pitfall**: If `last_write_instant` ages past the `1200 ms` settle threshold while a transient modal (Create/Select-A-Family) is still open, auto-refresh triggers on the very first `PeekMessageA` after modal close — **before** Neighborhood renders a single frame — painting `SAVING...` over the last modal frame.
  - **Fix**: Whenever `dirty_since_snap` is set and `is_transient_modal_open()` is `true`, continuously reset `last_write_instant = Some(Instant::now())`. Once the modal closes, the parent screen always renders cleanly for the full `1200 ms` settle window before snapshot capture begins.

## 4. KMSDRM Quiet Snapshot Pause, Input Lock & Minimalist Status OSD
- **Manual Snapshot Hotkey (`Select + L2`)**: Combine `Select` (`b12`) + `L2` (`b6`), setting `select_combo_used = true` so releasing `Select` or `L2` never fires their standalone bindings. Wake `pace_guest_frame()` immediately when triggered.
- **KMSDRM Double-Buffer Quiet Pause**: When `SNAP_OSD_SAVING` is active, present the top-left status badge (`"SAVING..."`, rendered independently of `--show-fps` with full `A–Z` 5×7 glyphs) for **2 frames** so both KMSDRM front/back buffers lock the message on screen, then `thread::sleep(33 ms)` without redundant GLES2 presents so GPU/DRAM bandwidth stays free for the 4-core LZ4 workers.
- **Input Locking (`poll_while_saving`)**: Drain SDL events during save so accidental presses never leak into gameplay on resume (`mouse_buttons = 0`), while keeping `Select + Start` clean quit responsive and tracking button-up state for `Select`/`Start` cleanly.
- **Minimalist OSD Lifecycle**: Display `"SAVING..."` while writing and **clear immediately** upon `SNAP_OSD_OK` (no lingering `"SNAP OK"` toast); display `"SNAP ERR"` for `2 s` only on error (`SNAP_OSD_ERR`).

## 5. Stall-Safe DirectSound Looping Audio & Virtual Clock Pause
- **Root cause of post-stall audio stutter / track desync**: Computing DirectSound `GetCurrentPosition()` (`Buffer::position(now)`) purely from wall-clock `(now - started)` decouples the reported play cursor from `mixer::mix()`'s real PCM cursor (`buffer.read`). Any multi-second stall (e.g., synchronous `save_warm_snapshot()` or heavy Create-A-Family load) lets wall-clock `now` jump ahead of `buffer.read`, teleporting `GetCurrentPosition()` out of phase so the game's streaming feeder writes decoded PCM to the wrong ring offsets — causing permanent stutter/overlap.
- **Runtime fix (`crates/runtime/src/audio`, `postcard`-compatible)**:
  1. Add `#[serde(skip)] mix_anchored: bool` to `Buffer` (zero change to serialized `SNAP_VERSION = 6` layout).
  2. In `Audio::mix()`, after mixing each looping buffer, re-anchor `buffer.base` and `buffer.started = now_ms` directly to `buffer.read` and set `buffer.mix_anchored = true`.
  3. In `Buffer::position(now)`, when `self.looping && self.mix_anchored`, clamp inter-mix wall-clock extrapolation `dt` to **`<= 120 ms`**.
  4. In `Audio::play()`, only reset `base` / `started` / `mix_anchored` when `!b.playing || b.looping != looping` so redundant looping `Play()` calls do not clobber the active play cursor.
- **Host virtual clock pause (`scheduler.rs`)**:
  - Wrap synchronous `save_warm_snapshot()` with `let snap_wall_t0 = Instant::now();` -> `audio_ring.clear()` -> save -> `core.clock_pause_ms += snap_wall_t0.elapsed()`, `core.next_frame_deadline = None`, `core.last_audio_mix_ms = 0.0`. Compute `monotonic_ms_locked()` via `advance_virtual_clock_ms(mono_offset_ms, elapsed_ms, clock_pause_ms, &mut last_mono_ms)` so guest time pauses seamlessly across the snapshot without ever moving backwards.
- **Lightweight `[audio-track]` diagnostics**: Log `quartz.dll` (`DG_Render`, `DG_Run`, `DG_Pause`, `DG_Stop`, `DG_Release`) and `dsound.dll` looping buffer lifecycle (`DS_Buffer_12` with `DSBPLAY_LOOPING`, `DS_Buffer_18`, `DS_Buffer_2` + active count) to distinguish cursor-drift stutter from overlapping guest music tracks on hardware.
