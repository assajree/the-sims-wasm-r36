---
name: r36h-release-and-dist
description: >-
  End-to-end release, local SD-card bundle (`dist/sims-r36h.zip`), and Google
  Drive in-place mirror update workflow for The Sims 1 R36H/R36S ARM64 port.
  Use when bumping a release version, tagging and publishing a GitHub Release,
  packaging `dist/sims-r36h.zip` from a release tag, or updating the existing
  `sims-r36h.zip` file on Google Drive (`swvv04@gmail.com`).
---

# R36H Release, `dist/sims-r36h.zip` Bundle & Google Drive Update

Runbook for cutting a release of **The Sims 1: Complete Collection (R36H/R36S)**, building the full local SD-card bundle (`dist/sims-r36h.zip`) from the exact release tag, and updating the existing Google Drive mirror in-place.

---

## 1. Version Bump, Tag & GitHub Release

1. **Check changes since last tag**:
   ```bash
   git log "$(git describe --tags --abbrev=0)"..HEAD --oneline
   ```
   Ensure all user-facing entries are summarized under `## [Unreleased]` in `CHANGELOG.md`.

2. **Set release version**:
   - In `crates/native-host/Cargo.toml`, set `version = "<X.Y.Z>"` (strip `-dev`).
   - In `CHANGELOG.md`, move `## [Unreleased]` items under `## [<X.Y.Z>] - <YYYY-MM-DD>` and keep an empty `## [Unreleased]` header at the top.
   - Note: `.github/workflows/release.yml` automatically publishes `v1.0.0+` as a **Full Release** (only `v0.*` or `-alpha`/`-beta`/`-rc` tags use `--prerelease`) and extracts the matching `## [<X.Y.Z>]` section from `CHANGELOG.md`.

3. **Commit, tag, and push**:
   ```bash
   git add CHANGELOG.md crates/native-host/Cargo.toml
   git commit -m "chore(release): prepare v<X.Y.Z>"
   git tag -a "v<X.Y.Z>" -m "Release v<X.Y.Z>"
   git push origin r36h-port "v<X.Y.Z>"
   ```

4. **Immediate post-release `-dev` bump** (per `AGENTS.md` §1.3.7 — **do NOT rebuild** for this bump):
   - Set `crates/native-host/Cargo.toml` `version = "<X.Y+1.0>-dev"`.
   ```bash
   git add crates/native-host/Cargo.toml
   git commit -m "chore: bump version to <X.Y+1.0>-dev"
   git push origin r36h-port
   ```

---

## 2. Build `dist/sims-r36h.zip` from the Release Tag

Always build from a detached `git worktree` at `v<X.Y.Z>` so the compiled binary and splash badge embed `v<X.Y.Z>` instead of `-dev`, without disturbing `r36h-port`.

1. **Create detached worktree**:
   ```bash
   WT="/tmp/sims1-v<X.Y.Z>"
   git worktree add --detach "$WT" "v<X.Y.Z>"
   mkdir -p "$WT/build_cache"
   ```

2. **Cross-compile `sims-r36h.aarch64`** (release profile, `lto=thin`, 0 Cranelift symbols):
   ```bash
   bash "$WT/docker/build-aarch64.sh"
   ```

3. **Check whether guest `.wasm` / `.so` must be recompiled**:
   ```bash
   git log <prev-tag>.."v<X.Y.Z>" --oneline -- crates/compiler overrides/ scripts/
   ```
   If any commits touched `crates/compiler`, `overrides/`, or `scripts/` (or if `build_cache/sims_guest.aarch64.so` is older), recompile from `$WT`:
   ```bash
   # Emit sims_guest.wasm, sims_guest.meta.json, sims_guest.blocks.bin (mount game data :ro)
   docker run --rm \
     -v "$WT:/work" \
     -v "/mnt/d/Game/The Sims:/game:ro" \
     -v "sims1-cargo-cache:/cargo-cache" \
     -e RUSTUP_HOME=/cargo-cache/rustup \
     -e CARGO_TARGET_DIR=/cargo-cache/target \
     -w /work/crates/native-host \
     sims1-r36h-aarch64-build:latest bash -c '
       set -euo pipefail
       export PATH="/usr/local/cargo/bin:$PATH"
       mkdir -p /cargo-cache/registry /cargo-cache/git
       rm -rf /usr/local/cargo/registry /usr/local/cargo/git
       ln -s /cargo-cache/registry /usr/local/cargo/registry
       ln -s /cargo-cache/git /usr/local/cargo/git
       cargo run --profile release-fast --features jit --bin compile_guest -- --no-aot --keep-wasm /game /work/build_cache
     '

   # Build sharded wasm2c sims_guest.aarch64.so with C/NEON overrides
   bash "$WT/scripts/build_wasm2c_so.sh" --arch aarch64
   ```
   *(If `crates/compiler`, `overrides/`, and `scripts/` did not change, you may copy `sims_guest.{aarch64.so,meta.json,blocks.bin}` from `build_cache/`.)*

4. **Package `dist/sims-r36h.zip` & `dist/VERSION.txt`**:
   - Stage into `/tmp/sims-r36h-stage`:
     - `sims.sh`, `Sims_Config.sh` (strip `\r`, `chmod 755`)
     - `images/sims-thumb.png`, `images/Sims_Config-thumb.png`
     - `sims/sims.cfg`, `sims/sims-r36h.aarch64` (`chmod 755`)
     - `sims/sims_guest.aarch64.so` (`chmod 755`), `sims/sims_guest.meta.json`, `sims/sims_guest.blocks.bin`
     - `sims/fonts/NotoLoopedThai-{Regular,Bold}.ttf` (from `/usr/share/fonts/truetype/noto/`)
     - `sims/VERSION.txt` and `README.txt`
   - Zip into `/mnt/d/r36h/sims1/dist/sims-r36h.zip`, write `/mnt/d/r36h/sims1/dist/VERSION.txt` (with SHA256), and sync the fresh `v<X.Y.Z>` artifacts into `build_cache/`.

5. **Clean up Docker-owned worktree**:
   Docker creates root-owned files inside `$WT/build_cache/`, so `git worktree remove` alone hits `Permission denied`. Remove via Docker and prune:
   ```bash
   docker run --rm -v /tmp:/tmp sims1-r36h-aarch64-build:latest rm -rf "$WT"
   git worktree prune
   ```

---

## 3. Update Existing Google Drive Mirror (In-Place)

The shared `sims-r36h.zip` on Google Drive preserves the same File ID and sharing URL across releases:
- **File ID:** `16OFsR1EwT9gibRVLZNTEaqK8OlgJULtc`
- **Owner account:** `swvv04@gmail.com` (Note: `assajree@gmail.com` only has `canEdit: false`, so always prefix `AGY_ACCOUNT=swvv04@gmail.com`).

1. **Upload new archive in-place**:
   ```bash
   AGY_ACCOUNT=swvv04@gmail.com gdrive mutate update 16OFsR1EwT9gibRVLZNTEaqK8OlgJULtc /mnt/d/r36h/sims1/dist/sims-r36h.zip
   ```
2. **Verify updated metadata**:
   ```bash
   AGY_ACCOUNT=swvv04@gmail.com gdrive readonly info 16OFsR1EwT9gibRVLZNTEaqK8OlgJULtc
   ```
