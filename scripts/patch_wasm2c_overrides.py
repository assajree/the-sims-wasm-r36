#!/usr/bin/env python3
"""
Parse `overrides/overrides.txt`, generate `sims_override_slots.h`, and produce
patched copies of ONLY the wasm2c shards containing hooked guest functions.

Unchanged files keep their existing mtimes so incremental `.o` caches stay hot.
"""

from __future__ import annotations

import argparse
import glob
import hashlib
import os
import re
import sys
from pathlib import Path

OVERRIDE_LINE_RE = re.compile(
    r"^\s*(0x[0-9a-fA-F]+|[0-9a-fA-F]+)\s*=\s*([A-Za-z_][A-Za-z0-9_]*)\s*$"
)


def write_if_changed(path: Path, content: str) -> bool:
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists():
        old = path.read_text(encoding="utf-8")
        if old == content:
            return False
    path.write_text(content, encoding="utf-8")
    return True


def parse_overrides(path: Path) -> list[tuple[int, str]]:
    entries: list[tuple[int, str]] = []
    seen_vas: set[int] = set()
    if not path.exists():
        return entries
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        m = OVERRIDE_LINE_RE.match(line)
        if not m:
            raise SystemExit(f"{path}:{lineno}: invalid override line: {raw!r}")
        va_str, func_name = m.group(1), m.group(2)
        va = int(va_str, 16)
        if va in seen_vas:
            raise SystemExit(f"{path}:{lineno}: duplicate override VA 0x{va:08x}")
        seen_vas.add(va)
        entries.append((va, func_name))
    return entries


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--overrides", required=True, type=Path)
    ap.add_argument("--raw-dir", required=True, type=Path)
    ap.add_argument("--patched-dir", required=True, type=Path)
    ap.add_argument("--prefix", default="simsguest")
    args = ap.parse_args()

    entries = parse_overrides(args.overrides)
    args.patched_dir.mkdir(parents=True, exist_ok=True)

    # Fast-path: if raw wasm2c stamp + script hash + overrides.txt entries haven't changed
    # AND all recorded patched shard outputs still exist, skip scanning all 256 raw `.c` shards
    # (~700 MiB on NTFS) so incremental rebuilds stay ~3-8s.
    raw_stamp_file = args.raw_dir / ".wasm2c.stamp"
    raw_stamp = raw_stamp_file.read_text(encoding="utf-8").strip() if raw_stamp_file.exists() else ""
    script_sha = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()[:16]
    patch_stamp_file = args.patched_dir / ".patch.stamp"
    slots_h = args.patched_dir / "sims_override_slots.h"
    stamp_prefix = f"v2|{script_sha}|{args.prefix}|{raw_stamp}|" + ",".join(
        f"{va:08x}={name}" for va, name in entries
    )
    if slots_h.exists() and patch_stamp_file.exists():
        stamp_lines = patch_stamp_file.read_text(encoding="utf-8").splitlines()
        if len(stamp_lines) >= 2 and stamp_lines[0].strip() == stamp_prefix:
            recorded_shards = [s for s in stamp_lines[1].strip().split(",") if s]
            if all((args.patched_dir / name).is_file() for name in recorded_shards):
                print(
                    f"[patch_wasm2c_overrides] {len(entries)} override(s) cached (0 shards scanned)"
                )
                return 0

    # 1. Generate sims_override_slots.h
    lines = [
        "/* Auto-generated from overrides/overrides.txt — do not edit manually. */",
        "#ifndef SIMS_OVERRIDE_SLOTS_H",
        "#define SIMS_OVERRIDE_SLOTS_H",
        "",
        "#include <stdint.h>",
        "",
        f"#define SIMS_OVERRIDE_SLOT_COUNT {len(entries)}u",
        "",
    ]
    if entries:
        lines.append(f"static const uint32_t g_sims_override_vas[{len(entries)}] = {{")
        for va, name in entries:
            lines.append(f"    0x{va:08x}u, /* {name} */")
        lines.append("};")
    lines.extend(["", "#endif /* SIMS_OVERRIDE_SLOTS_H */", ""])
    slots_changed = write_if_changed(slots_h, "\n".join(lines))

    # 2. Locate the exact raw shard defining each hooked `w2c_<prefix>_guest_<va8>`
    wanted: dict[str, tuple[int, int, str]] = {}
    for slot_idx, (va, name) in enumerate(entries):
        sym = f"w2c_{args.prefix}_guest_{va:08x}"
        wanted[sym] = (slot_idx, va, name)

    # Map shard -> list of (sym, slot_idx, va, name)
    shard_hooks: dict[Path, list[tuple[str, int, int, str]]] = {}
    found_syms: set[str] = set()

    shard_paths = sorted(
        Path(p) for p in glob.glob(str(args.raw_dir / "sims_guest_*.c"))
    )
    if wanted:
        # Build quick regex matching exact function definitions at line start:
        # `void w2c_simsguest_guest_005b8dba(w2c_simsguest* instance) {`
        alt = "|".join(re.escape(s) for s in wanted)
        def_re = re.compile(
            rf"^void ({alt})\(w2c_{re.escape(args.prefix)}\* instance\) \{{$",
            re.MULTILINE,
        )
        for sp in shard_paths:
            txt = sp.read_text(encoding="utf-8")
            matches = list(def_re.finditer(txt))
            if matches:
                hooks = []
                for m in matches:
                    sym = m.group(1)
                    slot_idx, va, name = wanted[sym]
                    hooks.append((sym, slot_idx, va, name))
                    found_syms.add(sym)
                shard_hooks[sp] = hooks

    missing = [s for s in wanted if s not in found_syms]
    if missing:
        raise SystemExit(
            f"[patch_wasm2c_overrides] ERROR: hooked function(s) not found in wasm2c shards: {missing}"
        )

    # 3. Remove stale patched shards that are no longer hooked
    active_patched_names = {sp.name for sp in shard_hooks}
    for old_p in args.patched_dir.glob("sims_guest_*.c"):
        if old_p.name not in active_patched_names:
            old_p.unlink()

    # 4. Emit patched shard files (only rewriting when content changes)
    patched_count = 0
    for sp, hooks in sorted(shard_hooks.items()):
        txt = sp.read_text(encoding="utf-8")
        wrapper_blocks = [
            "",
            "/* === SIMS_OVERRIDE_DISPATCH_WRAPPERS (auto-generated) === */",
            '#include "sims_types.h"',
            'extern __attribute__((visibility("hidden"))) sims_override_fn_t g_sims_overrides[];',
        ]
        for sym, slot_idx, va, name in hooks:
            orig_sig = f"void {sym}(w2c_{args.prefix}* instance) {{"
            renamed_sig = f"static void {sym}__orig(w2c_{args.prefix}* instance) {{"
            count = txt.count(orig_sig)
            if count != 1:
                raise SystemExit(
                    f"[patch_wasm2c_overrides] ERROR: expected 1 definition of {sym} in {sp.name}, got {count}"
                )
            txt = txt.replace(orig_sig, renamed_sig, 1)
            wrapper_blocks.append(
                f"""
/* Hook slot {slot_idx}: 0x{va:08x} -> {name} */
void {sym}(w2c_{args.prefix}* instance) {{
  sims_override_fn_t fn = __atomic_load_n(&g_sims_overrides[{slot_idx}u], __ATOMIC_ACQUIRE);
  if (__builtin_expect(fn != NULL && instance->w2c_resume_next == 0u, 1)) {{
    fn((sims_guest_ctx_t*)instance->w2c_env_instance, (sims_orig_fn_t){sym}__orig);
    return;
  }}
  {sym}__orig(instance);
}}"""
            )
        patched_txt = txt + "\n".join(wrapper_blocks) + "\n"
        out_path = args.patched_dir / sp.name
        if write_if_changed(out_path, patched_txt):
            patched_count += 1

    recorded_shards = ",".join(sorted(sp.name for sp in shard_hooks))
    patch_stamp_file.write_text(f"{stamp_prefix}\n{recorded_shards}\n", encoding="utf-8")
    print(
        f"[patch_wasm2c_overrides] {len(entries)} override(s) across {len(shard_hooks)} shard(s) "
        f"(slots_h_updated={slots_changed}, shards_written={patched_count})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
