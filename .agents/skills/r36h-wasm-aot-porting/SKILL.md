---
name: r36h-wasm-aot-porting
description: >-
  Build and cross-compile Rust x86-to-WASM projects to native ARM64 AOT binaries
  for R36H/R36S (RK3326, 1 GB RAM, playOS) using Docker (`rust:*-slim`) and Wasmtime.
  Use when compiling Rust in Docker, choosing between wasm2c and Wasmtime AOT for
  large game WASM modules, shrinking `.cwasm` ELF sections, or isolating a custom
  native host crate alongside an upstream Cargo workspace.
---

# R36H WASM-to-ARM64 AOT Porting Runbook

## 1. Docker `rust:*-slim` Invocation (PATH Preservation)
- **Never** use `bash -lc` inside `rust:*-slim` containers: login shells source `/etc/profile` and strip `/usr/local/cargo/bin`, failing with `exit 127: cargo: command not found`.
- Always invoke with `bash -c` and explicitly prepend `/usr/local/cargo/bin` to `PATH`:
  ```bash
  docker run --rm -v "$PWD:/work" -w /work rust:1.88-slim bash -c '
    set -euo pipefail
    export PATH="/usr/local/cargo/bin:$PATH"
    cargo build --locked --release
  '
  ```

## 2. Large Game WASM → ARM64: Use Wasmtime AOT (Avoid `wasm2c`)
- **Avoid `wasm2c`** on statically translated PC game binaries (`>10 MiB` / `>10k` functions): `wasm2c` expands into `>675 MiB` of C source and stalls cross-compilation.
- **Use Wasmtime AOT cross-compilation** instead:
  1. Validate strict WASM compliance first: `wasm-validate guest.wasm`.
  2. Cross-compile to an `mmap`-loadable ARM64 ELF `.cwasm`:
     ```bash
     wasmtime compile --target aarch64-unknown-linux-gnu -O opt-level=2 guest.wasm -o guest.aarch64.cwasm
     ```
  3. Inspect ELF section breakdown via `readelf -SW guest.aarch64.cwasm`. For 1 GB RAM targets (R36H / RK3326), pass `-C address-map=n` in release AOT builds to drop ~20+ MiB of `.wasmtime.addrmap` metadata.
  4. In the target ARM64 Rust host (`Cargo.toml`), compile `wasmtime` **runtime-only** (no Cranelift JIT in the handheld binary) and **pin the exact same major version** as the `wasmtime compile` CLI (e.g., `51`):
     ```toml
     wasmtime = { version = "51", default-features = false, features = ["runtime", "std"] }
     ```
  5. Keep an optional `jit = ["wasmtime/cranelift"]` feature strictly for fast `x86_64` PC/WSL development builds.

## 3. Standalone Host Crate Inside an Upstream Cargo Workspace
- To keep `git pull upstream main` conflict-free, do **not** edit the upstream root `Cargo.toml` or `Cargo.lock`.
- Place an empty `[workspace]` table at the top of `crates/<custom-host>/Cargo.toml` and reference upstream crates by relative path (`../runtime`, `../compiler`).
