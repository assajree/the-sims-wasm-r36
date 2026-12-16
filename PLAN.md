# PLAN.md — The Sims 1 Native ARM64 Port for R36H (Active Roadmap)

This is the active engineering roadmap for porting **The Sims 1: The Complete Collection (v1.9.1.0)** to **R36H / R36S (`playOS` ARM64, RK3326, 1 GB RAM)**.

> [!NOTE] Maintenance Rule & Engineering Archive
> * Keep `PLAN.md` concise (**`< 10 KB`**) — track only live milestones, active checklists, and key FPS/RAM numbers here.
> * Completed deep logs, VA hashes, and forensic tables live in **[`plans/archive-phase1-4.md`](./plans/archive-phase1-4.md)** (Phase 1–4 & M3.1–M3.15). Move completed detailed milestone logs into `plans/<milestone>.md` as new milestones finish.

---

## Live R36H Performance & Memory Progression

| Milestone | Backend | Neighborhood / Idle | Play FPS | Pause / Buy Pan FPS | Play Dense Pan FPS | Resident RSS |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| **Phase 1 MVP** | Wasmtime `.cwasm` | `3.4 – 7.0` | `~2` | `N/A` | `N/A` | `320.6 MiB` |
| **M3.13** (`NEON` + loop reg-promo) | Wasmtime `.cwasm` | `34–52–60` | `1–22–30–42` | `2–4–6` | `0–2–4` | `~316 MiB` |
| **M3.14 Phase D** (`smooth pan` + `D1–D3`) | Wasmtime `.cwasm` | `52–57` | `28.6–33.2–42.3` | *(see Dense Pan)* | `2–6–8` (`6.2–9.6` log) | `303–343 MiB` |
| **M3.15 E2.3** (`op=41..45` whole-fn lifting) | Wasmtime `.cwasm` | `52–57+` | `43.5–59.7/60` | `10–14–16` / `16–20–24` | `8–12–16` (`10.8–14.6` log) | `293–322 MiB` |
| **Milestone 1** (`885ac4d`) | `wasm2c` `.so` + `1` override | `Pause 57–59–60` / `Buy 59–60` | `42–48–54` (`52.7–54.1` log) | `12–16–20` / `12–16–22` | `8–12–16` | `223.9–319.9 MiB` (`~305.3` steady) |
| **Milestone 2** (`2A + 2B`) | `wasm2c` `.so` + `7` C/NEON overrides | `Pause 54–60` / `Buy 56–59–60` | `44–51–54` *(PiP `10`)* | `16–20` / `20–22–26` | **`14–18`** | **`219.1–271.1 MiB`** |
| **Milestone 2.2** (`8f09323`) | `wasm2c` `.so` + `11` C/NEON overrides | `Pause 59–60` / `Buy 53–59–60` | `44–50–58` *(PiP `10–12`)* | `16–18–20` / `16–18–24` (`19.6–21.8` log) | `8–12–16` (`13.6–19.2` log) | **`219.1–275.5 MiB`** |

*(M1 live R36H Kernel `4.4.189` verification: `68.33 ms` cold `dlopen` with `c_overrides=on (1/1)`, `1.66 s` Snapshot v6 restore, `8.5M+` Win32 calls, `0` traps, clean `exit 0`; headless smoke RSS `180.6–191.6 MiB`.)*
*(Live R36H Cold Boot A/B with `sims_guest.aarch64.so` `11/11` overrides & `fps_cap=20`: `fast` (`8/50 ms`) reached Neighborhood 1 at `78.98s` / `warmboot.snap` at `81.62s` (`15.2–17.2 FPS`); `smooth` (`12/20 ms`, default) reached Neighborhood 1 at `79.58s` / `warmboot.snap` at `82.31s` (`18.4–20.0 FPS`, `+0.60s` / `+0.8%`), or `28.4–33.6 FPS` in `83.06s` when uncapped.)*

---

## Completed Foundations (Phase 0 – Phase 4)

Full checklists, VA addresses, and verification records are archived in **[`plans/archive-phase1-4.md`](./plans/archive-phase1-4.md)**.

| Phase | Scope | Status |
| :--- | :--- | :---: |
| **Phase 0** | `sims_guest.wasm` + Wasmtime 51 AOT `aarch64.cwasm` validation | ✅ Complete |
| **Phase 1** | `crates/native-host` MVP: `SharedGuestMemory`, lazy POSIX VFS + 1080p filter, SDL2 KMSDRM/GLES2 + ALSA | ✅ Complete |
| **Phase 2** | `GO-Super Gamepad` UX (`SmoothPan`, `OSK`, `1:1` Zoom) + Native Thai (`CP874` / `0x41e` + `rustybuzz` GDI) | ✅ Complete |
| **Phase 3** | M3.1–M3.15: NEON kernels, inline Wasm shims, `op=1..=45`, multi-core D3D, `DynamicPanLOD`, `warmboot.snap` v6 | ✅ Complete |
| **Phase 4** | `playfe` packaging (`sims.sh`, `Sims_Config.sh`), `lld` + `release-fast` + parallel AOT, `.github/workflows/release.yml` | ✅ Complete *(E2E queued in M4)* |

