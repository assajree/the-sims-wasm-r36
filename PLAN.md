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
| **Milestone 1** (`885ac4d`) | `wasm2c` `.so` + C overrides | `Pause 57–59–60` / `Buy 59–60` | `42–48–54` (`52.7–54.1` log) | `12–16–20` / `12–16–22` | `8–12–16` | **`223.9–319.9 MiB`** (`~305.3` steady) |

*(M1 live R36H Kernel `4.4.189` verification: `68.33 ms` cold `dlopen` with `c_overrides=on (1/1)`, `1.66 s` Snapshot v6 restore, `8.5M+` Win32 calls, `0` traps, clean `exit 0`; headless smoke RSS `180.6–191.6 MiB`.)*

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

### Milestone 2: Hot Outer-Loop C Rewrites + ARM64 NEON (`overrides/src/`) — ⏳ Next

- [x] **Post-M1 Hotspot Ranking (`build_cache/r36h_m1_wasm2c_profile.log`, `99.44s`, `1,590` frames, `87.1%` Guest CPU, `0x005b8dba`: `12,298` fast hits / `0` fallbacks)**:
  1. **`op=43/44` (`IsoFloorTileUnclipped`/`Clipped`) `mask=0x4000` fallback (`43–50%`)**: `45,530` fallbacks re-trigger `886k` `IsoWallCols` (`2.57s`) + `912k` `IsoFloorSpan` (`1.12s`).
  2. **`0x004b7xxx` Sprite/Cutout Cluster (`16.92%` Guest CPU)**: `0x004b7495` (`12.54%`), `0x004b7010` (`3.07%`), `0x004b73d6` (`1.31%`), plus `100%` of remaining `Spr2DecodeRow (op=32)` calls (`ret=0x004b78ba` `82.3%`, `0x004b78d3` `17.7%`).
  3. **Secondary Hot VAs (`12.26%` Guest CPU)**: `0x005db10b` (`4.27%`), `0x0049fb09` (`3.07%`), `0x004bcfc8` (`3.01%`), `0x004bcf54` (`1.91%`).
- [ ] **Fix `op=43/44` `mask=0x4000` + C/NEON Overrides**: Fix `0x4000` fallback in `IsoFloorTile*` and rewrite `0x004b7xxx` (`0x004b7495` / `0x004b7010`) + top secondary VAs (`0x005db10b`, `0x0049fb09`, `0x004bcf*`) + outer loops in `overrides/src/*.c` with ARM64 NEON & guarded `CALL_ORIG()` fallback — targeting **20–30+ true CPU Dense Pan FPS**.
- [ ] **Differential & Hardware Verification**: Verify bit-exact parity (`Wasmtime` vs `wasm2c (orig)` vs `wasm2c (override)`) and live R36H FPS/visual correctness for every new override.

### Milestone 3 (E1): True Curved-HUD 60 FPS GPU Smooth Pan — ⏳ Planned

- [ ] **Clean World vs Curved-HUD Separation**: Capture the clean World framebuffer before bottom-left curved UI composition (or apply a pixel-accurate curved HUD alpha mask on Mali-G31) so World pixels glide at 60 FPS while the curved HUD stays locked motionless (`SIMS_GPU_SMOOTH_PAN="1"`).

### Milestone 4: playOS E2E & `v0.4.0` Release Verification — ⏳ Planned

- [ ] **playOS E2E Verification**: Full `playfe` launch → gameplay → save → clean exit back to `playfe` within `0.1s` with zero orphan audio/input locks.
- [ ] **CI & Release Docs**: Verify GitHub Actions (`build-r36h-aarch64` + `build-builder-windows` MSVC `build.rs` Linux-gate) and update `README.md` with `.so` / dual-backend instructions before tagging `v0.4.0`.