---

## Active Roadmap (Native C Recomp Era)

### Milestone 1: Dual-Backend Sharded `wasm2c` (`.so`) + Host-Side C Overrides (`overrides/`) — ✅ COMPLETE (Verified Live on Physical R36H)

Eliminate Wasmtime FFI boundary overhead (`~60–65 ms/f` during Dense Pan) while keeping `.cwasm` 100% intact for differential tests and backward compatibility, and enable host-linked C subsystem rewrites in `overrides/src/`.

- [x] **Sharded `wasm2c` Pipeline (`scripts/build_wasm2c_so.sh`, `scripts/patch_wasm2c_overrides.py`, `docker/Dockerfile.aarch64`)**: Installed WABT `1.0.42` + `clang`; splits `sims_guest.wasm` into 256 shards (`clang -O2 -fPIC -fvisibility=hidden` + `ld.lld -shared`), caching 256 `.o` files for `~8s` incremental rebuilds.
- [x] **Guard-Page + Multi-Thread Shared Memory Glue (`overrides/runtime/wasm2c_glue.c`)**: Enforces `WASM_RT_MEMCHECK_GUARD_PAGES=1` over Rust's `4 GiB + 64 MiB` `SharedGuestMemory`, chains `SIGSEGV`/`SIGBUS`, isolates per-thread `w2c_simsguest` instances, and uses nested `sigsetjmp` frames (`SIMS_LONGJMP_HOST_ERROR`) + live atomic `mem_committed`.
- [x] **Host-Side C Override Layer (`overrides/`, `crates/native-host/build.rs`)**: `overrides/overrides.txt`, `sims_guest_api.h` (`MEM_U32`, `REG_*`, `CALL_ORIG()`, `CALL_GUEST()`), Linux-gated `cc::Build` linkage into `sims-r36h`, and `0x005b8dba` (`StringHash`) sample override with fast + `CALL_ORIG` fallback paths.
- [x] **0-FFI `KernelHost` (`op = 1..=45`) & Dual-Backend Scheduler (`wasm2c_backend.rs`, `kernels.rs`, `scheduler.rs`, `main.rs`, `ports/sims.sh`)**: Unified `Wasmtime`/`wasm2c` execution, `--no-c-overrides`, `SIMS_BACKEND="auto"`, cross-backend Snapshot v6 restore, `63/63` jit + `53/53` runtime-only tests, x86_64 headless Thai boot, and R36H Kernel `4.4.189` smoke deploy (`885ac4d`).
- [x] **Live R36H Gameplay & FPS Verification**: Verified live from `playfe` on R36H (`8.5M+` calls, `0` traps, clean `exit 0`; Pause `57–59–60`, Buy `59–60`, Play `42–48–54`, Pause Pan `12–16–20`, Buy Pan `12–16–22`, Play Dense Pan `8–12–16`, RSS `223.9–319.9 MiB`); `SIMS_PROFILE="1"` hotspot capture queued directly into Milestone 2.

### Milestone 2 (2A + 2B): `op=43/44` Fix + Hot Sprite/ZSpan C & ARM64 NEON Overrides — ✅ COMPLETE (Verified Live on Physical R36H)

- [x] **Fix `op=43/44` (`IsoFloorTile*`) `mask=0x4000` (`fb(14)`) (`kernels.rs`)**: Split `wall_tex_rows_range` / `wall_tex_px_range`, checked per-column wall vectors individually, added two-tier exact disjoint checks for interleaved Win32 heaps, and split `fb(14..=17)`. Live R36H result: **`100,234` ok (`5,527` + `94,707`), `0` fallbacks** (`IsoWallCols` `886k → 0`, `IsoFloorSpan` `912k → 0`).
- [x] **6 New C + ARM64 NEON Overrides (`overrides/src/{sprite_shaded,sprite_cutout,sprite_pal16,iso_zspan,registry}.c`)**: Implemented `0x004b6f85`, `0x004b738d`, `0x004b7808` (collapsing `100%` of `0x4b78ba`/`0x4b78d3` `Spr2DecodeRow`), `0x0049f7a1`, `0x0049fac2`, and `0x004bcef1` (`0x6f0678..0x6f090c` scratch parity + `DF=1` guard); audited & skipped `0x005db0e6` (`EnterCriticalSection` + `[vt+0xd4]` UI virtuals).
- [x] **Differential & Live R36H Verification (`build_cache/r36h_m2_wasm2c_profile.log`)**: All 4 verification gates passed (`225 + 19` runtime, `65` jit / `55` runtime-only with `:ro` `Sims.exe`); live R36H confirmed **`7/7` slots (`165,819` fast hits, `0` fallbacks)**, Play Dense Pan **`14–18 FPS`**, Buy Pan **`20–22–26 FPS`**, Pause Pan **`16–20 FPS`**.

### Milestone 2.2: Secondary CPU Push & PiP Audit — ✅ COMPLETE (Verified Live on Physical R36H)

- [x] **Fix `op=41` `fb(17)` & `op=42` `fb(19)` (`kernels.rs`)**: Split `m_src_range` / `c_src_range` for interleaved Win32 heaps with regression/adversarial tests. Live R36H result: **`op=41` `60,205` ok / `0` fb**, **`op=42` `24,982` ok / `0` fb**, **`Spr2DecodeRow (op=32)` `72,346 → 0`** (`100%` eliminated).
- [x] **4 New C + ARM64 NEON Overrides (`overrides/src/{iso_zspan_alpha_rev,iso_zsprite_flipped,rect_alpha_blend,dirty_rect_add}.c`)**: Implemented `0x004bd1e9` (`8.88%` → `0%`), `0x004bd781` (direct native C-to-C span dispatch), `0x0049911a`, and `0x005cddcf` (bit-exact sequential `memmove` erase + capacity alignment guard); audited & skipped `0x005cce97` (`cGZDirtyRectList::Optimize`, Win32 `SetRect`/`HeapAlloc` + x87 FPU cost heuristics).
- [x] **Live R36H Verification (`build_cache/r36h_m22_wasm2c_profile.log`, `114.99 s`, `1,907` frames)**: All 4 verification gates + on-device Cortex-A35 NEON harness (`28/28`) passed; live R36H confirmed **`11/11` slots (`293,179` fast hits, `0` fb on all 10 render/hash overrides)**, PiP normal at `10–12 FPS`, and flat Guest VA profile (`#1 0x005ccf3c 8.37%`, `#2 0x0049e219 4.20%`, `#3 0x005db10b 4.02%`, rest `<= 2.01%`; native kernels `14.20 ms/f`), confirming CPU single-function recompilation has hit diminishing returns and **Milestone 3 (GPU Smooth Pan)** is the next lever.

### Milestone 3 (E1): True Curved-HUD 60 FPS GPU Smooth Pan — ✅ COMPLETE (Opt-In `SIMS_GPU_SMOOTH_PAN="0"` Default)

- [x] **Clean World vs Curved-HUD Separation (`op=46`/`47`, `smooth_pan.rs`, `display.rs`)**: Capture clean World RGB565 pixels at `0x4a90e7` (`HouseViewer::Draw`, before `cWinMgr` HUD composition, `g_scrolling`-gated dirty rects) + atomic publish at `0x5c8eb0` (`GraphicSystem::UpdateScreen`), compute per-frame ARM64 NEON `primary != world` mask with single-frame 3×3 hole-fill, and render in a single-pass 3-texture Mali-G31 GLES2 shader supporting Full (`500px`/`450px`) and Compact (`600px`) HUDs across Live/Buy/Build/Options + `warmboot.snap` auto-invalidate. Verified visually clean on physical R36H (`62/62` x86_64 + `56/56` ARM64 NEON tests); kept **opt-in (`SIMS_GPU_SMOOTH_PAN="0"` default)** per user preference.

### Milestone 4: playOS E2E & Release Verification (`v0.4.1` Prep) — 🔄 In Progress

- [x] **playOS E2E Verification (`ark@playos.local`)**: Verified `/roms/ports/` layout, permissions/Unix LF, zero-sysroot linkage (`libc`/`libm`/`libgcc_s`), `SIMS_BACKEND="auto"` (`sims_guest.aarch64.so` `11/11` overrides + `warmboot.snap` v6 `1.61s` restore), clean `exit 0` back to `playfe` with zero orphan audio/input locks, CPU/GPU/DMC governor restoration (`ondemand`/`simple_ondemand`/`dmc_ondemand`), `sims.sh` `SIMS_FPS_CAP="20"` sync, and `.bak` cleanup (`3.1G` free).
- [x] **Release Docs & Workflow Alignment**: Updated `README.md`, `CHANGELOG.md`, `ports/sims/sims.cfg`, and `.github/workflows/release.yml` (`r36h-port` CI build-check trigger without auto-publish + dual-backend `README_INSTALL.txt`).
- [ ] **Post-`74c62d1` CI Verification & Tag**: Push `r36h-port` to trigger GitHub Actions (`build-r36h-aarch64` + `build-builder-linux` + `build-builder-windows`) and confirm green before tagging `v0.4.1`.
